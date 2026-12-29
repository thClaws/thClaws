//! Permission / approval infrastructure for tool execution.
//!
//! Design:
//! - [`PermissionMode`] in `AppConfig` picks the overall policy: `Auto` (never
//!   prompt), `Ask` (prompt whenever a tool's `requires_approval` returns true).
//! - Each [`Tool`][crate::tools::Tool] can override `requires_approval` to
//!   declare itself mutating. Read-only tools default to `false`.
//! - The agent loop consults the active mode + tool flag before calling, and
//!   asks an [`ApprovalSink`] for a decision if necessary. Sinks are pluggable:
//!   the REPL wires one that prompts on stdin, tests wire a scripted one.
//! - [`ApprovalDecision::AllowForSession`] is the "yolo" case — future calls
//!   from the same sink auto-approve. Tracking lives inside the sink so the
//!   agent just sees Allow/Deny.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionMode {
    /// Never prompt; every tool call is auto-approved. Matches the pre-Phase-11
    /// behavior. Useful for non-interactive runs and tests.
    Auto,
    /// Prompt on any tool whose `requires_approval` returns true.
    Ask,
    /// Plan mode (M2+) — read-only exploration. Any tool whose
    /// `requires_approval` returns true is BLOCKED at dispatch with a
    /// structured tool_result telling the model "use Read/Grep/Glob, not
    /// Write/Edit/Bash; when ready, call SubmitPlan". The model self-
    /// corrects on the next turn. The user retains the sidebar Cancel
    /// button as a per-plan escape hatch.
    Plan,
    /// LINE-gated (plan-07 Phase 1.2) — semantically identical to
    /// `Ask` for *what* gets gated (every tool whose
    /// `requires_approval` returns true), but the approval prompt
    /// is routed to the user's LINE chat via the `LineApprover`
    /// sink rather than the local REPL / GUI modal. Lets a user
    /// approve agent-initiated mutations from their phone when the
    /// LINE bridge is active.
    LineGated,
    /// Telegram-gated (dev-plan/29 Tier 1) — the Telegram analogue of
    /// [`Self::LineGated`]. Same gating semantics (every tool whose
    /// `requires_approval` returns true), but the prompt is routed to
    /// the user's Telegram chat as an inline keyboard via the
    /// `TelegramApprover` sink. The plan generalises both into a single
    /// `BotGated` mode in Tier 2; kept parallel for Tier 1 to avoid
    /// churning the LINE path.
    TelegramGated,
    /// Messenger-gated (dev-plan/31) — the Facebook Page Messenger
    /// analogue of [`Self::LineGated`]. Same gating semantics; the
    /// prompt is routed to the Messenger thread as quick replies via
    /// the `MessengerApprover` sink. Folds into `BotGated` alongside
    /// the others in Tier 2.
    MessengerGated,
}

impl PermissionMode {
    /// True when this mode requires per-tool approval on mutating
    /// calls. Centralised so a future "Slack-gated" / "Discord-
    /// gated" variant just opts into the same arm.
    pub fn asks_for_approval(&self) -> bool {
        matches!(
            self,
            Self::Ask | Self::LineGated | Self::TelegramGated | Self::MessengerGated
        )
    }

    /// True when this mode blocks mutating calls outright (Plan
    /// surfaces a structured tool_result; no approval flow).
    pub fn blocks_mutations(&self) -> bool {
        matches!(self, Self::Plan)
    }
}

impl Default for PermissionMode {
    fn default() -> Self {
        PermissionMode::Ask
    }
}

/// Process-wide current permission mode. Reads are dynamic so tools
/// that mutate the mode mid-turn (EnterPlanMode, ExitPlanMode, the
/// sidebar Approve button, the `/plan` slash command) take effect on
/// the very next tool dispatch — not on the next user message. The
/// agent loop consults `current_mode()` at each `requires_approval`
/// gate. Initialised by the worker at startup from config; cleared on
/// session swap.
fn current_mode_slot() -> &'static Mutex<PermissionMode> {
    static SLOT: std::sync::OnceLock<Mutex<PermissionMode>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(PermissionMode::default()))
}

/// `ApprovalRequest::tool_name` of an MCP stdio spawn prompt.
pub const MCP_SPAWN_TOOL: &str = "MCP server spawn";

/// Snapshot of the active mode. Cheap — just a Mutex read.
pub fn current_mode() -> PermissionMode {
    current_mode_slot()
        .lock()
        .map(|g| *g)
        .unwrap_or(PermissionMode::Ask)
}

/// Set the active mode. Used by `EnterPlanMode` / `ExitPlanMode`,
/// `/plan` slash command, sidebar Approve / Cancel, and the worker's
/// startup-from-config init.
pub fn set_current_mode(mode: PermissionMode) {
    let mode = crate::policy::clamp_permission_mode(mode);
    if let Ok(mut g) = current_mode_slot().lock() {
        *g = mode;
    }
    MODE_SET.store(true, std::sync::atomic::Ordering::Relaxed);
}

static MODE_SET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The active mode once anything has set it, else `None` (a bare process —
/// headless runs, tests — where the slot still holds its `Ask` default).
pub fn live_mode() -> Option<PermissionMode> {
    MODE_SET
        .load(std::sync::atomic::Ordering::Relaxed)
        .then(current_mode)
}

/// Stash for "the mode we were in before EnterPlanMode flipped us into
/// Plan". `ExitPlanMode` and the sidebar Cancel button pop this so the
/// user lands back where they were (Ask → Plan → Ask, not Ask → Plan
/// → Auto). `Some(mode)` only while a plan-mode session is active.
fn pre_plan_mode_slot() -> &'static Mutex<Option<PermissionMode>> {
    static SLOT: std::sync::OnceLock<Mutex<Option<PermissionMode>>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub fn stash_pre_plan_mode(mode: PermissionMode) {
    if let Ok(mut g) = pre_plan_mode_slot().lock() {
        *g = Some(mode);
    }
}

pub fn take_pre_plan_mode() -> Option<PermissionMode> {
    pre_plan_mode_slot().lock().ok().and_then(|mut g| g.take())
}

/// Broadcaster registered by the GUI worker — fires on every
/// `set_current_mode` so the sidebar / status pill reflects the
/// change live without polling. Same pattern as
/// `crate::tools::plan_state::set_broadcaster`.
type ModeBroadcaster = Box<dyn Fn(PermissionMode) + Send + Sync>;

fn broadcaster_slot() -> &'static Mutex<Option<ModeBroadcaster>> {
    static SLOT: std::sync::OnceLock<Mutex<Option<ModeBroadcaster>>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub fn set_mode_broadcaster<F>(f: F)
where
    F: Fn(PermissionMode) + Send + Sync + 'static,
{
    if let Ok(mut g) = broadcaster_slot().lock() {
        *g = Some(Box::new(f));
    }
}

fn fire_mode_changed(mode: PermissionMode) {
    if let Ok(g) = broadcaster_slot().lock() {
        if let Some(f) = g.as_ref() {
            f(mode);
        }
    }
}

/// Convenience: set + broadcast in one call. Most callers want both.
pub fn set_current_mode_and_broadcast(mode: PermissionMode) {
    set_current_mode(mode);
    fire_mode_changed(current_mode());
}

/// Identity of the agent making an approval request. The frontend
/// uses this to render "Main wants to run Bash" vs "translator (side
/// channel) wants to run Bash" so the user can disambiguate when
/// multiple agents request permission concurrently. Defaults to
/// `Main` for back-compat with code paths that haven't been
/// concurrency-aware yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentOrigin {
    /// Main agent — the user's primary conversation surface.
    Main,
    /// Side-channel subagent spawned by the user via `/agent <name>`.
    /// Runs concurrently with the main agent on its own tokio task,
    /// independent of main's history.
    SideChannel {
        /// Stable id assigned at spawn time (e.g. `side-abc123…`).
        /// User can reference this id in `/agent cancel <id>`.
        id: String,
        /// AgentDef name from `.thclaws/agents/*.md` or plugin agent
        /// dirs (e.g. `translator`, `researcher`).
        agent_name: String,
    },
    /// Subagent spawned by the model via the `Task` tool. Different
    /// from `SideChannel` semantically — the model decided to spawn
    /// this, not the user.
    Subagent {
        /// AgentDef name.
        agent_name: String,
        /// Recursion depth (0 = direct child of main, capped at
        /// `DEFAULT_MAX_DEPTH = 3`).
        depth: usize,
    },
}

impl Default for AgentOrigin {
    fn default() -> Self {
        Self::Main
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub tool_name: String,
    pub input: Value,
    /// Optional short preview line the sink can show to the user.
    pub summary: Option<String>,
    /// Identity of the agent making this request. Used by the GUI to
    /// disambiguate concurrent permission requests across main +
    /// side-channel agents. Defaults to `Main`.
    pub originator: AgentOrigin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Approve this one call.
    Allow,
    /// Approve this call and every subsequent one from the same sink.
    AllowForSession,
    /// Deny. The agent surfaces this as a ToolResult with is_error=true.
    Deny,
}

#[async_trait]
pub trait ApprovalSink: Send + Sync {
    async fn approve(&self, req: &ApprovalRequest) -> ApprovalDecision;

    /// Reset any "allow for session" state held by this sink. Called on
    /// `NewSession` / `LoadSession` / `SessionDeletedExternal` so a yolo
    /// decision in session A doesn't auto-approve calls in session B.
    /// M6.20 BUG M2. Default is a no-op for sinks that don't track
    /// session-scoped state (Auto/Deny/Scripted).
    fn reset_session_flag(&self) {}

    /// `decided_by` value for the audit record (RFC 0001). Programmatic
    /// sinks report `policy`.
    fn audit_kind(&self) -> &'static str {
        "policy"
    }

    /// A payment no mandate covers (dev-plan/74). Separate from `approve`
    /// so a sink that auto-approves tools never auto-approves money: the
    /// default is Deny, and only sinks with a human behind them override it.
    async fn approve_payment(
        &self,
        _req: &crate::payments::PaymentApprovalRequest,
    ) -> crate::payments::PaymentDecision {
        crate::payments::PaymentDecision::Deny
    }

    /// Budgets granted through this sink, scoped to its session.
    fn payment_budgets(&self) -> Option<Arc<crate::payments::Budgets>> {
        None
    }

    /// A call an org policy rule marks `ask` (dev-plan/76 phase 3): a person
    /// must decide this one call. "Allow for session" never covers it, and
    /// the default is Deny so a sink with nobody behind it (auto, scripted,
    /// `-p`, team agents) refuses instead of approving. `reason` is the
    /// rule's text; the caller enforces `timeout` too.
    async fn approve_required(
        &self,
        _req: &ApprovalRequest,
        _reason: &str,
        _timeout: std::time::Duration,
    ) -> ApprovalDecision {
        ApprovalDecision::Deny
    }

    /// Whether `approve_required` can reach a person at all right now.
    /// `false` makes the caller refuse at once instead of waiting.
    fn can_ask_a_person(&self) -> bool {
        false
    }

    /// A call that would carry text from a collection closed to cloud AI off
    /// this machine (`cloudgate`). `Allow` = this once, `AllowForSession` =
    /// this tool for the rest of the chat. Default Deny: schedules, channels
    /// and auto-approve have nobody who can answer.
    async fn approve_closed(
        &self,
        _req: &ApprovalRequest,
        _reason: &str,
        _timeout: std::time::Duration,
    ) -> ApprovalDecision {
        ApprovalDecision::Deny
    }

    /// The first closed document in a folder: use it, which locks the folder
    /// to local models, or not. Nobody to ask is "not".
    async fn approve_folder_lock(
        &self,
        _req: &ApprovalRequest,
        _question: &str,
        _timeout: std::time::Duration,
    ) -> ApprovalDecision {
        ApprovalDecision::Deny
    }

    /// Whether the person already allowed `tool` for this chat.
    fn closed_allowed_for_chat(&self, _tool: &str) -> bool {
        false
    }

    fn allow_closed_for_chat(&self, _tool: &str) {}
}

/// Tools a person allowed for this chat in a closed-collection ask.
#[derive(Default)]
pub struct ClosedAllowed(Mutex<std::collections::HashSet<String>>);

impl ClosedAllowed {
    pub fn has(&self, tool: &str) -> bool {
        self.0.lock().map(|s| s.contains(tool)).unwrap_or(false)
    }
    pub fn add(&self, tool: &str) {
        if let Ok(mut s) = self.0.lock() {
            s.insert(tool.to_string());
        }
    }
    pub fn clear(&self) {
        if let Ok(mut s) = self.0.lock() {
            s.clear();
        }
    }
}

/// Always-allow sink. Matches `PermissionMode::Auto` behavior but can also be
/// used directly when the mode is `Ask` but the caller wants a bypass.
pub struct AutoApprover;

#[async_trait]
impl ApprovalSink for AutoApprover {
    fn audit_kind(&self) -> &'static str {
        "auto"
    }

    async fn approve(&self, _req: &ApprovalRequest) -> ApprovalDecision {
        ApprovalDecision::Allow
    }
}

/// Always-deny sink, for tests.
pub struct DenyApprover;

#[async_trait]
impl ApprovalSink for DenyApprover {
    async fn approve(&self, _req: &ApprovalRequest) -> ApprovalDecision {
        ApprovalDecision::Deny
    }
}

/// Scripted sink for integration tests. Plays back a queue of decisions.
/// `AllowForSession` flips an internal flag so subsequent calls auto-approve.
pub struct ScriptedApprover {
    decisions: std::sync::Mutex<std::collections::VecDeque<ApprovalDecision>>,
    session_allowed: AtomicBool,
    payments: std::sync::Mutex<std::collections::VecDeque<crate::payments::PaymentDecision>>,
    /// Every payment prompt this sink was shown, for assertions.
    pub payment_asks: std::sync::Mutex<Vec<crate::payments::PaymentApprovalRequest>>,
    budgets: Arc<crate::payments::Budgets>,
}

impl ScriptedApprover {
    pub fn new(decisions: Vec<ApprovalDecision>) -> Arc<Self> {
        Self::with_payments(decisions, Vec::new())
    }

    pub fn with_payments(
        decisions: Vec<ApprovalDecision>,
        payments: Vec<crate::payments::PaymentDecision>,
    ) -> Arc<Self> {
        Arc::new(Self {
            decisions: std::sync::Mutex::new(decisions.into()),
            session_allowed: AtomicBool::new(false),
            payments: std::sync::Mutex::new(payments.into()),
            payment_asks: Default::default(),
            budgets: crate::payments::Budgets::new(),
        })
    }
}

#[async_trait]
impl ApprovalSink for ScriptedApprover {
    async fn approve_payment(
        &self,
        req: &crate::payments::PaymentApprovalRequest,
    ) -> crate::payments::PaymentDecision {
        self.payment_asks.lock().unwrap().push(req.clone());
        self.payments
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(crate::payments::PaymentDecision::Deny)
    }

    fn payment_budgets(&self) -> Option<Arc<crate::payments::Budgets>> {
        Some(self.budgets.clone())
    }

    async fn approve(&self, _req: &ApprovalRequest) -> ApprovalDecision {
        if self.session_allowed.load(Ordering::Relaxed) {
            return ApprovalDecision::Allow;
        }
        let next = self
            .decisions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ApprovalDecision::Deny);
        if matches!(next, ApprovalDecision::AllowForSession) {
            self.session_allowed.store(true, Ordering::Relaxed);
            return ApprovalDecision::Allow;
        }
        next
    }
}

/// REPL-backed sink: prints a prompt on stdout and reads a line from stdin.
/// Supports `y/yes`, `n/no`, and `yolo` (= AllowForSession). Uses
/// `tokio::task::spawn_blocking` so the blocking I/O doesn't starve other tasks.
pub struct ReplApprover {
    closed_allowed: ClosedAllowed,
    session_allowed: AtomicBool,
    budgets: Arc<crate::payments::Budgets>,
}

impl ReplApprover {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

impl Default for ReplApprover {
    fn default() -> Self {
        Self {
            session_allowed: AtomicBool::new(false),
            budgets: crate::payments::Budgets::new(),
            closed_allowed: ClosedAllowed::default(),
        }
    }
}

#[async_trait]
impl ApprovalSink for ReplApprover {
    fn audit_kind(&self) -> &'static str {
        "repl"
    }

    fn reset_session_flag(&self) {
        self.session_allowed.store(false, Ordering::Relaxed);
        self.budgets.clear();
        self.closed_allowed.clear();
    }

    fn closed_allowed_for_chat(&self, tool: &str) -> bool {
        self.closed_allowed.has(tool)
    }

    fn allow_closed_for_chat(&self, tool: &str) {
        self.closed_allowed.add(tool)
    }

    async fn approve_folder_lock(
        &self,
        _req: &ApprovalRequest,
        question: &str,
        _timeout: std::time::Duration,
    ) -> ApprovalDecision {
        let prompt = format!(
            "\n\x1b[33m{question}\x1b[0m\n\x1b[90m[n] ไม่ใช้เอกสารนี้ / [y] ใช้เอกสารนี้ (โฟลเดอร์จะใช้ได้เฉพาะโมเดลในเครื่อง) ▸ \x1b[0m"
        );
        let answer = tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Write};
            let _ = std::io::stdout().write_all(prompt.as_bytes());
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            line.trim().to_lowercase()
        })
        .await
        .unwrap_or_default();
        match answer.as_str() {
            "y" | "yes" => ApprovalDecision::Allow,
            _ => ApprovalDecision::Deny,
        }
    }

    async fn approve_closed(
        &self,
        req: &ApprovalRequest,
        reason: &str,
        _timeout: std::time::Duration,
    ) -> ApprovalDecision {
        let preview = req.summary.clone().unwrap_or_default();
        let prompt = format!(
            "\n\x1b[33m{reason}\n  ({} {preview})\x1b[0m\n\x1b[90m[n] ไม่ส่ง / [y] ส่งครั้งนี้ / [c] ส่งได้ตลอดแชตนี้ ▸ \x1b[0m",
            req.tool_name
        );
        let answer = tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Write};
            let _ = std::io::stdout().write_all(prompt.as_bytes());
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            line.trim().to_lowercase()
        })
        .await
        .unwrap_or_default();
        match answer.as_str() {
            "y" | "yes" => ApprovalDecision::Allow,
            "c" | "chat" => ApprovalDecision::AllowForSession,
            _ => ApprovalDecision::Deny,
        }
    }

    fn payment_budgets(&self) -> Option<Arc<crate::payments::Budgets>> {
        Some(self.budgets.clone())
    }

    async fn approve_payment(
        &self,
        req: &crate::payments::PaymentApprovalRequest,
    ) -> crate::payments::PaymentDecision {
        let prompt = crate::payments::cli_prompt(req);
        let answer = tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Write};
            let _ = std::io::stdout().write_all(prompt.as_bytes());
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            line
        })
        .await
        .unwrap_or_default();
        crate::payments::parse_cli_answer(&answer, &req.quote)
    }

    fn can_ask_a_person(&self) -> bool {
        true
    }

    async fn approve_required(
        &self,
        req: &ApprovalRequest,
        reason: &str,
        _timeout: std::time::Duration,
    ) -> ApprovalDecision {
        let preview = req.summary.clone().unwrap_or_default();
        let prompt = format!(
            "\n\x1b[33m[approval required] {} {preview}\n  {reason}\x1b[0m\n\x1b[90m[y]es / [n]o ▸ \x1b[0m",
            req.tool_name
        );
        let answer = tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Write};
            let _ = std::io::stdout().write_all(prompt.as_bytes());
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            line.trim().to_lowercase()
        })
        .await
        .unwrap_or_default();
        if matches!(answer.as_str(), "y" | "yes") {
            ApprovalDecision::Allow
        } else {
            ApprovalDecision::Deny
        }
    }

    async fn approve(&self, req: &ApprovalRequest) -> ApprovalDecision {
        // "Allow for session" covers tool calls, not launching a new
        // program: an MCP spawn always reaches the user.
        if self.session_allowed.load(Ordering::Relaxed) && req.tool_name != MCP_SPAWN_TOOL {
            return ApprovalDecision::Allow;
        }
        let preview = req.summary.clone().unwrap_or_else(|| {
            serde_json::to_string(&crate::tool_display::redact_json_value(&req.input))
                .unwrap_or_default()
        });
        let prompt = format!(
            "\n\x1b[33m[approval] {} input={}\x1b[0m\n\x1b[90m[y]es / [n]o / yolo ▸ \x1b[0m",
            req.tool_name, preview
        );
        let answer = tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Write};
            let _ = std::io::stdout().write_all(prompt.as_bytes());
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            line.trim().to_lowercase()
        })
        .await
        .unwrap_or_default();

        match answer.as_str() {
            "y" | "yes" => ApprovalDecision::Allow,
            "yolo" => {
                if req.tool_name != MCP_SPAWN_TOOL {
                    self.session_allowed.store(true, Ordering::Relaxed);
                }
                ApprovalDecision::Allow
            }
            _ => ApprovalDecision::Deny,
        }
    }
}

/// One pending approval request that the GUI event loop should forward
/// to the frontend. The id is how we pair the user's response (coming
/// back via IPC) with the oneshot responder waiting inside
/// [`GuiApprover::approve`].
#[derive(Debug, Clone, Serialize)]
pub struct GuiApprovalRequest {
    pub id: u64,
    pub tool_name: String,
    pub input: Value,
    pub summary: Option<String>,
    /// Carried through from `ApprovalRequest.originator`. Frontend
    /// renders "Main" vs "translator (side)" based on this.
    pub originator: AgentOrigin,
    /// Set for a payment prompt (dev-plan/74): the frontend shows the
    /// payment modal (once / within a budget / deny) instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment: Option<Value>,
    /// Set when an org policy rule asks (dev-plan/76): the rule's reason.
    /// The modal shows it and offers no "allow for session".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    /// The request timed out; the frontend drops its modal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expired: bool,
    /// The call would send text from a collection closed to cloud AI off
    /// this machine: the modal offers "allow for this chat".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
    /// The first closed document in a folder: "use it (locks the folder)"
    /// or "don't use it".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub folder: bool,
}

impl GuiApprovalRequest {
    /// The `approval_request` frame every surface dispatches.
    pub fn frame(&self, redact: bool) -> Value {
        if self.expired {
            return serde_json::json!({"type": "approval_expired", "id": self.id});
        }
        let input = if redact {
            crate::tool_display::redact_json_value(&self.input)
        } else {
            self.input.clone()
        };
        let mut v = serde_json::json!({
            "type": "approval_request",
            "id": self.id,
            "tool_name": self.tool_name,
            "input": input,
            "summary": self.summary,
            "originator": self.originator,
        });
        if let Some(p) = &self.payment {
            v["payment"] = p.clone();
        }
        if let Some(r) = &self.policy {
            v["policy"] = Value::String(r.clone());
        }
        if self.closed {
            v["closed"] = Value::Bool(true);
        }
        if self.folder {
            v["folder"] = Value::Bool(true);
        }
        v
    }
}

/// Bridge between the agent's async `approve()` call and the GUI
/// webview. Each approval request:
///   1. registers a oneshot responder keyed by a fresh request id,
///   2. ships a [`GuiApprovalRequest`] over the outbound mpsc so the
///      event loop can render a modal in the frontend,
///   3. awaits the responder — the GUI event loop calls
///      [`GuiApprover::resolve`] when the user clicks a button.
///
/// `unresolved` also keeps the full request so the GUI forwarder can
/// re-dispatch periodically. Necessary because early-startup
/// dispatches can race the webview's React mount: `evaluate_script`
/// runs before `window.__thclaws_dispatch` is defined and the call
/// silently no-ops. Retrying until the user's response arrives
/// (identified by id) avoids that race without complicating the
/// frontend with a "ready" handshake.
pub struct GuiApprover {
    tx: mpsc::UnboundedSender<GuiApprovalRequest>,
    pending: Mutex<HashMap<u64, oneshot::Sender<ApprovalDecision>>>,
    #[allow(clippy::type_complexity)]
    pending_pay: Mutex<
        HashMap<
            u64,
            (
                oneshot::Sender<crate::payments::PaymentDecision>,
                crate::payments::Quote,
            ),
        >,
    >,
    unresolved: Mutex<HashMap<u64, GuiApprovalRequest>>,
    next_id: AtomicU64,
    session_allowed: AtomicBool,
    budgets: Arc<crate::payments::Budgets>,
    /// Whether anyone is there to answer right now (multiuser: the member
    /// has a browser tab open). `None` = assume yes, as on the desktop.
    presence: Mutex<Option<Presence>>,
    closed_allowed: ClosedAllowed,
}

type Presence = Arc<dyn Fn() -> bool + Send + Sync>;

impl GuiApprover {
    /// Returns the approver plus the receiver end the GUI event loop
    /// must drain (one request per forwarded frontend dispatch).
    pub fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<GuiApprovalRequest>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let approver = Arc::new(Self {
            tx,
            pending: Mutex::new(HashMap::new()),
            pending_pay: Mutex::new(HashMap::new()),
            unresolved: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            session_allowed: AtomicBool::new(false),
            budgets: crate::payments::Budgets::new(),
            presence: Mutex::new(None),
            closed_allowed: ClosedAllowed::default(),
        });
        (approver, rx)
    }

    /// Tell `can_ask_a_person` how to see whether anyone is connected.
    pub fn set_presence(&self, f: impl Fn() -> bool + Send + Sync + 'static) {
        if let Ok(mut p) = self.presence.lock() {
            *p = Some(Arc::new(f));
        }
    }

    /// Satisfy the outstanding approve() call for `id`. Called by the
    /// GUI event loop when the user clicks Allow / AllowForSession /
    /// Deny in the approval modal.
    pub fn resolve(&self, id: u64, decision: ApprovalDecision) {
        if let Ok(mut u) = self.unresolved.lock() {
            u.remove(&id);
        }
        let responder = self.pending.lock().ok().and_then(|mut m| m.remove(&id));
        if let Some(responder) = responder {
            let _ = responder.send(decision);
        }
    }

    /// Routes an `approval_response` frame: a payment prompt takes
    /// `once` / `budget` (+ `budget: {total, per_tx}`) / `deny`; any other
    /// prompt takes `allow` / `allow_for_session` / `deny`.
    pub fn resolve_frame(&self, msg: &Value) {
        let id = msg.get("id").and_then(Value::as_u64).unwrap_or(0);
        let decision = msg
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or("deny");
        let pay = self.pending_pay.lock().ok().and_then(|mut m| m.remove(&id));
        if let Some((responder, quote)) = pay {
            if let Ok(mut u) = self.unresolved.lock() {
                u.remove(&id);
            }
            let d = crate::payments::parse_gui_decision(decision, msg.get("budget"), &quote);
            let _ = responder.send(d);
            return;
        }
        self.resolve(
            id,
            match decision {
                "allow" => ApprovalDecision::Allow,
                "allow_for_session" => ApprovalDecision::AllowForSession,
                _ => ApprovalDecision::Deny,
            },
        );
    }

    async fn ask_person(
        &self,
        req: &ApprovalRequest,
        reason: &str,
        timeout: std::time::Duration,
        closed: bool,
        folder: bool,
    ) -> ApprovalDecision {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(id, resp_tx);
        }
        let out = GuiApprovalRequest {
            id,
            tool_name: req.tool_name.clone(),
            input: req.input.clone(),
            summary: req.summary.clone(),
            originator: req.originator.clone(),
            payment: None,
            policy: Some(reason.to_string()),
            expired: false,
            closed,
            folder,
        };
        if let Ok(mut u) = self.unresolved.lock() {
            u.insert(id, out.clone());
        }
        if self.tx.send(out.clone()).is_err() {
            self.forget(id);
            return ApprovalDecision::Deny;
        }
        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(d)) => d,
            Ok(Err(_)) => ApprovalDecision::Deny,
            Err(_) => {
                self.forget(id);
                let _ = self.tx.send(GuiApprovalRequest {
                    expired: true,
                    ..out
                });
                ApprovalDecision::Deny
            }
        }
    }

    fn forget(&self, id: u64) {
        if let Ok(mut p) = self.pending.lock() {
            p.remove(&id);
        }
        if let Ok(mut u) = self.unresolved.lock() {
            u.remove(&id);
        }
    }

    /// Snapshot of still-unresolved requests. The GUI forwarder polls
    /// this on a timer to redispatch anything the webview may have
    /// missed during its initial load.
    pub fn unresolved_requests(&self) -> Vec<GuiApprovalRequest> {
        self.unresolved
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ApprovalSink for GuiApprover {
    fn audit_kind(&self) -> &'static str {
        "gui"
    }

    fn reset_session_flag(&self) {
        self.session_allowed.store(false, Ordering::Relaxed);
        self.budgets.clear();
        self.closed_allowed.clear();
    }

    fn closed_allowed_for_chat(&self, tool: &str) -> bool {
        self.closed_allowed.has(tool)
    }

    fn allow_closed_for_chat(&self, tool: &str) {
        self.closed_allowed.add(tool)
    }

    /// Multiuser (a presence check is set) refuses: one member must not
    /// release a shared box's closed text.
    async fn approve_closed(
        &self,
        req: &ApprovalRequest,
        reason: &str,
        timeout: std::time::Duration,
    ) -> ApprovalDecision {
        if self.presence.lock().map(|p| p.is_some()).unwrap_or(true) {
            return ApprovalDecision::Deny;
        }
        self.ask_person(req, reason, timeout, true, false).await
    }

    /// Multiuser refuses: one member must not lock a shared folder.
    async fn approve_folder_lock(
        &self,
        req: &ApprovalRequest,
        question: &str,
        timeout: std::time::Duration,
    ) -> ApprovalDecision {
        if self.presence.lock().map(|p| p.is_some()).unwrap_or(true) {
            return ApprovalDecision::Deny;
        }
        self.ask_person(req, question, timeout, true, true).await
    }

    fn payment_budgets(&self) -> Option<Arc<crate::payments::Budgets>> {
        Some(self.budgets.clone())
    }

    async fn approve_payment(
        &self,
        req: &crate::payments::PaymentApprovalRequest,
    ) -> crate::payments::PaymentDecision {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending_pay.lock() {
            pending.insert(id, (resp_tx, req.quote.clone()));
        }
        let out = GuiApprovalRequest {
            id,
            tool_name: req.tool_name.clone(),
            input: serde_json::to_value(&req.quote).unwrap_or_default(),
            summary: Some(crate::payments::summary_line(req)),
            originator: req.originator.clone(),
            payment: Some(crate::payments::gui_payload(req)),
            policy: None,
            expired: false,
            closed: false,
            folder: false,
        };
        if let Ok(mut u) = self.unresolved.lock() {
            u.insert(id, out.clone());
        }
        if self.tx.send(out).is_err() {
            if let Ok(mut p) = self.pending_pay.lock() {
                p.remove(&id);
            }
            if let Ok(mut u) = self.unresolved.lock() {
                u.remove(&id);
            }
            return crate::payments::PaymentDecision::Deny;
        }
        resp_rx
            .await
            .unwrap_or(crate::payments::PaymentDecision::Deny)
    }

    fn can_ask_a_person(&self) -> bool {
        let here = self
            .presence
            .lock()
            .ok()
            .and_then(|p| p.clone())
            .map_or(true, |f| f());
        here && !self.tx.is_closed()
    }

    async fn approve_required(
        &self,
        req: &ApprovalRequest,
        reason: &str,
        timeout: std::time::Duration,
    ) -> ApprovalDecision {
        // One call, not the session: AllowForSession sets no flag here.
        match self.ask_person(req, reason, timeout, false, false).await {
            ApprovalDecision::Deny => ApprovalDecision::Deny,
            _ => ApprovalDecision::Allow,
        }
    }

    async fn approve(&self, req: &ApprovalRequest) -> ApprovalDecision {
        // "Allow for session" covers tool calls, not launching a new
        // program: an MCP spawn always reaches the user.
        if self.session_allowed.load(Ordering::Relaxed) && req.tool_name != MCP_SPAWN_TOOL {
            return ApprovalDecision::Allow;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(id, resp_tx);
        }
        let out = GuiApprovalRequest {
            id,
            tool_name: req.tool_name.clone(),
            input: req.input.clone(),
            summary: req.summary.clone(),
            originator: req.originator.clone(),
            payment: None,
            policy: None,
            expired: false,
            closed: false,
            folder: false,
        };
        if let Ok(mut u) = self.unresolved.lock() {
            u.insert(id, out.clone());
        }
        if self.tx.send(out).is_err() {
            if let Ok(mut pending) = self.pending.lock() {
                pending.remove(&id);
            }
            if let Ok(mut u) = self.unresolved.lock() {
                u.remove(&id);
            }
            return ApprovalDecision::Deny;
        }
        match resp_rx.await {
            Ok(ApprovalDecision::AllowForSession) => {
                if req.tool_name != MCP_SPAWN_TOOL {
                    self.session_allowed.store(true, Ordering::Relaxed);
                }
                ApprovalDecision::Allow
            }
            Ok(d) => d,
            Err(_) => ApprovalDecision::Deny,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn auto_approver_always_allows() {
        let a = AutoApprover;
        let req = ApprovalRequest {
            tool_name: "X".into(),
            input: serde_json::json!({}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        assert_eq!(a.approve(&req).await, ApprovalDecision::Allow);
    }

    #[tokio::test]
    async fn a_policy_ask_never_auto_approves() {
        let req = ApprovalRequest {
            tool_name: "X".into(),
            input: serde_json::json!({}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        let a = AutoApprover;
        assert!(!a.can_ask_a_person());
        assert_eq!(
            a.approve_required(&req, "r", std::time::Duration::from_secs(1))
                .await,
            ApprovalDecision::Deny
        );
    }

    #[tokio::test]
    async fn closed_ask_keeps_allow_for_this_chat_and_multiuser_refuses() {
        let (g, mut rx) = GuiApprover::new();
        let req = ApprovalRequest {
            tool_name: "WebFetch".into(),
            input: serde_json::json!({"url": "x"}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        let g2 = g.clone();
        let r = req.clone();
        let t = tokio::spawn(async move {
            g2.approve_closed(&r, "closed", std::time::Duration::from_secs(5))
                .await
        });
        let out = rx.recv().await.unwrap();
        assert!(out.closed && out.frame(false)["closed"] == true);
        g.resolve(out.id, ApprovalDecision::AllowForSession);
        assert_eq!(t.await.unwrap(), ApprovalDecision::AllowForSession);
        assert!(!g.closed_allowed_for_chat("WebFetch"));
        g.allow_closed_for_chat("WebFetch");
        assert!(g.closed_allowed_for_chat("WebFetch"));
        g.reset_session_flag();
        assert!(!g.closed_allowed_for_chat("WebFetch"));
        g.set_presence(|| true);
        assert_eq!(
            g.approve_closed(&req, "closed", std::time::Duration::from_secs(1))
                .await,
            ApprovalDecision::Deny
        );
        assert_eq!(
            AutoApprover
                .approve_closed(&req, "closed", std::time::Duration::from_secs(1))
                .await,
            ApprovalDecision::Deny
        );
    }

    #[tokio::test]
    async fn allow_for_session_does_not_cover_a_policy_ask() {
        let (g, mut rx) = GuiApprover::new();
        let req = ApprovalRequest {
            tool_name: "Bash".into(),
            input: serde_json::json!({"command": "rm x"}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        let g2 = g.clone();
        let r = req.clone();
        let t = tokio::spawn(async move {
            g2.approve_required(
                &r,
                "deletes need approval",
                std::time::Duration::from_secs(5),
            )
            .await
        });
        let sent = rx.recv().await.unwrap();
        assert_eq!(sent.policy.as_deref(), Some("deletes need approval"));
        g.resolve(sent.id, ApprovalDecision::AllowForSession);
        assert_eq!(t.await.unwrap(), ApprovalDecision::Allow);
        // The next policy ask still goes to the person.
        let g3 = g.clone();
        let t2 = tokio::spawn(async move {
            g3.approve_required(
                &req,
                "deletes need approval",
                std::time::Duration::from_secs(5),
            )
            .await
        });
        let again = rx.recv().await.unwrap();
        g.resolve(again.id, ApprovalDecision::Deny);
        assert_eq!(t2.await.unwrap(), ApprovalDecision::Deny);
    }

    #[test]
    fn closed_gui_channel_means_nobody_to_ask() {
        let (g, rx) = GuiApprover::new();
        assert!(g.can_ask_a_person());
        drop(rx);
        assert!(!g.can_ask_a_person());
    }

    #[tokio::test]
    async fn deny_approver_always_denies() {
        let d = DenyApprover;
        let req = ApprovalRequest {
            tool_name: "X".into(),
            input: serde_json::json!({}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        assert_eq!(d.approve(&req).await, ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn scripted_approver_plays_back_queue_and_defaults_to_deny() {
        let a = ScriptedApprover::new(vec![ApprovalDecision::Allow, ApprovalDecision::Deny]);
        let req = ApprovalRequest {
            tool_name: "T".into(),
            input: serde_json::json!({}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        assert_eq!(a.approve(&req).await, ApprovalDecision::Allow);
        assert_eq!(a.approve(&req).await, ApprovalDecision::Deny);
        // Queue exhausted → defaults to Deny
        assert_eq!(a.approve(&req).await, ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn allow_for_session_sticks_after_first_call() {
        let a = ScriptedApprover::new(vec![ApprovalDecision::AllowForSession]);
        let req = ApprovalRequest {
            tool_name: "T".into(),
            input: serde_json::json!({}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        // First call resolves AllowForSession → Allow (and sets the flag).
        assert_eq!(a.approve(&req).await, ApprovalDecision::Allow);
        // Subsequent calls auto-allow even though the queue is empty.
        assert_eq!(a.approve(&req).await, ApprovalDecision::Allow);
        assert_eq!(a.approve(&req).await, ApprovalDecision::Allow);
    }

    #[tokio::test]
    async fn gui_approver_round_trip() {
        let (approver, mut rx) = GuiApprover::new();
        let req = ApprovalRequest {
            tool_name: "Write".into(),
            input: serde_json::json!({"path": "foo.txt"}),
            summary: Some("Write to foo.txt".into()),
            originator: AgentOrigin::Main,
        };
        let approver_for_task = approver.clone();
        let call = tokio::spawn(async move { approver_for_task.approve(&req).await });
        let outbound = rx.recv().await.expect("request forwarded");
        assert_eq!(outbound.tool_name, "Write");
        approver.resolve(outbound.id, ApprovalDecision::Allow);
        assert_eq!(call.await.unwrap(), ApprovalDecision::Allow);
    }

    /// `originator` field on ApprovalRequest must round-trip into
    /// the GuiApprovalRequest forwarded to the frontend, with the
    /// SideChannel variant preserving id + agent_name. Frontend uses
    /// these to render "translator (side) wants to run Bash".
    #[tokio::test]
    async fn gui_approver_propagates_side_channel_originator() {
        let (approver, mut rx) = GuiApprover::new();
        let req = ApprovalRequest {
            tool_name: "Bash".into(),
            input: serde_json::json!({"command": "ls"}),
            summary: None,
            originator: AgentOrigin::SideChannel {
                id: "side-abc123".into(),
                agent_name: "translator".into(),
            },
        };
        let approver_c = approver.clone();
        let call = tokio::spawn(async move { approver_c.approve(&req).await });
        let outbound = rx.recv().await.expect("request forwarded");
        match &outbound.originator {
            AgentOrigin::SideChannel { id, agent_name } => {
                assert_eq!(id, "side-abc123");
                assert_eq!(agent_name, "translator");
            }
            other => panic!("expected SideChannel, got {other:?}"),
        }
        approver.resolve(outbound.id, ApprovalDecision::Allow);
        let _ = call.await;
    }

    #[test]
    fn agent_origin_default_is_main() {
        assert_eq!(AgentOrigin::default(), AgentOrigin::Main);
    }

    #[test]
    fn agent_origin_serializes_with_kind_tag() {
        let main = serde_json::to_value(AgentOrigin::Main).unwrap();
        assert_eq!(main, serde_json::json!({"kind": "main"}));
        let side = serde_json::to_value(AgentOrigin::SideChannel {
            id: "side-1".into(),
            agent_name: "translator".into(),
        })
        .unwrap();
        assert_eq!(
            side,
            serde_json::json!({
                "kind": "side_channel",
                "id": "side-1",
                "agent_name": "translator",
            })
        );
        let sub = serde_json::to_value(AgentOrigin::Subagent {
            agent_name: "researcher".into(),
            depth: 1,
        })
        .unwrap();
        assert_eq!(
            sub,
            serde_json::json!({
                "kind": "subagent",
                "agent_name": "researcher",
                "depth": 1,
            })
        );
    }

    #[tokio::test]
    async fn gui_approver_allow_for_session_sticks() {
        let (approver, mut rx) = GuiApprover::new();
        let req = ApprovalRequest {
            tool_name: "Bash".into(),
            input: serde_json::json!({"command": "ls"}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        // First call: user picks AllowForSession → Allow + flag flips.
        let approver_c = approver.clone();
        let req_c = req.clone();
        let first = tokio::spawn(async move { approver_c.approve(&req_c).await });
        let outbound = rx.recv().await.unwrap();
        approver.resolve(outbound.id, ApprovalDecision::AllowForSession);
        assert_eq!(first.await.unwrap(), ApprovalDecision::Allow);
        // Second call: auto-allow without forwarding a new request.
        assert_eq!(approver.approve(&req).await, ApprovalDecision::Allow);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn gui_approver_denies_when_receiver_dropped() {
        let (approver, rx) = GuiApprover::new();
        drop(rx);
        let req = ApprovalRequest {
            tool_name: "Write".into(),
            input: serde_json::json!({}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        assert_eq!(approver.approve(&req).await, ApprovalDecision::Deny);
    }

    /// M6.20 BUG M2: AllowForSession's "yolo" flag must be cleared on
    /// `reset_session_flag()` so a session swap forces fresh prompts
    /// instead of inheriting auto-approve from the prior session.
    #[tokio::test]
    async fn gui_approver_reset_session_flag_clears_yolo() {
        let (approver, mut rx) = GuiApprover::new();
        let req = ApprovalRequest {
            tool_name: "Bash".into(),
            input: serde_json::json!({"command": "ls"}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        // Set the yolo flag.
        let approver_c = approver.clone();
        let req_c = req.clone();
        let first = tokio::spawn(async move { approver_c.approve(&req_c).await });
        let outbound = rx.recv().await.unwrap();
        approver.resolve(outbound.id, ApprovalDecision::AllowForSession);
        assert_eq!(first.await.unwrap(), ApprovalDecision::Allow);
        // Reset — flag should clear.
        ApprovalSink::reset_session_flag(approver.as_ref());
        // Next call must forward a fresh request (proves flag is off);
        // resolve with Deny to check the round-trip works.
        let approver_c = approver.clone();
        let req_c = req.clone();
        let second = tokio::spawn(async move { approver_c.approve(&req_c).await });
        let outbound = rx.recv().await.expect("request forwarded again");
        approver.resolve(outbound.id, ApprovalDecision::Deny);
        assert_eq!(second.await.unwrap(), ApprovalDecision::Deny);
    }

    /// M6.20 BUG M2: same contract for the CLI sink.
    #[tokio::test]
    async fn repl_approver_reset_session_flag_clears_yolo() {
        let approver = ReplApprover::new();
        // Simulate yolo flip via the internal flag (no stdin in tests).
        approver.session_allowed.store(true, Ordering::Relaxed);
        let req = ApprovalRequest {
            tool_name: "Bash".into(),
            input: serde_json::json!({"command": "ls"}),
            summary: None,
            originator: AgentOrigin::Main,
        };
        // Flag set → auto-allow.
        assert_eq!(approver.approve(&req).await, ApprovalDecision::Allow);
        // Reset clears it.
        ApprovalSink::reset_session_flag(approver.as_ref());
        assert!(!approver.session_allowed.load(Ordering::Relaxed));
    }

    #[test]
    fn permission_mode_default_is_ask() {
        assert_eq!(PermissionMode::default(), PermissionMode::Ask);
    }

    #[test]
    fn permission_mode_serde_lowercase() {
        assert_eq!(
            serde_json::to_string(&PermissionMode::Auto).unwrap(),
            "\"auto\""
        );
        assert_eq!(
            serde_json::to_string(&PermissionMode::Ask).unwrap(),
            "\"ask\""
        );
    }
}
