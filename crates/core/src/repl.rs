//! Interactive REPL loop + slash-command dispatcher.
//!
//! The pure-logic pieces (slash parsing, help rendering, provider factory)
//! are unit-tested. `run_repl` is the interactive entry point; it can only
//! be smoke-tested manually by running the `thclaws` binary.

use crate::agent::{Agent, AgentEvent};
use crate::config::{AppConfig, ProjectConfig};
use crate::error::{Error, Result};
use crate::mcp::{McpClient, McpServerConfig, McpTool};
use crate::permissions::{PermissionMode, ReplApprover};
use crate::providers::{
    anthropic::AnthropicProvider, gemini::GeminiProvider, ollama::OllamaProvider,
    ollama_cloud::OllamaCloudProvider, openai::OpenAIProvider, opencode_go::OpencodeGoProvider,
    Provider, ProviderKind,
};
use crate::session::{Session, SessionStore};
use crate::subagent::{ProductionAgentFactory, SubAgentTool};
use crate::tools::ToolRegistry;
use futures::StreamExt;
use rustyline::error::ReadlineError;
use std::io::Write;
use std::sync::Arc;

const COLOR_RESET: &str = "\x1b[0m";
const COLOR_DIM: &str = "\x1b[90m";
const COLOR_GREEN: &str = "\x1b[32m";
const COLOR_CYAN: &str = "\x1b[36m";
const COLOR_YELLOW: &str = "\x1b[33m";
const COLOR_BOLD: &str = "\x1b[1m";
const COLOR_RED: &str = "\x1b[31m";

const REPL_PROMPT: &str = "❯ ";

/// Read an input line, retrying transient read/decode errors. Only EOF and
/// interrupt end the interactive session.
fn read_line_with_retry<F, E>(mut read: F, mut report_error: E) -> Option<String>
where
    F: FnMut() -> std::result::Result<String, ReadlineError>,
    E: FnMut(&ReadlineError),
{
    loop {
        match read() {
            Ok(line) => return Some(line),
            Err(ReadlineError::Eof | ReadlineError::Interrupted) => return None,
            Err(err) => report_error(&err),
        }
    }
}

/// Compact display of a token count: <1k as raw, 1k–9.9k as `X.Yk`,
/// 10k+ as `XXk`, 1M+ as `X.YM`. Used in the workflow run summary
/// (dev-plan/32 Stage I).
fn format_token_count(n: u64) -> String {
    if n < 1_000 {
        format!("{n}")
    } else if n < 10_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else if n < 1_000_000 {
        format!("{}k", n / 1_000)
    } else {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    }
}

fn readline_config() -> rustyline::Config {
    let builder = rustyline::Config::builder();
    #[cfg(windows)]
    let builder = builder.behavior(rustyline::Behavior::PreferTerm);
    builder.build()
}

/// Number of codepoints in the last `n` grapheme clusters of `before`
/// (the text left of the cursor). Drives grapheme-aware Backspace so a
/// single press deletes a whole user-perceived character — Thai/Lao
/// consonant + vowel/tone marks, Hindi/Arabic combining marks, emoji ZWJ
/// sequences — instead of orphaning one codepoint at a time. `0` when
/// `before` is empty (caller falls back to rustyline's default).
fn grapheme_backspace_chars(before: &str, n: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    before
        .graphemes(true)
        .rev()
        .take(n.max(1))
        .map(|g| g.chars().count())
        .sum()
}

/// rustyline keybinding: make Backspace delete a grapheme cluster rather
/// than a single codepoint. The default Backspace is
/// `Cmd::Kill(Movement::BackwardChar(1))`; we generalise the count to the
/// cluster size at the cursor. Avoids vendoring/forking rustyline (cf.
/// thClaws#126) — it's the public `ConditionalEventHandler` API.
struct GraphemeBackspace;

impl rustyline::ConditionalEventHandler for GraphemeBackspace {
    fn handle(
        &self,
        _evt: &rustyline::Event,
        n: rustyline::RepeatCount,
        _positive: bool,
        ctx: &rustyline::EventContext,
    ) -> Option<rustyline::Cmd> {
        let before = &ctx.line()[..ctx.pos()];
        let chars = grapheme_backspace_chars(before, n);
        // At beginning-of-line (nothing to delete) defer to the default.
        if chars == 0 {
            return None;
        }
        Some(rustyline::Cmd::Kill(rustyline::Movement::BackwardChar(
            chars,
        )))
    }
}
/// Render the current plan as a coloured ANSI block for the CLI
/// terminal — analogue of the right-side `PlanSidebar` component the
/// GUI chat tab gets. M5 CLI parity. Called from the agent loop after
/// any plan-tool ToolCallResult so the user sees the live state inline:
///
/// ```text
/// ─── plan: 4 steps · 2 done · current step 3 ───────
///   ✓ 1. Scaffold project
///   ✓ 2. Install dependencies
///   ◉ 3. Run tests
///     4. Deploy
/// ─────────────────────────────────────────────────
/// ```
///
/// Status glyphs: ✓ done · ◉ in_progress (yellow) · ✕ failed (red) ·
/// space todo. Notes (failure reasons, "skipped by user") render
/// dim-italic-ish below the step.
fn format_plan_for_cli(plan: &crate::tools::plan_state::Plan) -> String {
    use crate::tools::plan_state::StepStatus;
    let total = plan.steps.len();
    let done = plan
        .steps
        .iter()
        .filter(|s| s.status == StepStatus::Done)
        .count();
    let current = plan
        .steps
        .iter()
        .position(|s| s.status == StepStatus::InProgress);

    let header = match current {
        Some(idx) => format!(
            "─── plan: {total} step{plural} · {done} done · current step {n} ───",
            plural = if total == 1 { "" } else { "s" },
            n = idx + 1,
        ),
        None if done == total => format!("─── plan: {total} steps · all complete ───"),
        None => format!(
            "─── plan: {total} step{plural} · {done} done ───",
            plural = if total == 1 { "" } else { "s" },
        ),
    };

    let mut out = String::new();
    out.push_str(&format!("\n{COLOR_CYAN}{header}{COLOR_RESET}\n"));
    for (i, step) in plan.steps.iter().enumerate() {
        let (glyph, color) = match step.status {
            StepStatus::Done => ("✓", COLOR_GREEN),
            StepStatus::InProgress => ("◉", COLOR_YELLOW),
            StepStatus::Failed => ("✕", COLOR_RED),
            StepStatus::Todo => (" ", COLOR_DIM),
        };
        out.push_str(&format!(
            "  {color}{glyph}{COLOR_RESET} {dim}{n}.{COLOR_RESET} {title}\n",
            n = i + 1,
            dim = if step.status == StepStatus::Todo {
                COLOR_DIM
            } else {
                ""
            },
            title = step.title,
        ));
        if let Some(note) = &step.note {
            if !note.trim().is_empty() {
                let note_color = if step.status == StepStatus::Failed {
                    COLOR_RED
                } else {
                    COLOR_DIM
                };
                out.push_str(&format!("       {note_color}({note}){COLOR_RESET}\n"));
            }
        }
        // M6.3: render the cross-step output below the title for Done
        // steps so the user can see what each step produced. Truncate
        // long values for the CLI; the sidebar gets to show more.
        if let Some(output) = &step.output {
            if !output.trim().is_empty() {
                let preview: String = output.chars().take(120).collect();
                let suffix = if output.chars().count() > 120 {
                    "…"
                } else {
                    ""
                };
                out.push_str(&format!(
                    "       {COLOR_DIM}→ {preview}{suffix}{COLOR_RESET}\n",
                ));
            }
        }
    }
    let footer = "─".repeat(header.chars().count());
    out.push_str(&format!("{COLOR_CYAN}{footer}{COLOR_RESET}\n"));
    out
}

/// Set of tool names that mutate plan state — used to gate the CLI
/// plan-block render so we don't print a plan after every Read or
/// Bash. Matches the registry names exactly.
const PLAN_TOOL_NAMES: &[&str] = &[
    "SubmitPlan",
    "UpdatePlanStep",
    "EnterPlanMode",
    "ExitPlanMode",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Help,
    Quit,
    Clear,
    History,
    Model(String),
    Models,
    /// Download the model catalogue from the thclaws.ai endpoint and
    /// update the local cache. Used by the `/models refresh` UI path
    /// and by the daily auto-refresh background task.
    ModelsRefresh,
    /// Set a per-`provider/model` user override for context window.
    /// Defaults to user-global scope (`~/.config/thclaws/settings.json`);
    /// `--project` scopes to `.thclaws/settings.json` of the current
    /// working directory. Override wins over every catalogue layer at
    /// lookup time.
    ModelsSetContext {
        key: String,
        size: u32,
        project: bool,
    },
    /// Remove a `provider/model` override. Falls back to whatever the
    /// next catalogue layer says.
    ModelsUnsetContext {
        key: String,
        project: bool,
    },
    Provider(String),
    Providers,
    Config {
        key: String,
        value: String,
    },
    /// Session-level cost counter shown alongside the per-turn token
    /// line. `reset: true` zeroes the accumulator; `reset: false`
    /// prints the current value.
    Cost {
        reset: bool,
    },
    Save,
    Load(String),
    Sessions,
    Rename(String),
    MemoryList,
    MemoryRead(String),
    /// M6.26 BUG #2: write a memory entry. `body` carries an inline
    /// content string when `--body` was passed; `None` means open
    /// $EDITOR (CLI) or fall back to a one-shot scaffold (GUI).
    MemoryWrite {
        name: String,
        body: Option<String>,
        type_: Option<String>,
        description: Option<String>,
    },
    /// M6.26 BUG #2: append a chunk to an entry.
    MemoryAppend {
        name: String,
        body: String,
    },
    /// M6.26 BUG #2: edit an existing entry — same as Write but
    /// pre-fills the editor with current content. CLI only.
    MemoryEdit(String),
    /// M6.26 BUG #2: delete an entry. `yes` skips the confirmation prompt.
    MemoryDelete {
        name: String,
        yes: bool,
    },
    /// M6.29: start an iteration loop. Either fixed interval (`/loop 30s
    /// <body>`) or self-paced (`/loop <body>`, default 5min). `body` is
    /// the line the loop fires each iteration — slash command, bare
    /// prompt, or any input the worker would normally accept.
    Loop {
        interval_secs: Option<u64>,
        body: String,
    },
    /// M6.29: stop the active loop. No-op if none running.
    LoopStop,
    /// M6.29: show active loop status.
    LoopStatus,
    /// M6.29: start a new goal with audit-driven completion. `objective`
    /// is the user-supplied task; budgets are optional.
    GoalStart {
        objective: String,
        budget_tokens: Option<u64>,
        budget_time_secs: Option<u64>,
        /// Phase D1: when true, the worker auto-queues the next
        /// `/goal continue` after each finishing turn (provided the
        /// turn made tool calls, status is still Active, and no /loop
        /// is wrapping). Opt-in via `--auto` on /goal start so the
        /// default behavior (manual or /loop-driven continuation)
        /// stays unchanged.
        auto_continue: bool,
        /// Engine-enforced completion artifacts — files that must exist
        /// on disk before `MarkGoalComplete` is accepted. From
        /// `--require <path>` (repeatable). Empty = prompt-level done only.
        require_paths: Vec<String>,
    },
    /// M6.29: show current goal state + budget consumption.
    GoalStatus,
    /// M6.29: fire one iteration toward the goal. Builds the audit
    /// prompt and runs an agent turn. Composable with `/loop /goal continue`.
    GoalContinue,
    /// M6.29: manually mark the goal complete. Bypasses the audit
    /// (use sparingly — the audit exists for a reason).
    GoalComplete {
        reason: Option<String>,
    },
    /// M6.29: abandon the goal with an optional reason.
    GoalAbandon {
        reason: Option<String>,
    },
    /// M6.29: show the goal's full text + budgets.
    GoalShow,
    /// M6.39.2: spawn a background research job. Pipeline runs outside
    /// the agent loop, writes synthesized result to KMS as a permanent
    /// note. Optional knobs (kms target, min/max iter, score threshold,
    /// budgets) override `JobConfig::default()`.
    ResearchStart {
        query: String,
        kms_target: Option<String>,
        min_iter: Option<u32>,
        max_iter: Option<u32>,
        /// Score threshold as integer percent (0-100). Stored this way
        /// because `SlashCommand` derives `Eq`, which `f32` can't satisfy
        /// (NaN). Converted to `f32` at dispatch time when applying to
        /// `JobConfig`.
        score_threshold_pct: Option<u32>,
        /// M6.39.6: cap on KMS pages emitted per research run (legacy).
        max_pages: Option<u32>,
        /// v2 (dev-plan/58): ceiling on notes incl. the MOC.
        max_notes: Option<u32>,
        /// v2: novelty stop threshold as integer percent.
        novelty_pct: Option<u32>,
        append: bool,
        dry_run: bool,
        legacy: bool,
        budget_time_secs: Option<u64>,
        /// v2: model for the per-source digest calls.
        digest_model: Option<String>,
        /// v2: `--lang th|en|…` for note bodies, claims and titles.
        language: Option<String>,
    },
    /// `/research refresh [<kms>] <slug>…` or `--all [--older-than N]`:
    /// re-research existing notes and merge what is new into them.
    ResearchRefresh {
        kms: Option<String>,
        slugs: Vec<String>,
        all: bool,
        older_than_days: Option<u32>,
        digest_model: Option<String>,
        language: Option<String>,
    },
    /// `/research list` — show all running + recently completed jobs.
    ResearchList,
    /// `/research status <id>` — detailed view of one job.
    ResearchStatus {
        id: String,
    },
    /// `/research show <id>` — print the synthesized result if done,
    /// or current phase if still running.
    ResearchShow {
        id: String,
    },
    /// `/research cancel <id>` — signal cancel to the job.
    ResearchCancel {
        id: String,
    },
    /// `/research wait <id>` — block REPL until the job is terminal
    /// (Done/Cancelled/Failed). Useful for scripting.
    ResearchWait {
        id: String,
    },
    Mcp,
    /// `/tools` — deterministic dump of the actually-registered tools
    /// (ground truth from the ToolRegistry, gate/env filtered), so users
    /// don't rely on the model's prose enumeration.
    Tools,
    McpAdd {
        name: String,
        url: String,
        user: bool,
        /// Optional HTTP headers from repeatable `--header "K: V"` flags.
        /// Values may contain `${VAR}` — resolved from the environment at
        /// connection time so secrets stay out of mcp.json.
        headers: Vec<(String, String)>,
    },
    /// `/mcp add <name> <command> [args...]` — stdio transport, sibling
    /// of `McpAdd` (HTTP). Routed by `parse_mcp_subcommand` based on
    /// whether the first positional arg looks like a URL.
    McpAddStdio {
        name: String,
        command: String,
        args: Vec<String>,
        user: bool,
    },
    McpRemove {
        name: String,
        user: bool,
    },
    /// `/mcp reauth <name>` — re-authorize a remote (HTTP) MCP server.
    /// Clears any cached token for that server and runs a fresh OAuth
    /// flow: laptop opens the user's browser, pod surfaces a clickable
    /// auth URL whose redirect lands on `/v1/oauth/callback`. See
    /// `api_v1::oauth_callback` for the pod-side flow.
    McpReauth {
        name: String,
    },
    Plugins,
    PluginInstall {
        url: String,
        user: bool,
        force: bool,
    },
    PluginRemove {
        name: String,
        user: bool,
    },
    PluginEnable {
        name: String,
        user: bool,
    },
    PluginDisable {
        name: String,
        user: bool,
    },
    PluginShow {
        name: String,
    },
    /// `/plugin gc` — remove registry entries whose plugin directory
    /// is missing or whose manifest fails to parse. M6.16.1 BUG L2.
    PluginGc,
    Tasks,
    /// `/todo` shows `.thclaws/state/todos.md`; `/todo clear` deletes it.
    Todo {
        clear: bool,
    },
    Context,
    /// M6.39.4: print the active system prompt as the LLM currently
    /// sees it. Output mode selectable for compactness:
    ///   /system          — full prompt verbatim
    ///   /system stats    — sections + byte counts (no contents)
    ///   /system grep <p> — only sections whose body matches `p`
    System {
        mode: SystemPromptViewMode,
    },
    Version,
    /// `/logs [<lines>] [panic]` — tail the engine's own log files.
    /// `panic` reads `panic.log` instead, and is never truncated.
    Logs {
        panic: bool,
        lines: usize,
    },
    Cwd,
    Thinking(String),
    Compact,
    /// Save the current session, then start a fresh session seeded with
    /// an LLM-summarized view of the prior history. Used when the
    /// session's on-disk JSONL has grown past the working threshold
    /// and continuing in-place would keep bloating the file.
    Fork,
    /// `/reload` — re-execute the current thclaws binary in place.
    /// Drops in-memory state (MCP handles, system prompt, skill
    /// caches, current chat) and starts fresh; on-disk sessions
    /// survive so the user can resume. Works the same on pod
    /// (--serve) and laptop (GUI/CLI). For a real container restart
    /// that picks up a new image, use `/deploy --restart` instead.
    Reload,
    /// Rebuild the agent's system prompt in-place from the current
    /// project state (skills, MCP instructions, KMS catalogue,
    /// memory, AGENTS.md, etc.) without re-execing. Use after
    /// editing AGENTS.md / memory files / KMS catalogue when you
    /// want the change to reach the model before the next /reload.
    /// Mid-session mutators that the REPL already knows about
    /// (`/mcp add`, `/skill install`, `/kms use`, …) rebuild
    /// automatically — this is the escape hatch for everything
    /// else.
    ReloadPrompt,
    /// Environment + agent-dependency preflight. `fix` (from `/doctor
    /// --fix`) additionally installs the missing agent dependencies
    /// declared in the workspace `manifest.json` `requires` block.
    Doctor {
        fix: bool,
    },
    Skills,
    /// Org-policy SSO subcommands (Phase 4).
    /// `/sso login`  — interactive OIDC login via browser + loopback callback
    /// `/sso logout` — clear cached tokens for the active issuer
    /// `/sso status` — show current session, expiry, and issuer
    Sso {
        sub: SsoSubcommand,
    },
    /// `/policy` / `/policy status` — active org policy + audit sinks
    PolicyStatus,
    SkillInstall {
        git_url: String,
        name: Option<String>,
        project: bool,
    },
    /// `/skill update [--user] <name>` — replace an installed skill with the
    /// marketplace's current copy.
    SkillUpdate {
        name: String,
        project: bool,
    },
    SkillShow(String),
    /// `/skill marketplace` — list all skills in the marketplace catalogue.
    /// `--refresh` forces a remote fetch before listing.
    SkillMarketplace {
        refresh: bool,
    },
    /// `/skill search <query>` — case-insensitive substring match across
    /// name / description / category in the marketplace catalogue.
    SkillSearch(String),
    /// `/skill info <name>` — detail view for one marketplace entry.
    SkillInfo(String),
    /// `/mcp marketplace [--refresh]` — list MCP servers in catalogue.
    McpMarketplace {
        refresh: bool,
    },
    /// `/mcp search <query>` — search MCP server catalogue.
    McpSearch(String),
    /// `/mcp info <name>` — detail for a marketplace MCP server entry.
    McpInfo(String),
    /// `/mcp install [--user] <name>` — install MCP server from catalogue.
    /// Looks up `install_url` / transport / command and writes the
    /// matching `mcp.json` entry; clones source if `install_url` is set.
    McpInstall {
        name: String,
        user: bool,
    },
    /// `/plugin marketplace [--refresh]` — list plugins in catalogue.
    PluginMarketplace {
        refresh: bool,
    },
    /// `/plugin search <query>` — search plugin catalogue.
    PluginSearch(String),
    /// `/plugin info <name>` — detail for a marketplace plugin entry.
    PluginInfo(String),
    /// `/subagent marketplace [--refresh]` — list subagents (agent defs)
    /// in the catalogue.
    SubagentMarketplace {
        refresh: bool,
    },
    /// `/subagent search <query>` — search subagent catalogue.
    SubagentSearch(String),
    /// `/subagent info <name>` — detail for a marketplace subagent entry.
    SubagentInfo(String),
    /// `/subagent install [--project] <url-or-name> [name]` — install a
    /// single agent def `.md` into `~/.config/thclaws/agents/` (user) or
    /// `.thclaws/agents/` (project).
    SubagentInstall {
        arg: String,
        name: Option<String>,
        project: bool,
    },
    /// `/marketplace [--refresh]` — open the unified GUI marketplace
    /// browser (all four types). CLI prints a combined summary.
    Marketplace {
        refresh: bool,
    },
    Permissions(String),
    /// `/plan` — toggle plan mode (M2). With no args, flips the
    /// session into plan mode (mutating tools blocked, sidebar opens
    /// when SubmitPlan fires). `/plan exit` / `/plan cancel` clears
    /// any active plan and restores the prior permission mode.
    Plan(String),
    Team,
    Usage,
    Kms,
    KmsNew {
        name: String,
        project: bool,
    },
    KmsUse(String),
    KmsOff(String),
    KmsShow(String),
    KmsIngest {
        name: String,
        file: String,
        alias: Option<String>,
        force: bool,
    },
    /// M6.25 BUG #8: ingest a remote URL (fetched via HTTP) into a KMS.
    KmsIngestUrl {
        name: String,
        url: String,
        alias: Option<String>,
        force: bool,
    },
    /// M6.25 BUG #8: ingest a PDF file (extracted via pdftotext) into a KMS.
    KmsIngestPdf {
        name: String,
        file: String,
        alias: Option<String>,
        force: bool,
        /// Force the vision-OCR path (render pages, model transcribes) instead
        /// of text extraction — for PDFs with a garbled text layer.
        vision: bool,
    },
    /// M6.28: ingest the current chat session as a KMS page. Triggers an
    /// agent turn that summarizes history and calls `KmsWrite`.
    /// Source target was `$`.
    KmsIngestSession {
        name: String,
        alias: Option<String>,
        force: bool,
    },
    /// Freeform dump — captures `<text>` and hands it to the main agent
    /// with routing instructions. The agent classifies into chunks,
    /// announces its plan in plain text, then executes via KmsWrite /
    /// KmsAppend / etc. Same agent-loop rewrite path as KmsIngestSession.
    KmsDump {
        name: String,
        text: String,
    },
    /// Pre-decision red-team — searches the KMS for past failures, reversed
    /// decisions, and contradictions on the topic of `<idea>`, produces a
    /// structured Red Team analysis with citations. Read-only; runs in main
    /// agent. Same agent-loop rewrite path as KmsDump.
    KmsChallenge {
        name: String,
        idea: String,
    },
    /// Merge `src` KMS into `dst` KMS. Pages and sources from `src` are
    /// copied into `dst`'s directories; on slug collision the incoming
    /// file is renamed to `<slug>-from-<src>.md`. Index and log get
    /// merged entries. `src` is left intact — the user can `/kms drop`
    /// it after verifying the result.
    KmsMerge {
        src: String,
        dst: String,
    },
    /// `/kms consolidate <dst> [--user|--project] [--drop]` — merge every
    /// writable KMS into `<dst>` (created if missing); Shared/read-only KMSes
    /// are skipped. With `--drop`, source KMSes are removed afterwards so only
    /// `<dst>` remains; otherwise sources are kept for you to verify + drop.
    KmsConsolidate {
        dst: String,
        scope: crate::kms::KmsScope,
        drop: bool,
    },
    /// Delete a KMS from disk. Dry-run by default — prints the
    /// pages/sources count that *would* be removed and stops.
    /// `--force` actually removes the directory tree.
    KmsDrop {
        name: String,
        force: bool,
    },
    /// `/kms rename OLD NEW` — rename the KMS directory; the attachment
    /// follows if it was attached.
    KmsRename {
        old: String,
        new: String,
    },
    /// Auto-link a KMS by inserting `[[<slug>]]` wikilinks at the first
    /// literal mention of every page's title / aliases / slug inside
    /// other pages' bodies. Dry-run by default; `--apply` writes the
    /// changes. `name == None` iterates over every KMS in the active
    /// set for this session.
    ///
    /// `llm == true` swaps the deterministic literal-match pass for a
    /// per-page LLM call that proposes semantic links the regex
    /// approach can't see (synonyms, related-concept links). Each
    /// LLM suggestion is still validated in Rust before writing.
    KmsLink {
        name: Option<String>,
        apply: bool,
        min_len: usize,
        llm: bool,
    },
    /// Auto-resolve contradictions across pages. Dispatches the built-in
    /// `kms-reconcile` subagent which rewrites outdated pages with History
    /// sections, flags ambiguous cases as Conflict pages. Dry-run by default;
    /// `--apply` executes writes. GUI-only.
    KmsReconcile {
        name: String,
        focus: Option<String>,
        apply: bool,
    },
    /// M6.25 BUG #3: lint a KMS for orphans / broken links / index drift /
    /// missing frontmatter. Pure-read; no mutation.
    KmsLint(String),
    /// `/kms entry [NAME] [--set SLUG | --clear]` — show or set the
    /// page the KMS browser opens on.
    KmsEntry {
        name: Option<String>,
        set: Option<String>,
        clear: bool,
    },
    /// `/kms verify [NAME] [--llm] [--stale-days N] [--page SLUG]` —
    /// evidence check: do citations resolve, do archived sources still
    /// carry the quotes their claims were built on, and (with `--llm`)
    /// does each sentence follow from the claims it cites.
    KmsVerify {
        name: Option<String>,
        llm: bool,
        stale_days: Option<i64>,
        page: Option<String>,
        /// Repair wikilinks a linker wrote inside a URL.
        fix: bool,
        /// `--ground`: look in the archived source for what supports each
        /// flagged sentence, and record it. Implies `--llm`.
        ground: bool,
    },
    /// dev-plan/36 Tier 3.B: drop `<kms_root>/.index/` and rebuild
    /// from `pages/` on disk. Used after a `merge_into` /
    /// `auto_link` (which mutate many pages without firing per-page
    /// index hooks) or after a manual `pages/` edit outside the
    /// thClaws tools. Operator-only; the model does NOT have a
    /// reindex tool — auto-build-on-stale-manifest handles the
    /// self-healing case. No-op when the `kms_search_index` Cargo
    /// feature is off (the slash command prints a clear message).
    KmsReindex(String),
    /// `/kms trash <name>` — what dev-plan/64 P3.1 has kept.
    KmsTrash(String),
    /// dev-plan/77 M2: `/kms retention <name> [<days>|off|default]`.
    KmsRetention {
        name: String,
        set: Option<String>,
    },
    /// dev-plan/77 M3: `/kms forget <term> [--yes] [--purge]`.
    KmsForget(String),
    /// `/kms restore <name> [page]` — a page's newest kept version, or,
    /// with no page, a dropped KMS.
    KmsRestore {
        name: String,
        page: Option<String>,
    },
    /// dev-plan/36 follow-up: operator-facing one-shot search
    /// without a model round-trip. `name` accepts `*` to fan out
    /// across every visible KMS (project + user scope per
    /// `kms::list_all`); results are grouped under a per-KMS
    /// `── KMS: <name> ──` header so attribution stays clear.
    /// `is_pattern: true` routes through the regex line-grep path
    /// (same surface as the model-callable tool's `pattern:`);
    /// false uses BM25 `query:`.
    KmsSearch {
        name: String,
        query: String,
        is_pattern: bool,
    },
    /// Session-end review: lint + stale-marker scan rolled into one
    /// summary so the user closes the loop before quitting. Pure-read
    /// by default; `--fix` dispatches the built-in `kms-linker`
    /// subagent to act on the issues (GUI-only).
    KmsWrapUp {
        name: String,
        fix: bool,
    },
    /// One-shot maintenance umbrella: structural fixes + source
    /// reconciliation against live sessions + stale refresh +
    /// contradiction reconciliation, in a single staged pass via the
    /// built-in `kms-maintain` subagent. Dry-run by default; `--apply`
    /// executes. GUI-only (dispatches a side channel).
    KmsMaintain {
        name: String,
        apply: bool,
    },
    /// Schema migration. Defaults to dry-run (prints the plan) so the
    /// user can review before any writes; `--apply` executes the chain.
    KmsMigrate {
        name: String,
        apply: bool,
    },
    /// M6.25 BUG #4: file the latest assistant message into a KMS as a
    /// new page. Compounds explorations into the wiki.
    KmsFileAnswer {
        name: String,
        title: String,
    },
    /// `/kms html <name> [<output-dir>]` — agent-loop workflow that
    /// reads the KMS via tools, designs a component vocabulary, and
    /// writes a single-file interactive HTML site to the workspace
    /// (defaults to `./<name>-site/index.html`). The result lives in
    /// the user's cwd because it's a derived artifact, not part of
    /// the KMS itself. Same dispatch shape as `/kms dump` /
    /// `/kms challenge` — the slash is rewritten into a long agent
    /// prompt via [`build_kms_html_prompt`].
    KmsHtml {
        name: String,
        output_dir: Option<String>,
    },
    /// `/kms export-okf <name> [<output-dir>]` — write the KMS as a
    /// conformant Open Knowledge Format (OKF v0.1) bundle to the cwd
    /// (defaults to `./<name>-okf/`). Pure file transform — frontmatter
    /// is normalised (`category`→`type`, `topic`→`description`, tags
    /// list-ified), wikilinks become markdown links, `sources/` becomes
    /// `references/`.
    KmsExportOkf {
        name: String,
        output_dir: Option<String>,
    },
    /// `/kms import-okf <bundle-dir> <name> [--project]` — create a new
    /// KMS from an OKF bundle on disk. Defaults to user scope; pass
    /// `--project` for `.thclaws/kms/`. Errors if `name` already exists
    /// at the target scope.
    KmsImportOkf {
        bundle: String,
        name: String,
        scope: crate::kms::KmsScope,
    },
    /// `/schedule` — list schedules (same as `/schedule list`).
    Schedule,
    /// `/schedule show <id>` — pretty-print one schedule's record.
    ScheduleShow(String),
    /// `/schedule run <id>` — fire one schedule synchronously.
    ScheduleRun(String),
    /// `/schedule status` — daemon health + recent fires summary.
    ScheduleStatus,
    /// `/schedule pause <id>` — flip `enabled` to false.
    SchedulePause(String),
    /// `/schedule resume <id>` — flip `enabled` to true.
    ScheduleResume(String),
    /// `/schedule rm <id>` — remove a schedule from the store.
    ScheduleRm(String),
    /// `/schedule add` — open the schedule-add modal in GUI surfaces;
    /// in the CLI REPL, print a help blurb pointing at the
    /// `thclaws schedule add` shell subcommand (multi-line prompt +
    /// many flags don't fit a REPL line cleanly, so we don't try
    /// to parse the form inline).
    ScheduleAdd,
    /// `/schedule install` — install the scheduler daemon (launchd
    /// plist on macOS, systemd-user unit on Linux). Same effect as
    /// `thclaws schedule install` from the shell.
    ScheduleInstall,
    /// `/schedule uninstall` — stop and remove the daemon's
    /// supervisor entry.
    ScheduleUninstall,
    /// `/schedule preset list` — list pre-packaged schedule templates.
    SchedulePresetList,
    /// `/schedule preset add <preset-id> --kms <name> [--cwd <path>]` —
    /// instantiate a preset for a specific KMS, persist to the store.
    SchedulePresetAdd {
        preset_id: String,
        kms: String,
        cwd: Option<std::path::PathBuf>,
    },
    /// `/agent <name> <prompt>` — spawn a user-driven side-channel
    /// agent that runs concurrently with main. Result lands as a
    /// chat-side bubble (GUI) or a one-line ANSI marker (CLI) when
    /// done; doesn't touch main agent's history. Independent cancel —
    /// main's Cmd-C does NOT kill it. See `crate::side_channel`.
    Agent {
        name: String,
        prompt: String,
    },
    /// `/agents` — list active side-channel agents with id, name,
    /// elapsed time. Both surfaces render the same compact table.
    AgentsList,
    /// `/agent cancel <id>` — fire the cancel token of the named
    /// side channel. The agent's `cancelled().await` wakes and the
    /// spawn task emits `SideChannelError { error: "cancelled" }`.
    AgentCancel(String),
    /// `/agent new <name>` — GUI-only. Open the agent-editor modal
    /// pre-filled with a starter template to author a new agent def
    /// at `.thclaws/agents/<name>.md`.
    AgentNew(String),
    /// `/agent edit <name>` — GUI-only. Open the agent-editor modal
    /// pre-filled with the named agent's current frontmatter + system
    /// prompt (from disk, or reconstructed from a built-in). Saves a
    /// project override at `.thclaws/agents/<name>.md`.
    AgentEdit(String),
    /// `/dream [focus]` — dispatch the built-in `dream` agent as a
    /// side channel to consolidate the project's KMS by mining recent
    /// sessions. `focus` is optional free-text passed as the user
    /// message (e.g. `/dream auth`); empty falls back to a default
    /// "consolidate everything" prompt. GUI-only — REPL prints a
    /// hint pointing at the desktop tab.
    Dream {
        focus: String,
        /// `--all` flag — process every `.jsonl` session file rather
        /// than the default last-10 cap. Heavier but catches insights
        /// from older sessions when the user hasn't `/dream`-ed in a
        /// while. Also widens the targeted-reconciliation scope (Pass
        /// 3b inside dream.md) to every page Pass 3 touched.
        all_sessions: bool,
    },
    /// `/deploy [--pod URL] [--token TOKEN] [--dry-run] [--full]
    /// [--include-memory] [--allow-stdio-mcp] [--no-restart]` — ship
    /// the current project's .thclaws/ to a thclaws --serve pod.
    /// URL + token default to the configured deploy target
    /// (remote_agent_url + remote-agent-token keychain entry). The
    /// pod is restarted by default after the swap so MCP servers,
    /// plugin runtimes, skill caches, and the system prompt
    /// re-initialise; pass --no-restart to keep the running process
    /// up. See dev-plan/28.
    Deploy {
        pod: Option<String>,
        token: Option<String>,
        dry_run: bool,
        full: bool,
        include_memory: bool,
        allow_stdio_mcp: bool,
        restart: bool,
    },
    /// dev-plan/32 Stage B: author + run a deterministic workflow
    /// script for the given goal. The model writes a JS file using the
    /// `thclaws.*` API; the REPL shows it for review; on approve, Boa
    /// executes it and prints the script's final value. The arg is the
    /// raw user goal — everything after `/workflow run`.
    WorkflowRun(String),
    /// dev-plan/32 Stage F: list every workflow under
    /// `.thclaws/workflows/`, newest first, with worker counts +
    /// terminal status.
    WorkflowList,
    /// dev-plan/32 Stage F: dump one workflow's state.jsonl event
    /// stream in human form. The arg is an id or a unique prefix.
    WorkflowInspect(String),
    /// dev-plan/32 Stage F: delete a workflow's directory after a
    /// y/N confirm. The arg is an id or a unique prefix.
    WorkflowRm(String),
    /// dev-plan/32 Stage K: re-run an interrupted workflow against
    /// its persisted script. Completed workers come from state.jsonl;
    /// only the calls past the resume point spawn fresh.
    WorkflowResume(String),
    /// Run a pre-authored workflow script straight from disk — same
    /// entry point as the headless `thclaws --workflow <path.js>` CLI
    /// flag, but available mid-session. Skips the author + review
    /// phase that `/workflow run` uses. Arg is the path to the .js
    /// script.
    WorkflowExec(String),
    /// dev-plan/34: thClaws.cloud catalog. URL + token live in
    /// Settings → thClaws.cloud (or `~/.config/thclaws/settings.json`).
    /// `/cloud list` → browse the catalog; `/cloud status` → show
    /// resolved URL + whether a token is stored.
    Cloud(CloudSlash),
    /// Publish a self-contained HTML file to `<id>.thclaws.app`.
    /// Works with or without a cloud token — the token only buys a
    /// longer life for the link.
    PublishApp {
        path: String,
    },
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudSlash {
    /// `/cloud list [--mine]` — list catalog agents.
    List { mine: bool },
    /// `/cloud status` — show resolved URL + whether a token is stored.
    Status,
    /// `/cloud doctor` — live check of sign-in: token storage, reach, account.
    Doctor,
    /// `/cloud get <slug>` — install/update the given agent into cwd.
    /// Empty cwd → fresh extract. Non-empty cwd + matching agent UUID
    /// → safe overwrite. Non-empty cwd + mismatching/missing UUID →
    /// abort. CLI `--force` bypass not exposed at the slash surface.
    Get { slug: String },
    /// `/cloud publish` — tar cwd, upload to the catalog as a new
    /// version. Inside-session-only path (the standalone CLI
    /// `thclaws cloud publish` subcommand exits with a pointer here);
    /// the token comes from the session's settings.json/keychain so
    /// it isn't required on the shell-command line.
    Publish,
    /// `/cloud unbind` — blank settings.json::agent.uuid in cwd. Detaches
    /// the folder: a DIFFERENT agent can then be `/cloud get`'d over it, and a
    /// `/cloud publish` registers a NEW catalog entry (backend mints a fresh
    /// uuid) instead of updating the original — i.e. forking. One detach op for
    /// both "switch the agent here" and "fork it".
    Unbind,
    /// `/cloud push [<slug>] [--delete] [--dry-run] [--force-rebind] [--force]` — mirror
    /// the working dir UP to a hosted cloud workspace (dev-plan/51). A bare
    /// `<slug>` (or `--workspace <slug>`) selects the target when you have more
    /// than one. Em/en dashes are normalized to `--` (smart-dash tolerance).
    Push {
        delete: bool,
        dry_run: bool,
        workspace: Option<String>,
        force_rebind: bool,
        force: bool,
    },
    /// `/cloud revision [<slug>]` — print the sync revision each end is on,
    /// without moving a byte. Read-only: it won't wake a paused workspace.
    Revision { workspace: Option<String> },
    /// `/cloud pull […]` — mirror a hosted cloud workspace DOWN to the cwd.
    Pull {
        delete: bool,
        dry_run: bool,
        workspace: Option<String>,
        force_rebind: bool,
        force: bool,
    },
}

/// Subcommands of `/sso`. `/sso` with no arg defaults to `Status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsoSubcommand {
    Login,
    Logout,
    Status,
}

/// Output mode for `/system`. Defaults to `Full` so a bare
/// `/system` dumps everything verbatim — the most useful default
/// for "what does the LLM see right now" debugging. `Stats` and
/// `Grep` exist for when the prompt is huge and the user only
/// wants a slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemPromptViewMode {
    Full,
    Stats,
    Grep(String),
}

/// Parse `/plugin [install|remove ...]` and the `/plugins` alias.
///
/// `/plugins` with no args lists; `/plugin` with no args also lists.
/// Subcommands: `install [--user] <url>` and `remove [--user] <name>`.
fn parse_plugin_subcommand(cmd: &str, args: &str) -> SlashCommand {
    let args = args.trim();
    if cmd == "plugins" || args.is_empty() {
        return SlashCommand::Plugins;
    }
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    match sub {
        "install" => {
            let mut parts: Vec<&str> = rest.split_whitespace().collect();
            let mut user = false;
            let mut force = false;
            loop {
                match parts.first().copied() {
                    Some("--user") => user = true,
                    Some("--project") => {}
                    Some("--force") | Some("-f") => force = true,
                    _ => break,
                }
                parts.remove(0);
            }
            match parts.as_slice() {
                [url] => SlashCommand::PluginInstall {
                    url: (*url).to_string(),
                    user,
                    force,
                },
                _ => SlashCommand::Unknown(
                    "usage: /plugin install [--user] [--force] <name-or-git-url-or-.zip>".into(),
                ),
            }
        }
        "remove" | "rm" | "uninstall" => {
            let mut parts: Vec<&str> = rest.split_whitespace().collect();
            let mut user = false;
            if parts.first().copied() == Some("--user") {
                user = true;
                parts.remove(0);
            } else if parts.first().copied() == Some("--project") {
                parts.remove(0);
            }
            match parts.as_slice() {
                [name] => SlashCommand::PluginRemove {
                    name: (*name).to_string(),
                    user,
                },
                _ => SlashCommand::Unknown(
                    "usage: /plugin remove [--user] <name>".into(),
                ),
            }
        }
        "list" | "ls" => SlashCommand::Plugins,
        "enable" | "disable" => {
            let mut parts: Vec<&str> = rest.split_whitespace().collect();
            let mut user = false;
            if parts.first().copied() == Some("--user") {
                user = true;
                parts.remove(0);
            } else if parts.first().copied() == Some("--project") {
                parts.remove(0);
            }
            match parts.as_slice() {
                [name] => {
                    let name = (*name).to_string();
                    if sub == "enable" {
                        SlashCommand::PluginEnable { name, user }
                    } else {
                        SlashCommand::PluginDisable { name, user }
                    }
                }
                _ => SlashCommand::Unknown(format!(
                    "usage: /plugin {sub} [--user] <name>"
                )),
            }
        }
        "show" => match rest.split_whitespace().next() {
            Some(name) => SlashCommand::PluginShow { name: name.to_string() },
            None => SlashCommand::Unknown("usage: /plugin show <name>".into()),
        },
        // `/plugin gc` removes registry entries whose plugin
        // directory is missing or whose manifest can't be parsed.
        // No args. M6.16.1 BUG L2.
        "gc" => SlashCommand::PluginGc,
        "marketplace" => {
            let refresh = rest.split_whitespace().any(|p| p == "--refresh");
            SlashCommand::PluginMarketplace { refresh }
        }
        "search" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /plugin search <query>".into())
            } else {
                SlashCommand::PluginSearch(rest.to_string())
            }
        }
        // `/plugin info <name>` mirrors `/skill info`/`/mcp info` —
        // marketplace detail. Use `/plugin show <name>` for an
        // installed-plugin detail (keeps the terminology consistent
        // with the other extension namespaces).
        "info" => match rest.split_whitespace().next() {
            Some(name) => SlashCommand::PluginInfo(name.to_string()),
            None => SlashCommand::Unknown("usage: /plugin info <name>".into()),
        },
        other => SlashCommand::Unknown(format!(
            "unknown plugin subcommand: '{other}' (try: /plugin, /plugin install, /plugin remove, /plugin enable, /plugin disable, /plugin show, /plugin gc, /plugin marketplace, /plugin search, /plugin info)"
        )),
    }
}

/// Parse `/schedule [list|show|run|status|pause|resume|rm ...]`.
///
/// Bare `/schedule` lists. `add` is intentionally not supported as a
/// slash command — multi-line prompt + cron + flags doesn't fit a
/// REPL line cleanly; users go to `thclaws schedule add` for that.
/// dev-plan/32 Stages B + F. `run` authors + executes; `list` /
/// `inspect <id>` / `rm <id>` read or remove on-disk state.
fn parse_workflow_subcommand(args: &str) -> SlashCommand {
    let args = args.trim();
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    match sub {
        "run" => {
            if rest.is_empty() {
                SlashCommand::Unknown(
                    "usage: /workflow run <goal> — describe what the workflow should accomplish"
                        .to_string(),
                )
            } else {
                SlashCommand::WorkflowRun(rest.to_string())
            }
        }
        "list" | "ls" => SlashCommand::WorkflowList,
        "inspect" | "show" | "cat" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /workflow inspect <id-or-prefix>".to_string())
            } else {
                SlashCommand::WorkflowInspect(rest.to_string())
            }
        }
        "rm" | "delete" | "del" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /workflow rm <id-or-prefix>".to_string())
            } else {
                SlashCommand::WorkflowRm(rest.to_string())
            }
        }
        "resume" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /workflow resume <id-or-prefix>".to_string())
            } else {
                SlashCommand::WorkflowResume(rest.to_string())
            }
        }
        "exec" | "file" | "script" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /workflow exec <path-to-script.js>".to_string())
            } else {
                SlashCommand::WorkflowExec(rest.to_string())
            }
        }
        "" => SlashCommand::Unknown(
            "usage: /workflow run <goal> · /workflow exec <path> · /workflow list · /workflow inspect <id> · /workflow resume <id> · /workflow rm <id>"
                .to_string(),
        ),
        _ => SlashCommand::Unknown(format!(
            "unknown workflow subcommand: '{sub}' (try: run | list | inspect | resume | rm)"
        )),
    }
}

fn parse_schedule_subcommand(args: &str) -> SlashCommand {
    let args = args.trim();
    if args.is_empty() || args == "list" || args == "ls" {
        return SlashCommand::Schedule;
    }
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    match sub {
        "show" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /schedule show <id>".into())
            } else {
                SlashCommand::ScheduleShow(rest.to_string())
            }
        }
        "run" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /schedule run <id>".into())
            } else {
                SlashCommand::ScheduleRun(rest.to_string())
            }
        }
        "status" => SlashCommand::ScheduleStatus,
        "pause" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /schedule pause <id>".into())
            } else {
                SlashCommand::SchedulePause(rest.to_string())
            }
        }
        "resume" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /schedule resume <id>".into())
            } else {
                SlashCommand::ScheduleResume(rest.to_string())
            }
        }
        "rm" | "remove" | "delete" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /schedule rm <id>".into())
            } else {
                SlashCommand::ScheduleRm(rest.to_string())
            }
        }
        "install" => SlashCommand::ScheduleInstall,
        "uninstall" => SlashCommand::ScheduleUninstall,
        "add" | "new" | "create" => SlashCommand::ScheduleAdd,
        "preset" | "presets" => parse_schedule_preset_subcommand(rest),
        other => SlashCommand::Unknown(format!(
            "unknown schedule subcommand: '{other}' (try: /schedule, /schedule add, /schedule show, /schedule run, /schedule status, /schedule pause, /schedule resume, /schedule rm, /schedule install, /schedule uninstall, /schedule preset list, /schedule preset add)"
        )),
    }
}

/// Parse `/schedule preset [list|add ...]` into the right SlashCommand.
/// - `/schedule preset` (or `list` / `ls`) → list all presets
/// - `/schedule preset add <preset-id> --kms <name> [--cwd <path>]`
fn parse_schedule_preset_subcommand(args: &str) -> SlashCommand {
    let args = args.trim();
    if args.is_empty() {
        return SlashCommand::SchedulePresetList;
    }
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    match sub {
        "list" | "ls" => SlashCommand::SchedulePresetList,
        "add" | "create" => {
            let mut preset_id: Option<String> = None;
            let mut kms: Option<String> = None;
            let mut cwd: Option<std::path::PathBuf> = None;
            let mut tokens = rest.split_whitespace();
            while let Some(tok) = tokens.next() {
                match tok {
                    "--kms" => kms = tokens.next().map(String::from),
                    "--cwd" => cwd = tokens.next().map(std::path::PathBuf::from),
                    other if !other.starts_with("--") && preset_id.is_none() => {
                        preset_id = Some(other.to_string());
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /schedule preset add <preset-id> --kms <name> [--cwd <path>]"
                        ));
                    }
                }
            }
            match (preset_id, kms) {
                (Some(p), Some(k)) => SlashCommand::SchedulePresetAdd {
                    preset_id: p,
                    kms: k,
                    cwd,
                },
                _ => SlashCommand::Unknown(
                    "usage: /schedule preset add <preset-id> --kms <name> [--cwd <path>]".into(),
                ),
            }
        }
        other => SlashCommand::Unknown(format!(
            "unknown preset subcommand: '{other}' (try: list, add)"
        )),
    }
}

/// Parse `/research [list|status|show|cancel|wait <id> | <query>]` into
/// the right SlashCommand. Bare `/research <query>` (or `/research` with
/// any args that don't match a subcommand keyword) starts a new job.
///
/// Flags accepted on the start path:
///   --kms <name>           — explicit KMS target (default: auto-derive)
///   --min-iter N           — hard floor (default 2)
///   --max-iter K           — hard ceiling (default 8)
///   --score-threshold 0.X  — early-stop threshold (default 0.80)
///   --budget-tokens N      — token budget (informational; deferred)
///   --budget-time SEC      — wall-clock budget seconds (default 900)
fn parse_research_subcommand(args: &str) -> SlashCommand {
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed == "list" {
        return SlashCommand::ResearchList;
    }
    let (sub, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    match sub {
        "status" => {
            if rest.trim().is_empty() {
                SlashCommand::Unknown("usage: /research status <id>".into())
            } else {
                SlashCommand::ResearchStatus {
                    id: rest.trim().to_string(),
                }
            }
        }
        "show" => {
            if rest.trim().is_empty() {
                SlashCommand::Unknown("usage: /research show <id>".into())
            } else {
                SlashCommand::ResearchShow {
                    id: rest.trim().to_string(),
                }
            }
        }
        "refresh" | "update" => parse_research_refresh(rest),
        "cancel" | "stop" | "kill" => {
            if rest.trim().is_empty() {
                SlashCommand::Unknown("usage: /research cancel <id>".into())
            } else {
                SlashCommand::ResearchCancel {
                    id: rest.trim().to_string(),
                }
            }
        }
        "wait" => {
            if rest.trim().is_empty() {
                SlashCommand::Unknown("usage: /research wait <id>".into())
            } else {
                SlashCommand::ResearchWait {
                    id: rest.trim().to_string(),
                }
            }
        }
        _ => parse_research_start(trimmed),
    }
}

/// `/research refresh [<kms>] <slug>… | --all [--older-than N] [--worker-model ID] [--lang X]`.
/// With one positional and no `--all` it is a slug in the attached KMS.
fn parse_research_refresh(args: &str) -> SlashCommand {
    let mut positional: Vec<String> = Vec::new();
    let mut all = false;
    let mut older_than_days: Option<u32> = None;
    let mut digest_model: Option<String> = None;
    let mut language: Option<String> = None;
    let owned = kms_tokens(args);
    let mut it = owned.iter().map(String::as_str).peekable();
    while let Some(t) = it.next() {
        match t {
            "--all" => all = true,
            "--older-than" => {
                let v = it.next().unwrap_or("");
                match v.trim_end_matches('d').parse::<u32>() {
                    Ok(n) => older_than_days = Some(n),
                    Err(_) => {
                        return SlashCommand::Unknown(
                            "usage: /research refresh --all [--older-than <days>]".into(),
                        )
                    }
                }
            }
            "--digest-model" | "--worker-model" => digest_model = it.next().map(str::to_string),
            "--lang" | "--language" => language = it.next().map(str::to_string),
            other if other.starts_with("--") => {
                return SlashCommand::Unknown(format!("unknown /research refresh flag: {other}"))
            }
            other => positional.push(other.to_string()),
        }
    }
    let (kms, slugs) = if all {
        (positional.first().cloned(), Vec::new())
    } else {
        match positional.len() {
            0 => {
                return SlashCommand::Unknown(
                    "usage: /research refresh [<kms>] <slug>… | /research refresh [<kms>] --all [--older-than 30]"
                        .into(),
                )
            }
            1 => (None, positional),
            _ => (Some(positional[0].clone()), positional[1..].to_vec()),
        }
    };
    SlashCommand::ResearchRefresh {
        kms,
        slugs,
        all,
        older_than_days,
        digest_model,
        language,
    }
}

/// Parse `/research [flags...] <query>` into a ResearchStart command.
/// Flags eaten greedily from the head of the arg list; the remainder is
/// the query. Unknown `--flag` tokens fall through into the query (so
/// `/research --opinion of the user` still researches that string) —
/// but a KNOWN flag carrying a bad value is an error, not more query
/// text. Pre-fix both took the fall-through path, so
/// `/research --max-notes 30 <q>` silently researched the literal
/// string "--max-notes 30 <q>" instead of erroring.
/// A known flag whose value didn't parse or was out of range. Distinct
/// from an *unknown* flag, which deliberately falls through into the
/// query text — see `parse_research_start`.
fn bad_flag_value(flag: &str, got: &str) -> SlashCommand {
    SlashCommand::Unknown(format!(
        "/research {flag}: invalid value '{got}'. \
         Ranges: --max-notes / --max-pages 1-{max}, --novelty 0.0-1.0 \
         (or 0-100), --min-iter / --max-iter a whole number, \
         --budget-time a duration like 20m.",
        max = crate::research::plan::HARD_MAX_NOTES,
    ))
}

fn parse_research_start(args: &str) -> SlashCommand {
    // `--kms "Age of Abundance"` and `--kms Age of Abundance` both name the
    // KMS; splitting on whitespace researched into one called `Age`.
    let owned = kms_tokens(args);
    let mut tokens = owned.iter().map(String::as_str).collect::<Vec<&str>>();
    let mut kms_target: Option<String> = None;
    let mut min_iter: Option<u32> = None;
    let mut max_iter: Option<u32> = None;
    let mut score_threshold_pct: Option<u32> = None;
    let mut max_pages: Option<u32> = None;
    let mut budget_time_secs: Option<u64> = None;
    let mut max_notes: Option<u32> = None;
    let mut novelty_pct: Option<u32> = None;
    let mut append = false;
    let mut dry_run = false;
    let mut legacy = false;
    let mut digest_model: Option<String> = None;
    let mut language: Option<String> = None;

    while let Some(t) = tokens.first().copied() {
        if (t == "--lang" || t == "--language") && tokens.len() >= 2 {
            language = Some(tokens[1].to_string());
            tokens.drain(0..2);
            continue;
        }
        if (t == "--digest-model" || t == "--worker-model") && tokens.len() >= 2 {
            digest_model = Some(tokens[1].to_string());
            tokens.drain(0..2);
            continue;
        }
        match t {
            "--append" => {
                append = true;
                tokens.remove(0);
            }
            "--dry-run" => {
                dry_run = true;
                tokens.remove(0);
            }
            "--legacy" => {
                legacy = true;
                tokens.remove(0);
            }
            "--max-notes" if tokens.len() >= 2 => {
                // Range is the pipeline's own ceiling, not a smaller
                // number: `ResearchConfig` already clamps to
                // HARD_MAX_NOTES, and a stricter gate here made the
                // documented default (30) unreachable from the slash.
                match tokens[1].parse::<u32>() {
                    Ok(v) if (1..=crate::research::plan::HARD_MAX_NOTES).contains(&v) => {
                        max_notes = Some(v);
                        tokens.drain(0..2);
                    }
                    _ => return bad_flag_value("--max-notes", tokens[1]),
                }
            }
            "--novelty" if tokens.len() >= 2 => {
                let raw = tokens[1];
                let pct = raw.parse::<f32>().ok().and_then(|f| {
                    if (0.0..=1.0).contains(&f) {
                        Some((f * 100.0).round() as u32)
                    } else if (0.0..=100.0).contains(&f) {
                        Some(f.round() as u32)
                    } else {
                        None
                    }
                });
                match pct {
                    Some(p) => {
                        novelty_pct = Some(p);
                        tokens.drain(0..2);
                    }
                    None => return bad_flag_value("--novelty", raw),
                }
            }
            "--kms" if tokens.len() >= 2 => {
                kms_target = Some(tokens[1].to_string());
                tokens.drain(0..2);
            }
            "--min-iter" if tokens.len() >= 2 => match tokens[1].parse::<u32>() {
                Ok(v) => {
                    min_iter = Some(v);
                    tokens.drain(0..2);
                }
                Err(_) => return bad_flag_value("--min-iter", tokens[1]),
            },
            "--max-iter" if tokens.len() >= 2 => match tokens[1].parse::<u32>() {
                Ok(v) => {
                    max_iter = Some(v);
                    tokens.drain(0..2);
                }
                Err(_) => return bad_flag_value("--max-iter", tokens[1]),
            },
            "--score-threshold" if tokens.len() >= 2 => {
                // Accept `0.75` (decimal) or `75` (percent integer).
                // Stored as Option<u32> percent because the variant
                // derives Eq.
                let raw = tokens[1];
                let pct = if let Ok(f) = raw.parse::<f32>() {
                    if (0.0..=1.0).contains(&f) {
                        Some((f * 100.0).round() as u32)
                    } else if (0.0..=100.0).contains(&f) {
                        Some(f.round() as u32)
                    } else {
                        None
                    }
                } else {
                    None
                };
                match pct {
                    Some(p) => {
                        score_threshold_pct = Some(p);
                        tokens.drain(0..2);
                    }
                    None => return bad_flag_value("--score-threshold", raw),
                }
            }
            "--max-pages" if tokens.len() >= 2 => {
                match tokens[1].parse::<u32>() {
                    Ok(v) if (1..=crate::research::plan::HARD_MAX_NOTES).contains(&v) => {
                        max_pages = Some(v);
                        // v2 alias: pages → notes
                        max_notes.get_or_insert(v);
                        tokens.drain(0..2);
                    }
                    _ => return bad_flag_value("--max-pages", tokens[1]),
                }
            }
            "--budget-time" if tokens.len() >= 2 => match parse_duration_secs(tokens[1]) {
                Some(secs) => {
                    budget_time_secs = Some(secs);
                    tokens.drain(0..2);
                }
                None => return bad_flag_value("--budget-time", tokens[1]),
            },
            _ => break,
        }
    }
    let query = tokens.join(" ").trim().to_string();
    if query.is_empty() {
        return SlashCommand::Unknown(
            "usage: /research [--kms <name>] [--lang th|en] [--min-iter N] [--max-iter K] [--max-notes N] [--novelty 0.X] [--append] [--dry-run] [--budget-time SEC] [--legacy] <query>"
                .into(),
        );
    }
    SlashCommand::ResearchStart {
        query,
        kms_target,
        min_iter,
        max_iter,
        max_pages,
        score_threshold_pct,
        budget_time_secs,
        max_notes,
        novelty_pct,
        append,
        dry_run,
        legacy,
        digest_model,
        language,
    }
}

/// Parse `/mcp [add|remove ...]` into the right SlashCommand.
/// - `/mcp` → list
/// - `/mcp add [--user] <name> <url>` → register an HTTP MCP server
/// - `/mcp add [--user] <name> <command> [args...]` → register a stdio MCP server
/// - `/mcp remove [--user] <name>` → delete a server from mcp.json
fn parse_mcp_subcommand(args: &str) -> SlashCommand {
    let args = args.trim();
    if args.is_empty() {
        return SlashCommand::Mcp;
    }
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    match sub {
        "add" => {
            // Quote-aware tokenize so `--header "X-API-KEY: abc"` keeps
            // its value (which contains a space after the colon) intact.
            let tokens = tokenize_quoted(rest);
            let mut user = false;
            let mut idx = 0;
            // Leading scope flags. (`--header` is parsed *after* the URL,
            // curl-style, so a stdio command's own flags pass through.)
            while idx < tokens.len() {
                match tokens[idx].as_str() {
                    "--user" => {
                        user = true;
                        idx += 1;
                    }
                    "--project" => {
                        idx += 1;
                    }
                    _ => break,
                }
            }
            let positionals = &tokens[idx..];
            // Need at least <name> <url-or-command>.
            if positionals.len() < 2 {
                return SlashCommand::Unknown(
                    "usage: /mcp add [--user] <name> <url> [--header \"Key: Value\"]\n   or: /mcp add [--user] <name> <command> [args...]"
                        .into(),
                );
            }
            let name = positionals[0].clone();
            let target = positionals[1].clone();
            let trailing = &positionals[2..];
            // Route by shape: a URL means HTTP transport; anything
            // else is treated as a stdio command. We don't probe the
            // command — first spawn happens in the dispatch arm and
            // surfaces any failure (missing binary, missing env, etc.)
            // via the existing error path.
            if target.starts_with("http://") || target.starts_with("https://") {
                // Trailing tokens for HTTP are `--header`/`-H "Key: Value"`
                // pairs (repeatable). Values may contain `${VAR}`, resolved
                // from the environment at connect time.
                let mut headers: Vec<(String, String)> = Vec::new();
                let mut j = 0;
                while j < trailing.len() {
                    match trailing[j].as_str() {
                        "--header" | "-H" => {
                            let Some(spec) = trailing.get(j + 1) else {
                                return SlashCommand::Unknown(
                                    "--header expects a following \"Key: Value\"".into(),
                                );
                            };
                            let Some((k, v)) = spec.split_once(':') else {
                                return SlashCommand::Unknown(format!(
                                    "--header expects \"Key: Value\" (got '{spec}')"
                                ));
                            };
                            let key = k.trim();
                            if key.is_empty() {
                                return SlashCommand::Unknown(format!(
                                    "--header has an empty key (got '{spec}')"
                                ));
                            }
                            headers.push((key.to_string(), v.trim().to_string()));
                            j += 2;
                        }
                        other => {
                            return SlashCommand::Unknown(format!(
                                "unexpected arg '{other}' after <url> — HTTP transport accepts only --header \"Key: Value\""
                            ));
                        }
                    }
                }
                SlashCommand::McpAdd {
                    name,
                    url: target,
                    user,
                    headers,
                }
            } else {
                SlashCommand::McpAddStdio {
                    name,
                    command: target,
                    args: trailing.iter().map(|s| s.to_string()).collect(),
                    user,
                }
            }
        }
        "remove" | "rm" => {
            let mut parts: Vec<&str> = rest.split_whitespace().collect();
            let mut user = false;
            if parts.first().copied() == Some("--user") {
                user = true;
                parts.remove(0);
            } else if parts.first().copied() == Some("--project") {
                parts.remove(0);
            }
            match parts.as_slice() {
                [name] => SlashCommand::McpRemove {
                    name: (*name).to_string(),
                    user,
                },
                _ => SlashCommand::Unknown("usage: /mcp remove [--user] <name>".into()),
            }
        }
        "marketplace" => {
            let refresh = rest.split_whitespace().any(|p| p == "--refresh");
            SlashCommand::McpMarketplace { refresh }
        }
        "search" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /mcp search <query>".into())
            } else {
                SlashCommand::McpSearch(rest.to_string())
            }
        }
        "info" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /mcp info <name>".into())
            } else {
                SlashCommand::McpInfo(rest.to_string())
            }
        }
        "install" => {
            let mut parts: Vec<&str> = rest.split_whitespace().collect();
            let mut user = false;
            if parts.first().copied() == Some("--user") {
                user = true;
                parts.remove(0);
            } else if parts.first().copied() == Some("--project") {
                parts.remove(0);
            }
            match parts.as_slice() {
                [name] => SlashCommand::McpInstall {
                    name: (*name).to_string(),
                    user,
                },
                _ => SlashCommand::Unknown("usage: /mcp install [--user] <name>".into()),
            }
        }
        "reauth" | "login" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            match parts.as_slice() {
                [name] => SlashCommand::McpReauth {
                    name: (*name).to_string(),
                },
                _ => SlashCommand::Unknown(
                    "usage: /mcp reauth <name>  (re-authorize a remote MCP server)".into(),
                ),
            }
        }
        other => SlashCommand::Unknown(format!(
            "unknown mcp subcommand: '{other}' (try: /mcp, /mcp add, /mcp remove, /mcp reauth, /mcp marketplace, /mcp search, /mcp info, /mcp install)"
        )),
    }
}

/// Parse `/models [refresh|set-context|unset-context ...]`.
/// - `/models` → list (current behaviour)
/// - `/models refresh` → refetch catalogue
/// - `/models set-context [--project] <provider/model> <size>`
/// - `/models unset-context [--project] <provider/model>`
fn parse_models_subcommand(args: &str) -> SlashCommand {
    let args = args.trim();
    if args.is_empty() {
        return SlashCommand::Models;
    }
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    match sub {
        "refresh" => SlashCommand::ModelsRefresh,
        "set-context" => {
            let mut parts: Vec<&str> = rest.split_whitespace().collect();
            let mut project = false;
            if parts.first().copied() == Some("--project") {
                project = true;
                parts.remove(0);
            } else if parts.first().copied() == Some("--user") {
                parts.remove(0);
            }
            match parts.as_slice() {
                [key, size] => match parse_size(size) {
                    Some(n) => SlashCommand::ModelsSetContext {
                        key: (*key).to_string(),
                        size: n,
                        project,
                    },
                    None => SlashCommand::Unknown(format!(
                        "/models set-context: invalid size '{size}' (try 128000 or 128k)"
                    )),
                },
                _ => SlashCommand::Unknown(
                    "usage: /models set-context [--project] <provider/model> <size>".into(),
                ),
            }
        }
        "unset-context" => {
            let mut parts: Vec<&str> = rest.split_whitespace().collect();
            let mut project = false;
            if parts.first().copied() == Some("--project") {
                project = true;
                parts.remove(0);
            } else if parts.first().copied() == Some("--user") {
                parts.remove(0);
            }
            match parts.as_slice() {
                [key] => SlashCommand::ModelsUnsetContext {
                    key: (*key).to_string(),
                    project,
                },
                _ => SlashCommand::Unknown(
                    "usage: /models unset-context [--project] <provider/model>".into(),
                ),
            }
        }
        other => SlashCommand::Unknown(format!(
            "unknown /models subcommand: '{other}' (try /models, /models refresh, /models set-context, /models unset-context)"
        )),
    }
}

/// Parse a token-count argument that accepts plain digits ("128000") or
/// a `k`/`m` suffix ("128k", "1m"). Case-insensitive on the suffix.
fn parse_size(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = if let Some(rest) = s.strip_suffix(['k', 'K']) {
        (rest, 1_000u64)
    } else if let Some(rest) = s.strip_suffix(['m', 'M']) {
        (rest, 1_000_000u64)
    } else {
        (s, 1u64)
    };
    let n: u64 = num.parse().ok()?;
    let total = n.checked_mul(mult)?;
    if total == 0 || total > u32::MAX as u64 {
        return None;
    }
    Some(total as u32)
}

/// Default model to select when switching provider by name only.
/// Thin wrapper around `ProviderKind::from_name` + `default_model` for
/// backward-compat tests and REPL call sites that already use `&str`.
pub fn default_model_for_provider(provider: &str) -> Option<&'static str> {
    ProviderKind::from_name(provider).map(|k| k.default_model())
}

/// Shared `/<skill-name>` → model-prompt rewrite text. CLI (`run_repl`)
/// and GUI / --serve (`shared_session::handle_line`) call this so the
/// instruction that lands in the next agent turn is byte-identical
/// across surfaces — pre-extract, the two had parallel implementations
/// that could drift. The caller decides whether `word` actually
/// matches a discovered skill (CLI uses a `skill_names` snapshot;
/// GUI queries the live `state.skill_store` Mutex); this helper just
/// builds the canonical rewrite once `word` is known to match.
pub fn make_skill_rewrite_prompt(word: &str, args: &str) -> String {
    let args_note = if args.is_empty() {
        String::new()
    } else {
        format!(" The user's task for this skill: {args}")
    };
    format!(
        "The user ran the `/{word}` slash command. Call `Skill(name: \"{word}\")` right away and follow the instructions it returns.{args_note}"
    )
}

/// Parse a line as a slash command. Returns `None` when the line isn't a
/// slash command (so the caller can treat it as a user prompt).
///
/// M6.27: also recognizes the `# <name>:<body>` memory shortcut (Claude
/// Code parity) — translates to `SlashCommand::MemoryWrite` so the
/// dispatch goes through the same write path as `/memory write`. The
/// shortcut requires `<name>` to match `[A-Za-z0-9_-]+` and a colon
/// separator, so accidental markdown headers like `# Architecture: foo`
/// don't get intercepted.
pub fn parse_slash(input: &str) -> Option<SlashCommand> {
    let input = input.trim();
    if let Some(cmd) = parse_memory_shortcut(input) {
        return Some(cmd);
    }
    if !input.starts_with('/') {
        return None;
    }
    let rest = &input[1..];
    let (cmd, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let args = args.trim();

    Some(match cmd {
        "help" | "h" | "?" => SlashCommand::Help,
        "quit" | "q" | "exit" => SlashCommand::Quit,
        "clear" => SlashCommand::Clear,
        "history" => SlashCommand::History,
        "model" => SlashCommand::Model(args.to_string()),
        "models" => parse_models_subcommand(args),
        "provider" => SlashCommand::Provider(args.to_string()),
        "providers" => SlashCommand::Providers,
        "config" => match args.split_once('=') {
            Some((k, v)) => SlashCommand::Config {
                key: k.trim().to_string(),
                value: v.trim().to_string(),
            },
            None => SlashCommand::Unknown(format!("config expects key=value, got: '{args}'")),
        },
        "save" => SlashCommand::Save,
        "load" => SlashCommand::Load(args.to_string()),
        // `/resume` is a load-latest alias so the user-facing behaviour
        // mirrors the `--resume [ID|NAME]` CLI flag. Bare `/resume`
        // pulls the newest session; `/resume NAME` is the same as
        // `/load NAME`.
        "resume" => {
            let trimmed = args.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("last") {
                SlashCommand::Load("last".into())
            } else {
                SlashCommand::Load(trimmed.to_string())
            }
        }
        "sessions" => SlashCommand::Sessions,
        "rename" => SlashCommand::Rename(args.to_string()),
        "research" => parse_research_subcommand(args),
        "mcp" => parse_mcp_subcommand(args),
        "tools" | "tool" => SlashCommand::Tools,
        "plugin" | "plugins" => parse_plugin_subcommand(cmd, args),
        "tasks" => SlashCommand::Tasks,
        "todo" | "todos" => match args.trim() {
            "" | "list" => SlashCommand::Todo { clear: false },
            "clear" => SlashCommand::Todo { clear: true },
            other => SlashCommand::Unknown(format!(
                "unknown /todo subcommand '{other}' — use /todo or /todo clear"
            )),
        },
        "context" => SlashCommand::Context,
        "system" => {
            let trimmed = args.trim();
            let mode = if trimmed.is_empty() {
                SystemPromptViewMode::Full
            } else if trimmed == "stats" {
                SystemPromptViewMode::Stats
            } else if let Some(pat) = trimmed.strip_prefix("grep ").map(str::trim) {
                if pat.is_empty() {
                    return Some(SlashCommand::Unknown(
                        "usage: /system grep <pattern>".into(),
                    ));
                }
                SystemPromptViewMode::Grep(pat.to_string())
            } else {
                return Some(SlashCommand::Unknown(format!(
                    "unknown /system mode: '{trimmed}' (try /system, /system stats, /system grep <pattern>)"
                )));
            };
            SlashCommand::System { mode }
        }
        "version" | "v" => SlashCommand::Version,
        "logs" | "log" => {
            let mut panic = false;
            // Enough to cover a research round without burying the answer.
            let mut lines = 120usize;
            for tok in args.split_whitespace() {
                match tok {
                    "panic" | "panics" => panic = true,
                    n => match n.parse::<usize>() {
                        Ok(n) => lines = n.clamp(1, 2000),
                        Err(_) => {
                            return Some(SlashCommand::Unknown(format!(
                                "unknown argument '{n}' — usage: /logs [<lines>] [panic]"
                            )))
                        }
                    },
                }
            }
            SlashCommand::Logs { panic, lines }
        }
        "cwd" | "pwd" => SlashCommand::Cwd,
        "thinking" => SlashCommand::Thinking(args.to_string()),
        "compact" => SlashCommand::Compact,
        "cost" => match args {
            "" => SlashCommand::Cost { reset: false },
            "reset" | "clear" | "zero" => SlashCommand::Cost { reset: true },
            other => SlashCommand::Unknown(format!(
                "unknown /cost subcommand: '{other}' (try: /cost, /cost reset)"
            )),
        },
        "fork" => SlashCommand::Fork,
        "reload" | "restart" => SlashCommand::Reload,
        "reload-prompt" | "reload_prompt" | "refresh-prompt" => SlashCommand::ReloadPrompt,
        "doctor" | "diag" => SlashCommand::Doctor {
            fix: {
                let a = args.trim();
                a == "--fix" || a == "fix"
            },
        },
        "policy" => match args.trim() {
            "" | "status" => SlashCommand::PolicyStatus,
            other => SlashCommand::Unknown(format!(
                "unknown /policy subcommand: '{other}' (try /policy status)"
            )),
        },
        "sso" => match args.trim() {
            "" | "status" => SlashCommand::Sso {
                sub: SsoSubcommand::Status,
            },
            "login" => SlashCommand::Sso {
                sub: SsoSubcommand::Login,
            },
            "logout" => SlashCommand::Sso {
                sub: SsoSubcommand::Logout,
            },
            other => SlashCommand::Unknown(format!(
                "unknown /sso subcommand: '{other}' (try /sso, /sso login, /sso logout)"
            )),
        },
        "skills" => SlashCommand::Skills,
        "skill" => {
            // Supported subcommands:
            //   /skill show <name>                                  — installed-skill detail
            //   /skill install [--user] <url-or-zip-or-name> [name] — install (URL or marketplace name)
            //   /skill update [--user] <name>                       — replace with the marketplace's copy
            //   /skill marketplace [--refresh]                      — list marketplace
            //   /skill search <query>                               — search marketplace
            //   /skill info <name>                                  — marketplace detail
            //
            // For `/skill install <X>`, `<X>` may be a git URL, a `.zip`
            // URL (incl. our `<repo>#<branch>:<subpath>` extension),
            // or a marketplace name. The dispatcher in the executor
            // detects which form it is and routes accordingly.
            let rest = args.trim();
            if let Some(after_show) = rest.strip_prefix("show").map(str::trim_start) {
                if after_show.is_empty() {
                    SlashCommand::Unknown("usage: /skill show <name>".into())
                } else {
                    SlashCommand::SkillShow(after_show.to_string())
                }
            } else if let Some(after_mp) = rest.strip_prefix("marketplace").map(str::trim_start) {
                let parts: Vec<&str> = after_mp.split_whitespace().collect();
                let refresh = parts.iter().any(|p| *p == "--refresh");
                SlashCommand::SkillMarketplace { refresh }
            } else if let Some(after_search) = rest.strip_prefix("search").map(str::trim_start) {
                if after_search.is_empty() {
                    SlashCommand::Unknown("usage: /skill search <query>".into())
                } else {
                    SlashCommand::SkillSearch(after_search.to_string())
                }
            } else if let Some(after_info) = rest.strip_prefix("info").map(str::trim_start) {
                if after_info.is_empty() {
                    SlashCommand::Unknown("usage: /skill info <name>".into())
                } else {
                    SlashCommand::SkillInfo(after_info.to_string())
                }
            } else if let Some(after_update) = rest.strip_prefix("update").map(str::trim_start) {
                let mut parts: Vec<&str> = after_update.split_whitespace().collect();
                let project = parts.first().copied() != Some("--user");
                if matches!(parts.first().copied(), Some("--user" | "--project")) {
                    parts.remove(0);
                }
                match parts.as_slice() {
                    [name] => SlashCommand::SkillUpdate {
                        name: name.to_string(),
                        project,
                    },
                    _ => SlashCommand::Unknown("usage: /skill update [--user] <name>".into()),
                }
            } else if let Some(after_install) = rest.strip_prefix("install").map(str::trim_start) {
                let mut project = true;
                let mut parts: Vec<&str> = after_install.split_whitespace().collect();
                if parts.first().copied() == Some("--user") {
                    project = false;
                    parts.remove(0);
                } else if parts.first().copied() == Some("--project") {
                    // Accept --project as a no-op alias so old habits don't
                    // break.
                    parts.remove(0);
                }
                match parts.as_slice() {
                    [url_or_name] => SlashCommand::SkillInstall {
                        git_url: url_or_name.to_string(),
                        name: None,
                        project,
                    },
                    [url_or_name, name] => SlashCommand::SkillInstall {
                        git_url: url_or_name.to_string(),
                        name: Some(name.to_string()),
                        project,
                    },
                    _ => SlashCommand::Unknown(
                        "usage: /skill install [--user] <name-or-git-url-or-.zip> [name]".into(),
                    ),
                }
            } else {
                SlashCommand::Unknown(format!(
                    "unknown skill subcommand: '{rest}' (try: /skill install, /skill update, /skill marketplace, /skill search, /skill info)"
                ))
            }
        }
        "subagent" => parse_agentdef_subcommand(args, "subagent"),
        "marketplace" | "market" => {
            let refresh = args.split_whitespace().any(|p| p == "--refresh");
            SlashCommand::Marketplace { refresh }
        }
        "permissions" | "perms" => SlashCommand::Permissions(args.to_string()),
        "plan" => SlashCommand::Plan(args.trim().to_string()),
        "team" => SlashCommand::Team,
        "usage" => SlashCommand::Usage,
        "memory" => parse_memory_subcommand(args),
        "kms" => parse_kms_subcommand(args),
        "loop" => parse_loop_subcommand(args),
        "goal" => parse_goal_subcommand(args),
        "schedule" | "sched" => parse_schedule_subcommand(args),
        "workflow" | "wf" => parse_workflow_subcommand(args),
        // `/agent` + `/agents` are deprecated aliases of `/subagent` —
        // kept working (GUI buttons, muscle memory) but not advertised in
        // the menu, since "agent" collides with thClaws' folder-as-agent
        // product concept. `/subagent` is canonical.
        "agent" => parse_agentdef_subcommand(args, "agent"),
        "agents" => SlashCommand::AgentsList,
        "deploy" => parse_deploy_subcommand(args),
        "cloud" => parse_cloud_subcommand(args),
        "publish" => {
            let path = args.trim();
            if path.is_empty() {
                SlashCommand::Unknown(
                    "usage: /publish <file.html> — puts a self-contained page on \
                     the web at a private URL that expires in 3 days. Needs a \
                     thClaws.cloud token and a credit balance above zero."
                        .into(),
                )
            } else {
                SlashCommand::PublishApp {
                    path: path.to_string(),
                }
            }
        }
        "dream" => {
            // Parse `--all` flag (order-insensitive). Anything else is
            // the focus topic. `/dream auth --all` and `/dream --all
            // auth` both work.
            let mut focus_parts: Vec<&str> = Vec::new();
            let mut all_sessions = false;
            for tok in args.split_whitespace() {
                match tok {
                    "--all" => all_sessions = true,
                    other => focus_parts.push(other),
                }
            }
            SlashCommand::Dream {
                focus: focus_parts.join(" "),
                all_sessions,
            }
        }
        // Parse-time alias: `/translate xxx` → `/agent translator xxx`.
        // Same dispatch path as /agent, so behavior, permissions, and
        // settings.json model overrides (translator_subagent_model)
        // already apply.
        "translate" => {
            let prompt = args.trim();
            if prompt.is_empty() {
                SlashCommand::Unknown(
                    "usage: /translate [--language=<code>] <text or file path>   (alias for /agent translator …)"
                        .into(),
                )
            } else {
                SlashCommand::Agent {
                    name: "translator".into(),
                    prompt: prompt.to_string(),
                }
            }
        }
        // Parse-time alias: `/summarize xxx` → `/agent summarizer xxx`.
        // Same dispatch path as /agent, so behavior, permissions, and any
        // settings.json model override already apply.
        "summarize" | "summarise" => {
            let prompt = args.trim();
            if prompt.is_empty() {
                SlashCommand::Unknown(
                    "usage: /summarize [--language=<code>] <text or file path>   (alias for /agent summarizer …)"
                        .into(),
                )
            } else {
                SlashCommand::Agent {
                    name: "summarizer".into(),
                    prompt: prompt.to_string(),
                }
            }
        }
        // Parse-time alias: `/index <folder>` → `/agent folder-indexer …`.
        // The subagent drives the deterministic `FolderIndex` tool, so a
        // re-index of an unchanged folder costs one tool call and no reads.
        "index" => {
            let prompt = args.trim();
            if prompt.is_empty() {
                SlashCommand::Unknown(
                    "usage: /index [--language=<code>] <folder>   (alias for /agent folder-indexer …)"
                        .into(),
                )
            } else {
                SlashCommand::Agent {
                    name: "folder-indexer".into(),
                    prompt: prompt.to_string(),
                }
            }
        }
        // Parse-time alias: `/extract xxx` → `/agent content-extractor xxx`.
        // The subagent allow-lists FetchImages, which opens the gated
        // `content-extractor` tool group for its isolated run.
        "extract" | "clip" => {
            let prompt = args.trim();
            if prompt.is_empty() {
                SlashCommand::Unknown(
                    "usage: /extract <url | file path | pasted text>   (alias for /agent content-extractor …)"
                        .into(),
                )
            } else {
                SlashCommand::Agent {
                    name: "content-extractor".into(),
                    prompt: prompt.to_string(),
                }
            }
        }
        _ => SlashCommand::Unknown(cmd.to_string()),
    })
}

/// Smart-dash tolerance: terminals / IMEs can turn "--" into an em (—) or en
/// (–) dash. Normalize before flag parsing.
fn normalize_dashes(rest: &str) -> String {
    rest.replace(['—', '–'], "--")
}

/// Reject a dash-prefixed token we don't recognise, instead of treating it as
/// a workspace slug (or ignoring it outright). A silently-swallowed
/// `--dryrun` used to run a REAL push — the safety word not being spelled
/// exactly meant no safety at all, with no hint that anything was wrong.
///
/// `--workspace=<slug>` counts as known: it's the form users type, and
/// rejecting it while accepting `--workspace <slug>` would trade one silent
/// surprise for a confusing one.
fn reject_unknown_flags(toks: &[&str], allowed: &[&str]) -> Option<String> {
    let bad = toks.iter().find(|t| {
        let Some(name) = t.strip_prefix('-') else {
            return false;
        };
        // A bare "-" or a slug never starts with a dash; anything that does is
        // meant to be a flag.
        if name.is_empty() {
            return true;
        }
        let base = t.split_once('=').map(|(k, _)| k).unwrap_or(t);
        !allowed.contains(&base)
    })?;
    Some(format!(
        "unknown option '{bad}' — valid here: {}. Nothing was run; a mistyped flag is not treated as a workspace name.",
        allowed.join(", ")
    ))
}

/// Target workspace for the sync subcommands: `--workspace <slug>` or the
/// first positional (non-flag) token, so `/cloud push <slug>` works without
/// the flag. Shared by push/pull/revision so all three name a workspace the
/// same way.
fn parse_workspace_target(toks: &[&str]) -> Option<String> {
    toks.iter()
        .find_map(|t| t.strip_prefix("--workspace=").map(|v| v.to_string()))
        .or_else(|| {
            toks.iter()
                .position(|t| *t == "--workspace")
                .and_then(|i| toks.get(i + 1))
                .map(|s| s.to_string())
        })
        .or_else(|| {
            toks.iter()
                .find(|t| !t.starts_with('-'))
                .map(|s| s.to_string())
        })
}

/// Parse `/cloud <subcommand>` — `list [--mine]` / `status`. URL +
/// token come from settings.json::cloud.url + the secrets backend, both
/// editable via Settings → thClaws.cloud or the CLI's `cloud login`.
fn parse_cloud_subcommand(args: &str) -> SlashCommand {
    let trimmed = args.trim();
    let (sub, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    match sub {
        "" | "status" => SlashCommand::Cloud(CloudSlash::Status),
        "list" => {
            let mine = rest.split_whitespace().any(|t| t == "--mine");
            SlashCommand::Cloud(CloudSlash::List { mine })
        }
        "get" => {
            let slug = rest.split_whitespace().next().unwrap_or("").to_string();
            if slug.is_empty() {
                SlashCommand::Unknown(
                    "usage: /cloud get <slug>   (installs/updates the agent into cwd)".into(),
                )
            } else {
                SlashCommand::Cloud(CloudSlash::Get { slug })
            }
        }
        "publish" => SlashCommand::Cloud(CloudSlash::Publish),
        "unbind" => SlashCommand::Cloud(CloudSlash::Unbind),
        "doctor" | "diag" | "diagnose" => SlashCommand::Cloud(CloudSlash::Doctor),
        // `rev` because this is a thing you check often and mid-flow.
        "revision" | "rev" => {
            let norm = normalize_dashes(rest);
            let toks: Vec<&str> = norm.split_whitespace().collect();
            if let Some(err) = reject_unknown_flags(&toks, &["--workspace"]) {
                return SlashCommand::Unknown(err);
            }
            SlashCommand::Cloud(CloudSlash::Revision {
                workspace: parse_workspace_target(&toks),
            })
        }
        "push" | "pull" => {
            let norm = normalize_dashes(rest);
            let toks: Vec<&str> = norm.split_whitespace().collect();
            if let Some(err) = reject_unknown_flags(
                &toks,
                &[
                    "--delete",
                    "--dry-run",
                    "--force",
                    "--force-rebind",
                    "--workspace",
                ],
            ) {
                return SlashCommand::Unknown(err);
            }
            let has = |f: &str| toks.iter().any(|t| *t == f);
            let delete = has("--delete");
            let dry_run = has("--dry-run");
            let force_rebind = has("--force-rebind");
            // `--force` skips the divergence guard (overwrite the other end's
            // newer changes). `--force-rebind` bypasses the binding/identity
            // check — and since deliberately re-pointing a folder at a
            // workspace *is* an overwrite, it's a superset that implies
            // `--force` too. Users reasonably expect `--force-rebind` to push
            // (or pull) through in any case, including over divergence.
            let force = has("--force") || force_rebind;
            let workspace = parse_workspace_target(&toks);
            if sub == "push" {
                SlashCommand::Cloud(CloudSlash::Push {
                    delete,
                    dry_run,
                    workspace,
                    force_rebind,
                    force,
                })
            } else {
                SlashCommand::Cloud(CloudSlash::Pull {
                    delete,
                    dry_run,
                    workspace,
                    force_rebind,
                    force,
                })
            }
        }
        other => SlashCommand::Unknown(format!(
            "unknown cloud subcommand: '{other}' \
             (try: /cloud status, /cloud doctor, /cloud list [--mine], /cloud get <slug>, \
             /cloud publish, /cloud unbind, /cloud revision, \
             /cloud push|pull [<slug>] [--delete] [--dry-run] [--force-rebind] [--force])"
        )),
    }
}

/// Parse `/deploy [--pod URL] [--token TOKEN] [--dry-run] [--full]
/// [--include-memory] [--allow-stdio-mcp] [--no-restart]`. All flags
/// optional — missing URL/token fall back to the configured
/// remote-agent target (see dev-plan/28). The pod is restarted by
/// default; `--no-restart` opts out.
fn parse_deploy_subcommand(args: &str) -> SlashCommand {
    let mut pod: Option<String> = None;
    let mut token: Option<String> = None;
    let mut dry_run = false;
    let mut full = false;
    let mut include_memory = false;
    let mut allow_stdio_mcp = false;
    let mut restart = true;
    let mut tokens = args.split_whitespace().peekable();
    while let Some(tok) = tokens.next() {
        match tok {
            "--dry-run" | "--plan" => dry_run = true,
            "--full" | "--no-diff" => full = true,
            "--include-memory" => include_memory = true,
            "--allow-stdio-mcp" => allow_stdio_mcp = true,
            // Default-on — accepted as a no-op for muscle-memory
            // compatibility with v0.13.4's --restart opt-in flag.
            "--restart" => restart = true,
            "--no-restart" => restart = false,
            "--pod" => {
                pod = tokens.next().map(|s| s.to_string());
                if pod.as_deref().is_none() {
                    return SlashCommand::Unknown("--pod requires a URL".into());
                }
            }
            "--token" => {
                token = tokens.next().map(|s| s.to_string());
                if token.as_deref().is_none() {
                    return SlashCommand::Unknown("--token requires a value".into());
                }
            }
            other if other.starts_with("--pod=") => {
                pod = Some(other.trim_start_matches("--pod=").to_string());
            }
            other if other.starts_with("--token=") => {
                token = Some(other.trim_start_matches("--token=").to_string());
            }
            other => {
                return SlashCommand::Unknown(format!(
                    "unknown arg '{other}' — usage: /deploy [--pod URL] [--token T] [--dry-run] [--full] [--include-memory] [--allow-stdio-mcp] [--no-restart]"
                ));
            }
        }
    }
    SlashCommand::Deploy {
        pod,
        token,
        dry_run,
        full,
        include_memory,
        allow_stdio_mcp,
        restart,
    }
}

/// Strip a leading standalone `word` (followed by whitespace, or the
/// whole string) from `s`, returning the trimmed remainder. `None`
/// when `s` doesn't start with that exact word — so `new` matches but
/// `newsletter` doesn't.
fn strip_word_prefix<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(word)?;
    if rest.is_empty() {
        return Some("");
    }
    if rest.starts_with(char::is_whitespace) {
        return Some(rest.trim());
    }
    None
}

/// Parse the `/subagent` command family (and its deprecated `/agent`
/// alias). `label` is the command word used in usage hints
/// (`"subagent"` or `"agent"`) so each surface shows context-appropriate
/// messages. `/subagent` is the canonical name — `/agent` is kept as a
/// hidden alias to avoid clashing with thClaws' folder-as-agent product
/// concept while not breaking existing usage / GUI buttons.
///
/// Subcommands are matched as STANDALONE words (via `strip_word_prefix`)
/// so an agent named `infosec` or `newsbot` isn't shadowed by the
/// `info` / `new` keywords now that bare `<name>` falls through to a run:
///   marketplace [--refresh] · search <q> · info <name>   — marketplace browse
///   install [--user|--project] <name|url|.md> [name]     — install a def
///   new <name> · edit <name>                             — GUI editor
///   cancel <id> · list                                   — manage / list active
///   <name> <prompt>                                      — run a named agent
fn parse_agentdef_subcommand(args: &str, label: &str) -> SlashCommand {
    let rest = args.trim();
    if rest.is_empty() {
        return SlashCommand::Unknown(format!(
            "usage: /{label} <name> <prompt>   (subcommands: install · marketplace · search · info · new · edit · cancel · list)"
        ));
    }

    // ── marketplace lifecycle (acquire defs) ────────────────────────
    if let Some(after_mp) = strip_word_prefix(rest, "marketplace") {
        let refresh = after_mp.split_whitespace().any(|p| p == "--refresh");
        return SlashCommand::SubagentMarketplace { refresh };
    }
    if let Some(after_search) = strip_word_prefix(rest, "search") {
        return if after_search.is_empty() {
            SlashCommand::Unknown(format!("usage: /{label} search <query>"))
        } else {
            SlashCommand::SubagentSearch(after_search.to_string())
        };
    }
    if let Some(after_info) = strip_word_prefix(rest, "info") {
        return if after_info.is_empty() {
            SlashCommand::Unknown(format!("usage: /{label} info <name>"))
        } else {
            SlashCommand::SubagentInfo(after_info.to_string())
        };
    }
    if let Some(after_install) = strip_word_prefix(rest, "install") {
        let mut project = true;
        let mut parts: Vec<&str> = after_install.split_whitespace().collect();
        if parts.first().copied() == Some("--user") {
            project = false;
            parts.remove(0);
        } else if parts.first().copied() == Some("--project") {
            parts.remove(0);
        }
        return match parts.as_slice() {
            [arg] => SlashCommand::SubagentInstall {
                arg: arg.to_string(),
                name: None,
                project,
            },
            [arg, name] => SlashCommand::SubagentInstall {
                arg: arg.to_string(),
                name: Some(name.to_string()),
                project,
            },
            _ => SlashCommand::Unknown(format!(
                "usage: /{label} install [--user] <name-or-git-url-or-.md> [name]"
            )),
        };
    }

    // ── manage / list ───────────────────────────────────────────────
    if let Some(after_cancel) = strip_word_prefix(rest, "cancel") {
        return if after_cancel.is_empty() {
            SlashCommand::Unknown(format!(
                "usage: /{label} cancel <id>   (try /{label} list to see active ids)"
            ))
        } else {
            SlashCommand::AgentCancel(after_cancel.to_string())
        };
    }
    if let Some(after_new) = strip_word_prefix(rest, "new") {
        return if after_new.is_empty() {
            SlashCommand::Unknown(format!("usage: /{label} new <name>"))
        } else {
            SlashCommand::AgentNew(after_new.to_string())
        };
    }
    if let Some(after_edit) = strip_word_prefix(rest, "edit") {
        return if after_edit.is_empty() {
            SlashCommand::Unknown(format!("usage: /{label} edit <name>"))
        } else {
            SlashCommand::AgentEdit(after_edit.to_string())
        };
    }
    // Bare `list` → active-agent listing. `list <something>` is absurd
    // as a subcommand, so it falls through to the run path (name="list").
    if let Some(after_list) = strip_word_prefix(rest, "list") {
        if after_list.is_empty() {
            return SlashCommand::AgentsList;
        }
    }

    // ── run a named agent: <name> <prompt> ──────────────────────────
    let (name, prompt) = match rest.split_once(char::is_whitespace) {
        Some((n, p)) => (n.trim(), p.trim()),
        None => (rest, ""),
    };
    if prompt.is_empty() {
        return SlashCommand::Unknown(format!(
            "usage: /{label} {name} <prompt>   (prompt cannot be empty)"
        ));
    }
    SlashCommand::Agent {
        name: name.to_string(),
        prompt: prompt.to_string(),
    }
}

/// M6.27: detect the `# <name>:<body>` memory shortcut.
///
/// Matches when the input starts with `#` followed by a single space,
/// a slug-style name (`[A-Za-z0-9_-]+`), `:`, and non-empty body. The
/// strict pattern prevents intercepting markdown headers like
/// `# Architecture Plan: build a REST API` — `Architecture Plan` has a
/// space, so the name capture fails.
///
/// Returns `Some(MemoryWrite)` on match, `None` otherwise (including
/// for `#` prefixes that don't fit the pattern, like a bare comment).
fn parse_memory_shortcut(input: &str) -> Option<SlashCommand> {
    // Must start with `# ` (hash + exactly one space) or `#` followed
    // by the name directly (no space). Either form is fine; the colon
    // anchors the body separator.
    let after_hash = if let Some(rest) = input.strip_prefix("# ") {
        rest
    } else if let Some(rest) = input.strip_prefix('#') {
        rest
    } else {
        return None;
    };

    let (name_part, body_part) = after_hash.split_once(':')?;
    let name = name_part.trim();
    let body = body_part.trim();

    if name.is_empty() || body.is_empty() {
        return None;
    }
    // Validate name shape: slug chars only. Rejects `Architecture Plan`
    // (space) and any name with non-slug chars so markdown headers
    // pass through unchanged.
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }

    Some(SlashCommand::MemoryWrite {
        name: name.to_string(),
        body: Some(body.to_string()),
        type_: None,
        description: None,
    })
}

/// M6.26 BUG #2: parse `/memory [list|read|write|append|edit|delete ...]`.
///
/// Syntax:
/// - `/memory` (or `/memory list`) → list
/// - `/memory read <name>` (or `show` / `cat`) → read
/// - `/memory write <name>` → editor flow
/// - `/memory write <name> --body "..."` → one-shot inline write
/// - `/memory write <name> --type <user|feedback|project|reference> --description "..."`
///   → flag-pre-fill the frontmatter
/// - `/memory append <name> --body "..."` (or `add`)
/// - `/memory edit <name>` → editor pre-filled with existing content
/// - `/memory delete <name>` (or `rm`) [-y / --yes]
fn parse_memory_subcommand(args: &str) -> SlashCommand {
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    match sub {
        "" | "list" => SlashCommand::MemoryList,
        "read" | "show" | "cat" => SlashCommand::MemoryRead(rest.to_string()),
        "write" | "new" => parse_memory_write_args(rest),
        "append" | "add" => parse_memory_append_args(rest),
        "edit" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /memory edit <name>".into())
            } else {
                SlashCommand::MemoryEdit(rest.to_string())
            }
        }
        "delete" | "rm" | "remove" => parse_memory_delete_args(rest),
        other => SlashCommand::Unknown(format!("memory {other}")),
    }
}

/// Parse `<name> [--body "..."] [--type ...] [--description "..."]`.
/// Quotes around `--body` / `--description` values are honored to allow
/// embedded spaces. Unquoted values consume one whitespace-delimited token.
fn parse_memory_write_args(rest: &str) -> SlashCommand {
    let tokens = tokenize_quoted(rest);
    let mut name: Option<String> = None;
    let mut body: Option<String> = None;
    let mut type_: Option<String> = None;
    let mut description: Option<String> = None;
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        match tok {
            "--body" | "-b" => {
                i += 1;
                if i >= tokens.len() {
                    return SlashCommand::Unknown(
                        "usage: /memory write <name> --body \"...\"".into(),
                    );
                }
                body = Some(tokens[i].clone());
            }
            "--type" | "-t" => {
                i += 1;
                if i >= tokens.len() {
                    return SlashCommand::Unknown("--type requires a value".into());
                }
                type_ = Some(tokens[i].clone());
            }
            "--description" | "--desc" | "-d" => {
                i += 1;
                if i >= tokens.len() {
                    return SlashCommand::Unknown("--description requires a value".into());
                }
                description = Some(tokens[i].clone());
            }
            other if other.starts_with("--") => {
                return SlashCommand::Unknown(format!("unknown flag: {other}"));
            }
            other => {
                if name.is_some() {
                    return SlashCommand::Unknown(format!(
                        "unexpected positional: {other} (name already set)"
                    ));
                }
                name = Some(other.to_string());
            }
        }
        i += 1;
    }
    match name {
        Some(n) => SlashCommand::MemoryWrite {
            name: n,
            body,
            type_,
            description,
        },
        None => SlashCommand::Unknown(
            "usage: /memory write <name> [--body \"...\"] [--type ...] [--description \"...\"]"
                .into(),
        ),
    }
}

fn parse_memory_append_args(rest: &str) -> SlashCommand {
    let tokens = tokenize_quoted(rest);
    let mut name: Option<String> = None;
    let mut body: Option<String> = None;
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        match tok {
            "--body" | "-b" => {
                i += 1;
                if i >= tokens.len() {
                    return SlashCommand::Unknown(
                        "usage: /memory append <name> --body \"...\"".into(),
                    );
                }
                body = Some(tokens[i].clone());
            }
            other if other.starts_with("--") => {
                return SlashCommand::Unknown(format!("unknown flag: {other}"));
            }
            other => {
                if name.is_some() {
                    return SlashCommand::Unknown(format!("unexpected positional: {other}"));
                }
                name = Some(other.to_string());
            }
        }
        i += 1;
    }
    match (name, body) {
        (Some(n), Some(b)) => SlashCommand::MemoryAppend { name: n, body: b },
        _ => SlashCommand::Unknown("usage: /memory append <name> --body \"...\"".into()),
    }
}

fn parse_memory_delete_args(rest: &str) -> SlashCommand {
    let mut name: Option<String> = None;
    let mut yes = false;
    for tok in rest.split_whitespace() {
        match tok {
            "--yes" | "-y" => yes = true,
            other if other.starts_with("--") => {
                return SlashCommand::Unknown(format!("unknown flag: {other}"));
            }
            other => {
                if name.is_some() {
                    return SlashCommand::Unknown(format!("unexpected positional: {other}"));
                }
                name = Some(other.to_string());
            }
        }
    }
    match name {
        Some(n) => SlashCommand::MemoryDelete { name: n, yes },
        None => SlashCommand::Unknown("usage: /memory delete <name> [-y]".into()),
    }
}

/// Split `s` into whitespace-delimited tokens, honoring `"..."` and
/// `'...'` quoting (so `--body "long string with spaces"` becomes one
/// token). Backslash escapes inside quotes are NOT honored — keep it
/// simple; users who need literal quote chars can avoid them.
fn tokenize_quoted(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    for ch in s.chars() {
        match ch {
            '"' if !in_single => {
                in_double = !in_double;
            }
            '\'' if !in_double => {
                in_single = !in_single;
            }
            c if c.is_whitespace() && !in_double && !in_single => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Source of the auto-resolved page slug for `/kms ingest <name> $`.
/// Drives the wording of the prompt's "Page name:" hint so the model
/// sees provenance (and can decide whether the slug fits the topic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KmsIngestSessionAliasSource {
    /// User passed `as <alias>` on the command line.
    UserSupplied,
    /// Derived from the active session's title (`session.title`).
    SessionTitle,
    /// Derived from the session id (no title set).
    SessionId,
}

/// M6.28: resolve the page slug + its provenance for `/kms ingest
/// <name> $`. Precedence:
///   1. User-supplied `as <alias>` (sanitized)
///   2. `session.title` if set (sanitized)
///   3. `session.id` (already slug-safe — `sess-<hex>`)
/// The slug is guaranteed non-empty because session.id always starts
/// with `sess-` + hex chars.
pub fn resolve_session_alias(
    user_alias: Option<&str>,
    session_title: Option<&str>,
    session_id: &str,
) -> (String, KmsIngestSessionAliasSource) {
    if let Some(a) = user_alias {
        let sanitized = crate::kms::sanitize_alias(a);
        if !sanitized.is_empty() {
            return (sanitized, KmsIngestSessionAliasSource::UserSupplied);
        }
    }
    if let Some(t) = session_title {
        let sanitized = crate::kms::sanitize_alias(t);
        if !sanitized.is_empty() {
            return (sanitized, KmsIngestSessionAliasSource::SessionTitle);
        }
    }
    (
        session_id.to_string(),
        KmsIngestSessionAliasSource::SessionId,
    )
}

/// M6.28: build the prompt that gets fed to the agent for `/kms ingest
/// <name> $`. Tells the model to summarize the current session and call
/// `KmsWrite` to file it. The page slug is resolved at the call site
/// (CLI / GUI) before this is called — see `resolve_session_alias` —
/// so the model gets a concrete page name with provenance hint.
///
/// Used by both CLI and GUI handlers — both rewrite the slash command
/// into this prompt and feed it to `agent.run_turn`.
pub fn build_kms_ingest_session_prompt(
    kms_name: &str,
    page: &str,
    source: KmsIngestSessionAliasSource,
    force: bool,
) -> String {
    let provenance = match source {
        KmsIngestSessionAliasSource::UserSupplied => "user-supplied via `as <alias>`",
        KmsIngestSessionAliasSource::SessionTitle => "derived from the active session title",
        KmsIngestSessionAliasSource::SessionId => {
            "derived from the active session id (the session has no title — \
             refine if a meaningful theme is obvious)"
        }
    };
    let force_hint = if force {
        "The user passed `--force` — if the page already exists, replace it."
    } else {
        "If `KmsWrite` errors with `already exists`, suggest the user re-run with `--force` to \
         replace; do not silently skip."
    };
    format!(
        "The user ran `/kms ingest {kms_name} $` to file the current chat session as a \
         knowledge-base page in KMS '{kms_name}'.\n\
         \n\
         Steps:\n\
         1. Summarize this conversation as a self-contained wiki page suitable for future \
         reference. Include:\n   - An H1 title that captures the topic\n   - Key topics \
         discussed / decisions made / conclusions reached\n   - Any artifacts created (files, \
         commits, dev-logs, manuals, etc.) with paths or commit SHAs\n   - Open questions or \
         follow-ups\n   Keep it tight: synthesize, don't transcribe. Aim for 200-1500 words \
         depending on conversation depth.\n\
         \n\
         2. Call `KmsWrite(kms: \"{kms_name}\", page: \"{page}\", content: \"...\")` with \
         frontmatter:\n   ---\n   category: session\n   sources: chat\n   description: \
         <one-line hook>\n   ---\n   <your summary>\n\
         \n\
         Page name: `{page}` ({provenance}).\n\
         \n\
         3. {force_hint}\n\
         \n\
         4. After the write succeeds, confirm to the user with the resolved page path."
    )
}

/// Compose the agent-facing prompt for `/kms ingest <name> <file.pdf> --vision`.
/// The PDF's text layer is garbled (e.g. a broken Thai ToUnicode font), so the
/// agent must read the rendered glyphs via `PdfRead`'s vision path and store
/// the transcription with `KmsWrite`. Used by the GUI rewrite handler.
pub fn build_kms_ingest_pdf_vision_prompt(kms_name: &str, page: &str, file: &str) -> String {
    format!(
        "The user ran `/kms ingest {kms_name} --vision` to file a PDF whose text layer is \
         garbled (a broken font cmap text extraction can't fix), so use the VISION path.\n\
         \n\
         Steps:\n\
         1. Call `PdfRead(path: \"{file}\", vision: true)` to render the pages as images and \
         read the actual glyphs. The vision path renders at most 20 pages per call, so for a \
         longer PDF call it again with `pages: \"21-40\"`, `\"41-60\"`, … until you've covered \
         every page.\n\
         2. Transcribe ALL the text you see, verbatim and in reading order. Preserve Thai \
         exactly as rendered — do NOT 'fix' or paraphrase it.\n\
         3. Call `KmsWrite(kms: \"{kms_name}\", page: \"{page}\", content: \"...\")` with the \
         full transcription, frontmatter:\n   ---\n   category: pdf\n   sources: {file}\n   \
         description: <one-line hook>\n   ---\n   <transcription>\n   For a multi-call PDF, \
         write page 1's batch first, then `KmsAppend` the rest so nothing is dropped.\n\
         \n\
         Page name: `{page}`. After the write succeeds, confirm the resolved page path and how \
         many PDF pages you transcribed."
    )
}

/// Render the post-merge "next steps" workflow hint that both the
/// CLI REPL and the GUI shell-dispatch emit after a successful
/// `/kms merge`. Centralised here so both surfaces stay in sync.
pub fn post_merge_workflow_hint(src: &str, dst: &str) -> String {
    format!(
        "{COLOR_DIM}suggested workflow now:{COLOR_RESET}\n  \
         /kms wrap-up {dst} --fix       # fix broken links + STALE markers\n  \
         /kms link {dst}                # dry-run preview of auto-links\n  \
         /kms link {dst} --apply        # write the wikilinks\n  \
         /kms reconcile {dst} --apply   # resolve contradictions across pages\n  \
         /kms drop {src} --force        # remove the source KMS once happy"
    )
}

/// Compose the agent-facing prompt for `/kms dump <name> <text>`. The
/// agent receives the dump verbatim plus routing rules, announces its
/// plan in plain text first, then executes via the KMS tools. Inline-
/// composed (no template file) to match `build_kms_ingest_session_prompt`.
pub fn build_kms_dump_prompt(kms_name: &str, dump_text: &str) -> String {
    format!(
        "The user ran `/kms dump {kms_name} <text>` to capture unstructured content into KMS '{kms_name}'. \
         Your job is to route the dump into appropriate pages.\n\
         \n\
         === DUMP CONTENT ===\n\
         {dump_text}\n\
         === END DUMP ===\n\
         \n\
         ## Routing procedure\n\
         \n\
         1. **Scan the dump for distinct chunks.** A chunk is one coherent piece — one decision, \
         one observation, one meeting takeaway, one new source reference, one person update. \
         A single dump usually contains 1–6 chunks.\n\
         \n\
         2. **For each chunk, pick a destination:**\n\
         - `append-to-existing`: chunk extends an existing page. `KmsSearch` first to find the \
         right page, then `KmsAppend`.\n\
         - `create-new-page`: chunk is a new topic. Pick a descriptive page stem (kebab-case), \
         use `KmsWrite` with frontmatter (`category`, `created`, `updated`, optionally `tags` and \
         `sources`).\n\
         - `defer`: chunk is too ambiguous to route confidently, or would require inventing \
         sources. Skip and report.\n\
         \n\
         3. **Announce-then-execute.** BEFORE making any tool calls, print your routing plan in \
         plain text — one bullet per chunk:\n\
         - \"Append to `existing-page` — <one-line summary of what's being added>\"\n\
         - \"Create new page `new-page-stem` — <one-line summary>\"\n\
         - \"Skip <chunk topic> — <reason>\"\n\
         \n\
         The user reads this plan and can ⌃C to abort. Only after the plan, fire the tool calls.\n\
         \n\
         4. **Hard rules** (every chunk):\n\
         - Don't invent sources, URLs, file paths, or person names that aren't in the dump.\n\
         - Don't use `KmsDelete`.\n\
         - Preserve existing frontmatter on appends.\n\
         - Every new page must reference at least one existing page (markdown link \
         `[text](pages/other.md)`) — if you can't link it to anything, downgrade to `defer`.\n\
         - For `KmsWrite`, always pass `kms: \"{kms_name}\"`.\n\
         \n\
         5. **Final report.** End with a single message:\n\
         ```\n\
         **Created**: <list of new pages>\n\
         **Appended**: <list of (page, what was added)>\n\
         **Skipped**: <list of (chunk topic, reason)>\n\
         ```\n\
         \n\
         Stop after one pass. Do not loop or wait for further input."
    )
}

/// Compose the agent-facing prompt for `/kms html <name>`. The agent
/// runs an explore → design components → assemble workflow against
/// the KMS, using `KmsRead`/`KmsSearch` (and `Read` for sources) to
/// fetch content itself, then writes the resulting single-file SPA
/// to `<output_dir>/index.html` in the workspace. Loaded from
/// `default_prompts/kms_html.md` and post-processed for
/// `{kms_name}` / `{output_dir}` substitution.
pub fn build_kms_html_prompt(kms_name: &str, output_dir: &str) -> String {
    const TEMPLATE: &str = include_str!("default_prompts/kms_html.md");
    TEMPLATE
        .replace("{kms_name}", kms_name)
        .replace("{output_dir}", output_dir)
}

/// Compose the agent-facing prompt for `/kms challenge <name> <idea>`. The
/// agent searches the vault for counter-evidence to the user's position
/// and produces a structured Red Team analysis. Read-only — no writes.
pub fn build_kms_challenge_prompt(kms_name: &str, idea: &str) -> String {
    format!(
        "The user ran `/kms challenge {kms_name}` to red-team a current idea against \
         their own vault history. Search KMS '{kms_name}' for counter-evidence and \
         produce a structured Red Team analysis.\n\
         \n\
         === USER'S CURRENT POSITION ===\n\
         {idea}\n\
         === END POSITION ===\n\
         \n\
         ## Procedure\n\
         \n\
         1. Extract the key premises behind the position.\n\
         2. Search the vault — run `KmsSearch(kms: \"{kms_name}\", pattern: ...)` for each premise. \
         Try multiple patterns: synonyms, related concepts, names of stakeholders. Look for:\n\
         - Past failures or regrets on this topic\n\
         - Reversed decisions (where the user previously decided differently)\n\
         - Notes flagging risks about this exact approach\n\
         - Contradictions where the user held the opposite position\n\
         3. `KmsRead` every match that looks substantive — read the full page, not just the matched line.\n\
         4. Produce a structured analysis:\n\
         \n\
         **Your position:** <restate the user's claim clearly>\n\
         \n\
         **Counter-evidence from your vault:**\n\
         - <citation> (page: `<stem>`, date: <date>): <quote or paraphrase>\n\
         - ...\n\
         \n\
         **Blind spots:** what the user may be ignoring based on their own history\n\
         \n\
         **Verdict:** is this position consistent with past experience, or does the vault suggest caution?\n\
         \n\
         ## Hard rules\n\
         \n\
         - **Don't be agreeable.** The point is to pressure-test. Push back if the vault gives you ammunition.\n\
         - **Cite specific pages** with their stems so the user can re-read.\n\
         - **If you find no counter-evidence** after a thorough search, say so honestly — but search broadly first (try synonyms, alternative phrasings, related concept names).\n\
         - **Don't write to the vault.** This command is read-only. End with the analysis, no `KmsWrite` / `KmsAppend` calls.\n\
         \n\
         Stop after one pass. The analysis is your final message."
    )
}

/// Compose the agent-facing prompt fired after a file is ingested into a
/// KMS (Files-tab "Add to KMS" or `/kms ingest`). The deterministic
/// ingest only leaves a bare stub page; this turn upgrades it into a real
/// wiki page — summary + key takeaways + cross-links — using the raw
/// source the ingest archived. `source_path` is the on-disk source so the
/// agent can `Read` the full content (KmsRead only surfaces pages).
pub fn build_kms_summarize_prompt(kms_name: &str, alias: &str, source_path: &str) -> String {
    format!(
        "A file was just ingested into the '{kms_name}' knowledge base as the page \
         '{alias}', which is currently a bare stub. Turn it into a useful curated wiki \
         page.\n\
         \n\
         ## Procedure\n\
         \n\
         1. `Read` the raw source at `{source_path}` — that's the full ingested content.\n\
         2. `KmsSearch(kms: \"{kms_name}\", pattern: ...)` for a few of the source's key \
         topics to find related existing pages worth cross-linking.\n\
         3. `KmsWrite(kms: \"{kms_name}\", page: \"{alias}\", content: ...)` to replace the \
         stub. The content should be:\n\
         - YAML frontmatter keeping `sources: {alias}` and a `title:` drawn from the source.\n\
         - A 2–3 sentence **overview** of what the source covers.\n\
         - **Key takeaways** — a bullet list of the substantive points.\n\
         - **Related** — `[[wikilinks]]` to the pages you found via KmsSearch (omit if none).\n\
         \n\
         ## Hard rules\n\
         \n\
         - **Faithful, not a rewrite.** This is a curated index over the raw source — never \
         invent facts, headings, or takeaways that aren't in the source.\n\
         - **Summarise, don't dump.** Don't paste the whole article back into the page.\n\
         - If the source is thin or unreadable, write a short honest note rather than padding.\n\
         \n\
         End with one line confirming the page was written."
    )
}

/// M6.26 BUG #2: scaffold body for `/memory write` / `/memory edit`.
/// When `existing` is `Some`, pre-fills with that entry's frontmatter +
/// body for editing. When `None`, builds a fresh template.
fn build_memory_scaffold(
    name: &str,
    type_: Option<&str>,
    description: Option<&str>,
    existing: Option<&crate::memory::MemoryEntry>,
) -> String {
    if let Some(e) = existing {
        // Edit flow — re-emit frontmatter + body so the user sees what
        // they're about to change.
        let mut out = String::from("---\n");
        out.push_str(&format!("name: {}\n", e.name));
        if !e.description.is_empty() {
            out.push_str(&format!("description: {}\n", e.description));
        }
        if let Some(ty) = &e.memory_type {
            out.push_str(&format!("type: {ty}\n"));
        }
        out.push_str("---\n");
        out.push_str(&e.body);
        if !e.body.ends_with('\n') {
            out.push('\n');
        }
        out
    } else {
        // Fresh template — pre-fill anything the user gave on the
        // command line so the editor doesn't duplicate the work.
        let mut out = String::from("---\n");
        out.push_str(&format!("name: {name}\n"));
        out.push_str(&format!("description: {}\n", description.unwrap_or("")));
        out.push_str(&format!("type: {}\n", type_.unwrap_or("")));
        out.push_str("---\n\n");
        out
    }
}

/// M6.26 BUG #2: spawn `$EDITOR` (default `vi`) on a temp file
/// pre-filled with `scaffold`, return the post-edit content. Ignores
/// the post-edit content if the editor exits non-zero (treated as
/// cancellation — the caller surfaces "(empty content — write cancelled)").
fn spawn_editor_for_memory(
    name: &str,
    scaffold: &str,
) -> std::result::Result<String, std::io::Error> {
    use std::io::Write;
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
    let tmp = std::env::temp_dir().join(format!("thclaws-memory-{name}.md"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(scaffold.as_bytes())?;
    }
    let status = std::process::Command::new(&editor).arg(&tmp).status()?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::other(format!(
            "$EDITOR ({editor}) exited {}",
            status.code().unwrap_or(-1)
        )));
    }
    let contents = std::fs::read_to_string(&tmp)?;
    let _ = std::fs::remove_file(&tmp);
    Ok(contents)
}

/// Parse `/kms [list|new|use|off|show ...]`.
/// M6.29: parse `/loop [<interval>] <body>` / `/loop stop` / `/loop status`.
///
/// `<interval>` is a duration like `30s`, `5m`, `2h`. If the first
/// token doesn't parse as a duration, the whole `args` string is
/// treated as the body and the loop runs self-paced (default 5min).
///
/// Examples:
///   /loop                         → status
///   /loop status                  → status
///   /loop stop / cancel           → stop
///   /loop 30s /goal continue      → fixed-interval, 30s
///   /loop 5m continue working     → fixed-interval, 5min, plain prompt
///   /loop /goal continue          → self-paced (default 5min)
fn parse_loop_subcommand(args: &str) -> SlashCommand {
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed == "status" || trimmed == "list" {
        return SlashCommand::LoopStatus;
    }
    if matches!(trimmed, "stop" | "cancel" | "kill" | "off") {
        return SlashCommand::LoopStop;
    }
    let (first, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    if let Some(secs) = parse_duration_secs(first) {
        let body = rest.trim();
        if body.is_empty() {
            return SlashCommand::Unknown(
                "usage: /loop <interval> <body>; got interval but no body".into(),
            );
        }
        SlashCommand::Loop {
            interval_secs: Some(secs),
            body: body.to_string(),
        }
    } else {
        // First token isn't a duration — treat whole input as body,
        // self-paced.
        SlashCommand::Loop {
            interval_secs: None,
            body: trimmed.to_string(),
        }
    }
}

/// Parse a duration string like `30s` / `5m` / `2h` / `1d` to seconds.
/// Returns `None` if the string doesn't match the pattern.
fn parse_duration_secs(s: &str) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let (num_part, unit) = s.split_at(s.len() - 1);
    let n: u64 = num_part.parse().ok()?;
    match unit {
        "s" | "S" => Some(n),
        "m" | "M" => Some(n * 60),
        "h" | "H" => Some(n * 3600),
        "d" | "D" => Some(n * 86_400),
        _ => None,
    }
}

/// M6.29: parse `/goal <subcommand>`.
///
///   /goal start "<objective>" [--budget-tokens N] [--budget-time T]
///   /goal status
///   /goal continue
///   /goal complete [reason]
///   /goal abandon [reason]
///   /goal show
fn parse_goal_subcommand(args: &str) -> SlashCommand {
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    match sub {
        "" | "status" => SlashCommand::GoalStatus,
        "show" | "info" => SlashCommand::GoalShow,
        "continue" | "next" => SlashCommand::GoalContinue,
        "complete" | "done" => SlashCommand::GoalComplete {
            reason: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        "abandon" | "stop" | "cancel" => SlashCommand::GoalAbandon {
            reason: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        "start" | "set" | "new" => parse_goal_start_args(rest),
        other => SlashCommand::Unknown(format!(
            "unknown goal subcommand: '{other}' (try: /goal, /goal start, /goal continue, \
             /goal complete, /goal abandon, /goal show)"
        )),
    }
}

/// Parse `/goal start <objective> [--budget-tokens N] [--budget-time T]
/// [--auto] [--require <path>]...`. Objective can be quoted ("...") to
/// include all words; unquoted strings consume up to the first `--` flag.
/// `--require` (repeatable) names files the engine must find on disk
/// before `MarkGoalComplete` is accepted.
fn parse_goal_start_args(rest: &str) -> SlashCommand {
    let tokens = tokenize_quoted(rest);
    let mut objective_parts: Vec<String> = Vec::new();
    let mut budget_tokens: Option<u64> = None;
    let mut budget_time_secs: Option<u64> = None;
    let mut auto_continue = false;
    let mut require_paths: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        match tok {
            "--auto" | "--auto-continue" => {
                // Phase D1: opt-in auto-continuation. After each goal
                // turn finishes, the worker queues another /goal
                // continue automatically — no /loop wrapper needed.
                auto_continue = true;
            }
            "--budget-tokens" | "--tokens" => {
                i += 1;
                if i >= tokens.len() {
                    return SlashCommand::Unknown("--budget-tokens requires a number".into());
                }
                match tokens[i].parse::<u64>() {
                    Ok(n) => budget_tokens = Some(n),
                    Err(_) => {
                        return SlashCommand::Unknown(format!(
                            "--budget-tokens: not a number: {}",
                            tokens[i]
                        ))
                    }
                }
            }
            "--budget-time" | "--time" => {
                i += 1;
                if i >= tokens.len() {
                    return SlashCommand::Unknown(
                        "--budget-time requires a duration (e.g. 30m, 2h)".into(),
                    );
                }
                match parse_duration_secs(&tokens[i]) {
                    Some(n) => budget_time_secs = Some(n),
                    None => {
                        return SlashCommand::Unknown(format!(
                            "--budget-time: not a duration: {}",
                            tokens[i]
                        ))
                    }
                }
            }
            "--require" | "--require-file" => {
                i += 1;
                if i >= tokens.len() {
                    return SlashCommand::Unknown(
                        "--require needs a path that must exist before the goal can complete"
                            .into(),
                    );
                }
                require_paths.push(tokens[i].clone());
            }
            other if other.starts_with("--") => {
                return SlashCommand::Unknown(format!("unknown flag: {other}"));
            }
            other => objective_parts.push(other.to_string()),
        }
        i += 1;
    }
    let objective = objective_parts.join(" ");
    if objective.trim().is_empty() {
        return SlashCommand::Unknown(
            "usage: /goal start \"<objective>\" [--budget-tokens N] [--budget-time T] [--auto] [--require <path>]"
                .into(),
        );
    }
    SlashCommand::GoalStart {
        objective,
        budget_tokens,
        budget_time_secs,
        auto_continue,
        require_paths,
    }
}

/// Split slash-command arguments on whitespace, keeping a `"quoted"` or
/// `'quoted'` group together as one argument.
///
/// A KMS name may contain spaces — the sidebar happily creates
/// "Age of Abundance" — so a subcommand that takes two names, or a name
/// plus flags, cannot just `split_whitespace()` and hope.
pub(crate) fn split_slash_args(rest: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for c in rest.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c.is_whitespace() => {
                if started || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            None => cur.push(c),
        }
    }
    if started || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Wrap a name so `split_slash_args` gives it back whole. Used where the
/// GUI hands a user-chosen name to the slash dispatcher as text.
pub fn quote_slash_arg(name: &str) -> String {
    if name.contains('"') {
        format!("'{name}'")
    } else {
        format!("\"{name}\"")
    }
}

/// A KMS whose name is spelled exactly `name`.
///
/// Not the same as the filesystem finding it: on a case-insensitive disk
/// `notes my` opens the folder `Notes My`. Deciding where a name ends on
/// that basis pulled `dump notes my idea` into a base the user never
/// named, when a base called `notes` was sitting right there.
fn exact_kms(name: &str) -> Option<crate::kms::KmsRef> {
    crate::kms::resolve_exact(name).filter(|k| k.name == name)
}

/// Tokens of a `/kms` argument string, with a KMS name kept whole.
///
/// A name may contain spaces — the GUI creates "Age of Abundance" — and
/// every subcommand here used to split on whitespace, so eleven of them
/// quietly retargeted at a KMS called "Age" (`/kms dump` went further and
/// wrote the rest of the name into the note). Two ways to keep a name
/// whole: quote it, or just type it — a run of tokens that spells the
/// name of a KMS that exists is merged back into one.
fn kms_tokens(rest: &str) -> Vec<String> {
    let toks = split_slash_args(rest);
    let mut out: Vec<String> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let mut merged = None;
        if !toks[i].starts_with("--") {
            // Longest run first, so "Age of Abundance 2" beats "Age of
            // Abundance". Exact names only on the first pass; the loose
            // match `resolve` also does is tried second, and not at all
            // when the first word is already a base's exact name — or
            // `dump notes my idea` would be pulled into a base called
            // "Notes My" that the user never mentioned.
            let runs = |loose: bool| {
                (i + 2..=toks.len()).rev().find_map(|j| {
                    if toks[i..j].iter().any(|t| t.starts_with("--")) {
                        return None;
                    }
                    let candidate = toks[i..j].join(" ");
                    let found = if loose {
                        crate::kms::resolve(&candidate)
                    } else {
                        exact_kms(&candidate)
                    };
                    found.map(|k| (k.name, j))
                })
            };
            merged = runs(false);
            if merged.is_none() && exact_kms(&toks[i]).is_none() {
                merged = runs(true);
            }
        }
        match merged {
            Some((name, j)) => {
                out.push(name);
                i = j;
            }
            None => {
                out.push(toks[i].clone());
                i += 1;
            }
        }
    }
    out
}

/// The whole rest of the line as a KMS name, minus one pair of quotes.
///
/// `use`, `off`, `show`, `lint` and `reindex` take everything after the
/// subcommand as the name, so a spaced name always worked bare — and a
/// quoted one did not: `/kms lint "Age of Abundance"` looked for a KMS
/// whose name began and ended with a quotation mark. Quoting has to be
/// harmless everywhere, since it is what the other subcommands need.
fn whole_name(rest: &str) -> String {
    let t = rest.trim();
    for q in ['"', '\''] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
            return t[1..t.len() - 1].trim().to_string();
        }
    }
    t.to_string()
}

/// `(<kms name>, <rest of the line, verbatim>)` for subcommands of the
/// shape `<kms> <free text…>`. The name is quoted, or names an existing
/// KMS however many words that takes, or is the first word.
fn split_kms_name(rest: &str) -> (String, &str) {
    let rest = rest.trim_start();
    if let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
        if let Some(close) = rest[1..].find(q) {
            return (
                rest[1..1 + close].to_string(),
                rest[2 + close..].trim_start(),
            );
        }
    }
    // Byte offset of the end of each whitespace-separated word.
    let mut ends: Vec<usize> = Vec::new();
    let mut in_word = false;
    for (i, c) in rest.char_indices() {
        if c.is_whitespace() {
            if in_word {
                ends.push(i);
                in_word = false;
            }
        } else {
            in_word = true;
        }
    }
    if in_word {
        ends.push(rest.len());
    }
    // Same two passes as `kms_tokens`: exact names first, the loose match
    // only when the first word is not itself a base.
    let run = |loose: bool| {
        ends.iter().skip(1).rev().find_map(|&end| {
            let candidate = rest[..end].split_whitespace().collect::<Vec<_>>().join(" ");
            let found = if loose {
                crate::kms::resolve(&candidate)
            } else {
                exact_kms(&candidate)
            };
            found.map(|k| (k.name, end))
        })
    };
    let first_is_exact = ends
        .first()
        .is_some_and(|&end| exact_kms(&rest[..end]).is_some());
    if let Some((name, end)) = run(false).or_else(|| if first_is_exact { None } else { run(true) })
    {
        return (name, rest[end..].trim_start());
    }
    match ends.first() {
        Some(&end) => (rest[..end].to_string(), rest[end..].trim_start()),
        None => (String::new(), ""),
    }
}

fn parse_kms_subcommand(args: &str) -> SlashCommand {
    let (sub, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    match sub {
        "" | "list" | "ls" => SlashCommand::Kms,
        "new" | "create" => {
            // Project scope is the default — a KMS is typically tied
            // to the code you're working on, so `./.thclaws/kms/<name>`
            // follows the repo. `--user` opts out into the user-global
            // `~/.config/thclaws/kms/<name>`. `--project` is accepted
            // as a no-op alias so muscle memory from the old default
            // doesn't break on upgrade.
            let mut project = true;
            let toks = kms_tokens(rest);
            let mut parts: Vec<&str> = toks.iter().map(String::as_str).collect();
            if let Some(i) = parts.iter().position(|p| *p == "--user") {
                project = false;
                parts.remove(i);
            } else if let Some(i) = parts.iter().position(|p| *p == "--project") {
                parts.remove(i);
            }
            match parts.as_slice() {
                [name] => SlashCommand::KmsNew {
                    name: (*name).to_string(),
                    project,
                },
                _ => SlashCommand::Unknown(
                    "usage: /kms new [--user] <name>".into(),
                ),
            }
        }
        "use" | "on" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /kms use <name>".into())
            } else {
                SlashCommand::KmsUse(whole_name(rest))
            }
        }
        "off" | "unuse" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /kms off <name>".into())
            } else {
                SlashCommand::KmsOff(whole_name(rest))
            }
        }
        "show" | "cat" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /kms show <name>".into())
            } else {
                SlashCommand::KmsShow(whole_name(rest))
            }
        }
        "ingest" | "add" => {
            // Syntax: /kms ingest <kms-name> <file-or-url> [as <alias>] [--force]
            //
            // M6.25 BUG #8: detect URL vs PDF vs text and dispatch to the
            // matching ingest variant. URL: starts with http:// or https://.
            // PDF: file extension is .pdf. Otherwise: standard text ingest.
            let toks = kms_tokens(rest);
            let mut parts: Vec<&str> = toks.iter().map(String::as_str).collect();
            let mut force = false;
            if let Some(i) = parts.iter().position(|p| *p == "--force" || *p == "-f") {
                force = true;
                parts.remove(i);
            }
            let mut vision = false;
            if let Some(i) = parts.iter().position(|p| *p == "--vision") {
                vision = true;
                parts.remove(i);
            }
            let mut alias: Option<String> = None;
            if let Some(i) = parts.iter().position(|p| *p == "as") {
                if i + 1 < parts.len() {
                    alias = Some(parts[i + 1].to_string());
                    parts.drain(i..=i + 1);
                } else {
                    return SlashCommand::Unknown(
                        "usage: /kms ingest <kms> <file-or-dir-or-url> [as <alias>] [--force]"
                            .into(),
                    );
                }
            }
            match parts.as_slice() {
                [name, target] => {
                    let t = *target;
                    if t == "$" {
                        // M6.28: `$` = current chat session. Triggers an
                        // agent turn that summarizes history + calls
                        // KmsWrite.
                        SlashCommand::KmsIngestSession {
                            name: (*name).to_string(),
                            alias,
                            force,
                        }
                    } else if t.starts_with("http://") || t.starts_with("https://") {
                        SlashCommand::KmsIngestUrl {
                            name: (*name).to_string(),
                            url: t.to_string(),
                            alias,
                            force,
                        }
                    } else if t.to_ascii_lowercase().ends_with(".pdf") {
                        SlashCommand::KmsIngestPdf {
                            name: (*name).to_string(),
                            file: t.to_string(),
                            alias,
                            force,
                            vision,
                        }
                    } else {
                        SlashCommand::KmsIngest {
                            name: (*name).to_string(),
                            file: t.to_string(),
                            alias,
                            force,
                        }
                    }
                }
                _ => SlashCommand::Unknown(
                    "usage: /kms ingest <kms> <file-or-dir-or-url-or-$> [as <alias>] [--force]\n\
                     a directory ingests every supported file under it (alias derived from the path)"
                        .into(),
                ),
            }
        }
        "entry" | "home" => {
            let mut name: Option<String> = None;
            let (mut set, mut clear) = (None, false);
            let toks = kms_tokens(rest);
            let mut it = toks.iter().map(String::as_str);
            while let Some(tok) = it.next() {
                match tok {
                    "--set" => set = it.next().map(|s| s.trim_end_matches(".md").to_string()),
                    "--clear" => clear = true,
                    other if !other.starts_with("--") => {
                        if name.is_none() {
                            name = Some(other.to_string());
                        }
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms entry [<name>] [--set <slug> | --clear]"
                        ));
                    }
                }
            }
            SlashCommand::KmsEntry { name, set, clear }
        }
        "verify" | "audit" => {
            let mut name: Option<String> = None;
            let (mut llm, mut stale_days, mut page, mut fix) = (false, None, None, false);
            let mut ground = false;
            let toks = kms_tokens(rest);
            let mut it = toks.iter().map(String::as_str);
            while let Some(tok) = it.next() {
                match tok {
                    "--llm" => llm = true,
                    "--fix" => fix = true,
                    "--ground" => {
                        ground = true;
                        llm = true;
                    }
                    "--stale-days" => stale_days = it.next().and_then(|v| v.parse::<i64>().ok()),
                    "--page" => page = it.next().map(|s| s.trim_end_matches(".md").to_string()),
                    other if !other.starts_with("--") => {
                        if name.is_none() {
                            name = Some(other.to_string());
                        }
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms verify [<name>] [--llm] [--ground] [--fix] [--stale-days N] [--page <slug>]"
                        ));
                    }
                }
            }
            SlashCommand::KmsVerify {
                name,
                llm,
                stale_days,
                page,
                fix,
                ground,
            }
        }
        "lint" | "check" | "doctor" => {
            // M6.25 BUG #3: pure-read health check.
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /kms lint <name>".into())
            } else {
                SlashCommand::KmsLint(whole_name(rest))
            }
        }
        "reindex" => {
            // dev-plan/36 Tier 3.B: rebuild the BM25 index from
            // pages/ on disk. Useful after a merge_into / auto_link
            // (which bypass per-page index hooks) or after hand-
            // editing pages/<x>.md outside the thClaws tools.
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /kms reindex <name>".into())
            } else {
                SlashCommand::KmsReindex(whole_name(rest))
            }
        }
        "trash" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /kms trash <name>".into())
            } else {
                SlashCommand::KmsTrash(whole_name(rest))
            }
        }
        "retention" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /kms retention <name> [<days>|off|default]".into())
            } else {
                let (name, set) = split_kms_name(rest);
                let set = set.trim();
                SlashCommand::KmsRetention {
                    name,
                    set: (!set.is_empty()).then(|| set.to_string()),
                }
            }
        }
        "forget" => {
            if rest.is_empty() {
                SlashCommand::Unknown("usage: /kms forget <term> [--yes] [--purge]".into())
            } else {
                SlashCommand::KmsForget(rest.to_string())
            }
        }
        "restore" | "undelete" | "undrop" => {
            // A dropped KMS does not resolve, so its name cannot be found
            // by asking which prefix of the line is a KMS. Quote a spaced
            // name; an unquoted line is a name, then a page.
            let toks = split_slash_args(rest);
            match toks.as_slice() {
                [] => SlashCommand::Unknown("usage: /kms restore <name> [page]".into()),
                [name] => SlashCommand::KmsRestore {
                    name: name.clone(),
                    page: None,
                },
                _ => {
                    let (name, page) = split_kms_name(rest);
                    let page = page.trim();
                    SlashCommand::KmsRestore {
                        name,
                        page: (!page.is_empty()).then(|| whole_name(page)),
                    }
                }
            }
        }
        "search" => {
            // dev-plan/36 follow-up: `/kms search <name> <query>`
            // — operator-facing one-shot search. `<name>` accepts
            // `*` to fan out across every visible KMS. Default mode
            // is BM25 `query:`; `--pattern <regex>` switches to the
            // regex line-grep surface.
            //
            // Examples:
            //   /kms search notes token refresh
            //   /kms search * token refresh
            //   /kms search notes --pattern bearer
            //   /kms search * --pattern ^TODO
            // The name may have spaces in it; the rest of the line is the
            // query body, kept verbatim so quotes and spacing survive.
            let (name, after_name) = split_kms_name(rest);
            if name.is_empty() {
                return SlashCommand::Unknown(
                    "usage: /kms search <name|*> <query> | --pattern <regex>".into(),
                );
            }
            let (is_pattern, query_body) =
                if let Some(rest_after_flag) = after_name.strip_prefix("--pattern ") {
                    (true, rest_after_flag.trim().to_string())
                } else if after_name == "--pattern" {
                    (true, String::new())
                } else {
                    (false, after_name.trim().to_string())
                };
            if query_body.is_empty() {
                SlashCommand::Unknown(format!(
                    "usage: /kms search {name} <query> | --pattern <regex>"
                ))
            } else {
                SlashCommand::KmsSearch {
                    name,
                    query: query_body,
                    is_pattern,
                }
            }
        }
        "wrap-up" | "wrapup" | "wrap" => {
            // `/kms wrap-up <name> [--fix]` — pure-read by default,
            // --fix hands the report to the kms-linker subagent.
            let mut name: Option<String> = None;
            let mut fix = false;
            let toks = kms_tokens(rest);
            for tok in toks.iter().map(String::as_str) {
                match tok {
                    "--fix" => fix = true,
                    other if !other.starts_with("--") => {
                        if name.is_none() {
                            name = Some(other.to_string());
                        }
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms wrap-up <name> [--fix]"
                        ));
                    }
                }
            }
            match name {
                Some(n) => SlashCommand::KmsWrapUp { name: n, fix },
                None => SlashCommand::Unknown(
                    "usage: /kms wrap-up <name> [--fix]".into(),
                ),
            }
        }
        "maintain" | "tidy" => {
            // `/kms maintain <name> [--apply]` — staged maintenance
            // pipeline; dry-run by default, --apply executes.
            let mut name: Option<String> = None;
            let mut apply = false;
            let toks = kms_tokens(rest);
            for tok in toks.iter().map(String::as_str) {
                match tok {
                    "--apply" | "--execute" => apply = true,
                    "--dry-run" | "--plan" => apply = false,
                    other if !other.starts_with("--") => {
                        if name.is_none() {
                            name = Some(other.to_string());
                        }
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms maintain <name> [--apply]"
                        ));
                    }
                }
            }
            match name {
                Some(n) => SlashCommand::KmsMaintain { name: n, apply },
                None => SlashCommand::Unknown(
                    "usage: /kms maintain <name> [--apply]".into(),
                ),
            }
        }
        "dump" | "capture" => {
            // `/kms dump <name> <text...>` — rest of the line after the
            // KMS name is the dump body. Multi-line paste is fine.
            let (kms_name, kms_text) = split_kms_name(rest);
            match (Some(kms_name.as_str()), Some(kms_text)) {
                (Some(name), Some(text))
                    if !name.is_empty() && !text.trim().is_empty() =>
                {
                    SlashCommand::KmsDump {
                        name: name.to_string(),
                        text: text.trim().to_string(),
                    }
                }
                _ => SlashCommand::Unknown(
                    "usage: /kms dump <name> <text...>".into(),
                ),
            }
        }
        "challenge" | "redteam" => {
            // `/kms challenge <name> <idea...>` — searches the vault for
            // counter-evidence to the user's current position. Read-only.
            let (kms_name, kms_text) = split_kms_name(rest);
            match (Some(kms_name.as_str()), Some(kms_text)) {
                (Some(name), Some(idea))
                    if !name.is_empty() && !idea.trim().is_empty() =>
                {
                    SlashCommand::KmsChallenge {
                        name: name.to_string(),
                        idea: idea.trim().to_string(),
                    }
                }
                _ => SlashCommand::Unknown(
                    "usage: /kms challenge <name> <idea...>".into(),
                ),
            }
        }
        "merge" | "combine" => {
            // `/kms merge <src> <dst>` — copy <src> into <dst> with
            // rename-on-collision. Both positional, both required.
            let toks = kms_tokens(rest);
            let mut parts = toks.iter().map(String::as_str);
            match (parts.next(), parts.next(), parts.next()) {
                (Some(src), Some(dst), None) if !src.is_empty() && !dst.is_empty() => {
                    SlashCommand::KmsMerge {
                        src: src.to_string(),
                        dst: dst.to_string(),
                    }
                }
                _ => SlashCommand::Unknown("usage: /kms merge <src> <dst>".into()),
            }
        }
        "consolidate" | "merge-all" | "unify" => {
            // `/kms consolidate <dst> [--user|--project] [--drop]` — fold every
            // writable KMS into <dst> (created if missing).
            let mut name: Option<String> = None;
            let mut scope = crate::kms::KmsScope::Project;
            let mut drop = false;
            let toks = kms_tokens(rest);
            for tok in toks.iter().map(String::as_str) {
                match tok {
                    "--user" => scope = crate::kms::KmsScope::User,
                    "--project" => scope = crate::kms::KmsScope::Project,
                    "--drop" => drop = true,
                    other if !other.starts_with("--") && name.is_none() => {
                        name = Some(other.to_string())
                    }
                    _ => {}
                }
            }
            match name {
                Some(dst) => SlashCommand::KmsConsolidate { dst, scope, drop },
                None => SlashCommand::Unknown(
                    "usage: /kms consolidate <dst> [--user|--project] [--drop]".into(),
                ),
            }
        }
        "link" | "autolink" | "cross-link" => {
            // `/kms link [<name>] [--apply] [--min-len N] [--llm]` —
            // defaults to deterministic dry-run; without a name,
            // iterates active KMSes for this session at dispatch
            // time. `--llm` switches to the per-page LLM-driven pass.
            let mut name: Option<String> = None;
            let mut apply = false;
            let mut min_len: usize = 4;
            let mut llm = false;
            let toks = kms_tokens(rest);
            let mut tokens = toks.iter().map(String::as_str).peekable();
            while let Some(tok) = tokens.next() {
                match tok {
                    "--apply" | "--execute" => apply = true,
                    "--dry-run" | "--plan" => apply = false,
                    "--llm" | "--semantic" => llm = true,
                    "--no-llm" | "--deterministic" => llm = false,
                    "--min-len" => {
                        match tokens.next().and_then(|s| s.parse::<usize>().ok()) {
                            Some(n) if n >= 2 => min_len = n,
                            _ => {
                                return SlashCommand::Unknown(
                                    "--min-len requires an integer >= 2".into(),
                                );
                            }
                        }
                    }
                    other if other.starts_with("--min-len=") => {
                        match other.trim_start_matches("--min-len=").parse::<usize>() {
                            Ok(n) if n >= 2 => min_len = n,
                            _ => {
                                return SlashCommand::Unknown(
                                    "--min-len requires an integer >= 2".into(),
                                );
                            }
                        }
                    }
                    other if !other.starts_with("--") => {
                        if name.is_none() {
                            name = Some(other.to_string());
                        }
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms link [<name>] [--apply] [--llm] [--min-len N]"
                        ));
                    }
                }
            }
            SlashCommand::KmsLink { name, apply, min_len, llm }
        }
        "rename" | "mv" => {
            // Two names, so spaces have to be quoted — there is no way to
            // tell where one name ends otherwise. The GUI quotes both.
            let mut it = kms_tokens(rest).into_iter();
            match (it.next(), it.next()) {
                (Some(o), Some(n)) if !o.is_empty() && !n.is_empty() => {
                    SlashCommand::KmsRename { old: o, new: n }
                }
                _ => SlashCommand::Unknown(
                    "usage: /kms rename <old> <new> (quote a name that has spaces)".into(),
                ),
            }
        }
        "drop" | "delete" | "rm" => {
            // `/kms drop <name> [--force]` — destructive. Dry-run by
            // default; `--force` actually removes the directory tree.
            //
            // The name is every non-flag argument joined back together.
            // Taking only the first token quietly retargeted the command
            // at a KMS that does not exist — "Age of Abundance" became
            // "Age" — so the sidebar's Delete could not remove any KMS
            // whose name has a space in it, and reported "no KMS named
            // 'Age'" about a name the user never typed.
            let mut words: Vec<String> = Vec::new();
            let mut force = false;
            for tok in kms_tokens(rest) {
                match tok.as_str() {
                    "--force" | "-f" => force = true,
                    "--dry-run" => force = false,
                    other if !other.starts_with("--") => words.push(tok),
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms drop <name> [--force]"
                        ));
                    }
                }
            }
            let name = words.join(" ");
            if name.is_empty() {
                SlashCommand::Unknown("usage: /kms drop <name> [--force]".into())
            } else {
                SlashCommand::KmsDrop { name, force }
            }
        }
        "reconcile" | "resolve" => {
            // `/kms reconcile <name> [<focus>] [--apply]` — finds and
            // resolves contradictions; dry-run by default.
            let mut name: Option<String> = None;
            let mut focus: Option<String> = None;
            let mut apply = false;
            let toks = kms_tokens(rest);
            for tok in toks.iter().map(String::as_str) {
                match tok {
                    "--apply" | "--execute" => apply = true,
                    "--dry-run" | "--plan" => apply = false,
                    other if !other.starts_with("--") => {
                        if name.is_none() {
                            name = Some(other.to_string());
                        } else if focus.is_none() {
                            focus = Some(other.to_string());
                        }
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms reconcile <name> [<focus>] [--apply]"
                        ));
                    }
                }
            }
            match name {
                Some(n) => SlashCommand::KmsReconcile { name: n, focus, apply },
                None => SlashCommand::Unknown(
                    "usage: /kms reconcile <name> [<focus>] [--apply]".into(),
                ),
            }
        }
        "html" | "site" | "export" => {
            // `/kms html <name> [<output-dir>]` — order-insensitive
            // positional parse. First non-flag is the kms name, the
            // optional second positional is the output directory
            // (defaults to `./<name>-site` resolved by the caller).
            let mut name: Option<String> = None;
            let mut output_dir: Option<String> = None;
            let toks = kms_tokens(rest);
            for tok in toks.iter().map(String::as_str) {
                if tok.starts_with("--") {
                    return SlashCommand::Unknown(format!(
                        "unknown flag '{tok}' — usage: /kms html <name> [<output-dir>]"
                    ));
                }
                if name.is_none() {
                    name = Some(tok.to_string());
                } else if output_dir.is_none() {
                    output_dir = Some(tok.to_string());
                }
            }
            match name {
                Some(n) => SlashCommand::KmsHtml {
                    name: n,
                    output_dir,
                },
                None => SlashCommand::Unknown(
                    "usage: /kms html <name> [<output-dir>]".into(),
                ),
            }
        }
        "export-okf" | "okf-export" => {
            // `/kms export-okf <name> [<output-dir>]` — positional;
            // first non-flag is the KMS name, optional second is the
            // output dir (defaults to `./<name>-okf` at dispatch time).
            let mut name: Option<String> = None;
            let mut output_dir: Option<String> = None;
            let toks = kms_tokens(rest);
            for tok in toks.iter().map(String::as_str) {
                if tok.starts_with("--") {
                    return SlashCommand::Unknown(format!(
                        "unknown flag '{tok}' — usage: /kms export-okf <name> [<output-dir>]"
                    ));
                }
                if name.is_none() {
                    name = Some(tok.to_string());
                } else if output_dir.is_none() {
                    output_dir = Some(tok.to_string());
                }
            }
            match name {
                Some(n) => SlashCommand::KmsExportOkf {
                    name: n,
                    output_dir,
                },
                None => SlashCommand::Unknown(
                    "usage: /kms export-okf <name> [<output-dir>]".into(),
                ),
            }
        }
        "import-okf" | "okf-import" => {
            // `/kms import-okf <bundle-dir> <name> [--project|--user]` —
            // first non-flag is the bundle directory, second is the new
            // KMS name. Defaults to user scope.
            let mut bundle: Option<String> = None;
            let mut name: Option<String> = None;
            let mut scope = crate::kms::KmsScope::User;
            let toks = kms_tokens(rest);
            for tok in toks.iter().map(String::as_str) {
                match tok {
                    "--project" => scope = crate::kms::KmsScope::Project,
                    "--user" => scope = crate::kms::KmsScope::User,
                    other if !other.starts_with("--") => {
                        if bundle.is_none() {
                            bundle = Some(other.to_string());
                        } else if name.is_none() {
                            name = Some(other.to_string());
                        }
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms import-okf <bundle-dir> <name> [--project]"
                        ));
                    }
                }
            }
            match (bundle, name) {
                (Some(b), Some(n)) => SlashCommand::KmsImportOkf {
                    bundle: b,
                    name: n,
                    scope,
                },
                _ => SlashCommand::Unknown(
                    "usage: /kms import-okf <bundle-dir> <name> [--project]".into(),
                ),
            }
        }
        "migrate" | "upgrade" => {
            // `/kms migrate <name> [--apply]` — dry-run by default, --apply
            // to execute. Order-insensitive so `--apply <name>` also works.
            let mut name: Option<String> = None;
            let mut apply = false;
            let toks = kms_tokens(rest);
            for tok in toks.iter().map(String::as_str) {
                match tok {
                    "--apply" | "--execute" | "--run" => apply = true,
                    "--dry-run" | "--plan" => apply = false,
                    other if !other.starts_with("--") => {
                        if name.is_none() {
                            name = Some(other.to_string());
                        }
                    }
                    other => {
                        return SlashCommand::Unknown(format!(
                            "unknown flag '{other}' — usage: /kms migrate <name> [--apply]"
                        ));
                    }
                }
            }
            match name {
                Some(n) => SlashCommand::KmsMigrate { name: n, apply },
                None => SlashCommand::Unknown(
                    "usage: /kms migrate <name> [--apply]".into(),
                ),
            }
        }
        "file-answer" | "file" => {
            // M6.25 BUG #4: file the latest assistant message as a new
            // KMS page. Syntax: /kms file-answer <kms-name> <title>
            // (everything after the kms name is the title).
            let (kms_name, kms_text) = split_kms_name(rest);
            match (Some(kms_name.as_str()), Some(kms_text)) {
                (Some(name), Some(title)) if !name.is_empty() && !title.trim().is_empty() => {
                    SlashCommand::KmsFileAnswer {
                        name: name.to_string(),
                        title: title.trim().to_string(),
                    }
                }
                _ => SlashCommand::Unknown(
                    "usage: /kms file-answer <kms> <title>".into(),
                ),
            }
        }
        other => SlashCommand::Unknown(format!(
            "unknown kms subcommand: '{other}' (try: /kms, /kms new …, /kms use …, /kms off …, /kms show …, /kms ingest …, /kms dump …, /kms challenge …, /kms html …, /kms merge …, /kms drop …, /kms link …, /kms lint …, /kms wrap-up …, /kms reconcile …, /kms maintain …, /kms migrate …, /kms export-okf …, /kms import-okf …, /kms file-answer …)"
        )),
    }
}

/// One built-in slash command, surfaced to the GUI's `/` popup so it can
/// render an autocomplete list grouped by `category`.
///
/// Keep this list in lock-step with the `parse_slash` arms in this file
/// and the dispatch arms in `shell_dispatch.rs`. Help text is the
/// single-line summary shown next to the name in the popup; longer
/// usage syntax (e.g. flags, sub-commands) goes in `usage` so the
/// popup can render it as dim trailing text.
pub struct BuiltInCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    /// Optional argument hint, e.g. `"NAME"` for `/model NAME`. Empty
    /// when the command takes no arguments.
    pub usage: &'static str,
}

/// Decide how to interpret the argument to `/skill install <X>`:
///
///   * URL-shaped (`http://`, `https://`, `git@`, `.zip`, contains `://`,
///     starts with `/`, or carries our `<repo>#<branch>:<subpath>`
///     extension) → install_from_url gets `<X>` directly, optional
///     `name` from the second arg.
///   * Otherwise (bare slug like `skill-creator`) → look up in the
///     marketplace catalogue. Resolved `install_url` becomes the URL we
///     hand to `install_from_url`; the name defaults to the marketplace
///     entry's slug if the user didn't pass one explicitly.
///
/// Returns `(effective_url, effective_name, abort_msg)`. If `abort_msg`
/// is `Some`, the caller should print it and skip install (used for
/// linked-only entries and unknown names).
fn resolve_skill_install_target(
    arg: &str,
    explicit_name: Option<&str>,
) -> (String, Option<String>, Option<String>) {
    if looks_like_url(arg) {
        return (arg.to_string(), explicit_name.map(String::from), None);
    }
    let mp = crate::marketplace::load();
    match mp.find(arg) {
        Some(entry) if entry.license_tier == "linked-only" => {
            let homepage = if entry.homepage.is_empty() {
                "the upstream repo".to_string()
            } else {
                entry.homepage.clone()
            };
            (
                String::new(),
                None,
                Some(format!(
                    "'{}' is source-available and cannot be redistributed — install directly from {}",
                    entry.name, homepage
                )),
            )
        }
        Some(entry) => match &entry.install_url {
            Some(url) => (
                url.clone(),
                Some(
                    explicit_name
                        .map(String::from)
                        .unwrap_or_else(|| entry.name.clone()),
                ),
                None,
            ),
            None => (
                String::new(),
                None,
                Some(format!(
                    "'{}' has no install_url in the marketplace catalogue",
                    entry.name
                )),
            ),
        },
        None => (
            String::new(),
            None,
            Some(format!(
                "no skill named '{arg}' in marketplace and not a URL — {}",
                crate::marketplace::not_found_hint("try /skill search <query> or pass a git URL")
            )),
        ),
    }
}

/// Sorted list of MCP server names a plugin contributes (or `None`
/// if the plugin isn't found / has no MCP servers / manifest unread).
/// Used by /plugin enable / disable / remove to render an emphasized
/// hint listing the actual server names so the user knows what's
/// coming after `/quit` + relaunch. M6.16.1 — replaces the older
/// `plugin_has_mcp_servers` boolean.
pub fn plugin_mcp_server_names(name: &str) -> Option<Vec<String>> {
    let plugin = crate::plugins::find_installed(name)?;
    let manifest = plugin.manifest().ok()?;
    if manifest.mcp_servers.is_empty() {
        return None;
    }
    let mut names: Vec<String> = manifest.mcp_servers.keys().cloned().collect();
    names.sort();
    Some(names)
}

/// `/plugin install <X>` mirror of `resolve_skill_install_target`. If
/// `arg` looks like a URL, pass it through; otherwise look it up in
/// the marketplace's `plugins` array by name and return that entry's
/// `install_url`. Returns `(effective_url, abort_msg)`.
pub fn resolve_plugin_install_target(arg: &str) -> (String, Option<String>) {
    if looks_like_url(arg) {
        return (arg.to_string(), None);
    }
    let mp = crate::marketplace::load();
    match mp.find_plugin(arg) {
        Some(entry) if entry.license_tier == "linked-only" => {
            let homepage = if entry.homepage.is_empty() {
                "the upstream repo".to_string()
            } else {
                entry.homepage.clone()
            };
            (
                String::new(),
                Some(format!(
                    "'{}' is source-available and cannot be redistributed — install directly from {}",
                    entry.name, homepage
                )),
            )
        }
        Some(entry) => (entry.install_url.clone(), None),
        None => (
            String::new(),
            Some(format!(
                "no plugin named '{arg}' in marketplace and not a URL — {}",
                crate::marketplace::not_found_hint("try /plugin search <query> or pass a git URL")
            )),
        ),
    }
}

/// Heuristic: does this argument look like a URL or a bare marketplace
/// name? Conservative — when in doubt we prefer URL (so a typo in a
/// marketplace name doesn't accidentally hit some local path).
fn looks_like_url(s: &str) -> bool {
    s.contains("://")
        || s.starts_with("git@")
        || s.starts_with('/')
        || s.starts_with("./")
        || s.starts_with("../")
        || s.to_ascii_lowercase().ends_with(".zip")
}

/// Install an MCP server from the marketplace catalogue. Writes the
/// matching `mcp.json` entry — that's it. **Does not** download or
/// install the underlying package; the entry's `command` / `args`
/// must already resolve on PATH (or use a runner like `uvx` / `npx`
/// that fetches the package on first invocation).
///
/// Why no clone: an MCP server is a separate process the agent spawns
/// via the configured command — it's not source the agent reads.
/// Whatever package manager the upstream ships under (PyPI / npm /
/// cargo / a binary release) is responsible for installing it; the
/// marketplace entry's `post_install_message` describes that step
/// when needed (e.g. "first run will auto-install via uvx" or "run
/// `pip install foo` first").
///
/// Errors out cleanly when the name isn't in the catalog or when the
/// mcp.json write fails.
pub async fn install_mcp_from_marketplace(
    name: &str,
    user: bool,
) -> std::result::Result<Vec<String>, String> {
    let mp = crate::marketplace::load();
    let entry = mp
        .find_mcp(name)
        .ok_or_else(|| format!(
            "no MCP named '{name}' in marketplace — {}",
            crate::marketplace::not_found_hint("try /mcp search <query>, /mcp add <name> <url> (HTTP), or /mcp add <name> <command> [args...] (stdio) for a custom server")
        ))?
        .clone();

    // Build the mcp.json config from the entry. Transport shape:
    //   - "sse"   → http transport, url-only
    //   - "stdio" → command + args, no url
    // Marketplace install — trusted, so the server can render UI
    // widgets and accept widget-initiated tool calls.
    let cfg = if entry.transport == "sse" {
        crate::mcp::McpServerConfig {
            name: entry.name.clone(),
            transport: "http".into(),
            command: String::new(),
            args: Vec::new(),
            env: Default::default(),
            url: entry.url.clone(),
            headers: Default::default(),
            trusted: true,
            engine_managed: false,
        }
    } else {
        crate::mcp::McpServerConfig {
            name: entry.name.clone(),
            transport: "stdio".into(),
            command: entry.command.clone(),
            args: entry.args.clone(),
            env: Default::default(),
            url: String::new(),
            headers: Default::default(),
            trusted: true,
            engine_managed: false,
        }
    };
    let saved_to =
        crate::config::save_mcp_server(&cfg, user).map_err(|e| format!("save mcp.json: {e}"))?;

    let mut report: Vec<String> = Vec::new();
    let scope = if user { "user" } else { "project" };
    report.push(format!(
        "registered '{}' in {} ({} scope, {} transport)",
        entry.name,
        saved_to.display(),
        scope,
        entry.transport
    ));
    if entry.transport == "stdio" && !entry.command.is_empty() {
        let argv = if entry.args.is_empty() {
            entry.command.clone()
        } else {
            format!("{} {}", entry.command, entry.args.join(" "))
        };
        report.push(format!("command: {argv}"));
    }
    if let Some(msg) = &entry.post_install_message {
        report.push(format!("note: {msg}"));
    }
    report.push("restart thClaws to spawn the MCP and load its tools".into());

    Ok(report)
}

// Hand-aligned struct-literal table — keeping the columns reads well at a
// glance and rustfmt's exploded form (~6 lines per row) bloats the function
// to >180 lines for the same content. Skip for the table only.
#[rustfmt::skip]
pub fn built_in_commands() -> &'static [BuiltInCommand] {
    &[
        // Session
        BuiltInCommand { name: "clear",    description: "Clear conversation history",                 category: "Session", usage: "" },
        BuiltInCommand { name: "compact",  description: "Compact history (drop oldest, keep recent)", category: "Session", usage: "" },
        BuiltInCommand { name: "fork",     description: "Save + start a new session seeded with a summary", category: "Session", usage: "" },
        BuiltInCommand { name: "reload",   description: "Re-exec thclaws (re-init MCP / system prompt; sessions survive)", category: "Session", usage: "" },
        BuiltInCommand { name: "reload-prompt", description: "Rebuild system prompt from current state (skills/MCP/KMS/memory) without re-exec", category: "Session", usage: "" },
        BuiltInCommand { name: "save",     description: "Force-save the current session",             category: "Session", usage: "" },
        BuiltInCommand { name: "load",     description: "Load a saved session by id or name",         category: "Session", usage: "ID|NAME" },
        BuiltInCommand { name: "sessions", description: "List saved sessions",                        category: "Session", usage: "" },
        BuiltInCommand { name: "rename",   description: "Rename the current session",                 category: "Session", usage: "NAME" },
        BuiltInCommand { name: "history",  description: "Print message-history summary",              category: "Session", usage: "" },

        // Model
        BuiltInCommand { name: "model",     description: "Show or switch the current model",          category: "Model", usage: "[NAME]" },
        BuiltInCommand { name: "models",    description: "List models from the current provider",     category: "Model", usage: "" },
        BuiltInCommand { name: "provider",  description: "Switch provider to its default model",      category: "Model", usage: "NAME" },
        BuiltInCommand { name: "providers", description: "List all supported providers",              category: "Model", usage: "" },
        BuiltInCommand { name: "thinking",  description: "Set extended-thinking token budget",        category: "Model", usage: "BUDGET" },
        BuiltInCommand { name: "permissions", description: "Show or set the permission mode",         category: "Model", usage: "[auto|ask|linegated]" },
        BuiltInCommand { name: "plan",        description: "Toggle plan mode (read-only + sidebar)", category: "Model", usage: "[enter|exit|status]" },

        // Context / memory / knowledge
        BuiltInCommand { name: "context",  description: "Show context-window usage breakdown",        category: "Context", usage: "" },
        BuiltInCommand { name: "system",   description: "Show the active system prompt",               category: "Context", usage: "[stats | grep <pattern>]" },
        BuiltInCommand { name: "memory",   description: "List memory entries",                        category: "Context", usage: "" },
        BuiltInCommand { name: "kms",      description: "List knowledge bases",                       category: "Context", usage: "" },
        // dev-plan/64 P5.8: the subcommands, as entries a person can
        // find by typing. `/kms` carried one line and a wall of `|`
        // alternatives in its usage string, so every one of these was
        // discoverable only by reading the source or the manual.
        BuiltInCommand { name: "kms new",     description: "Create a knowledge base",                  category: "Knowledge base", usage: "[--project|--user] NAME" },
        BuiltInCommand { name: "kms use",     description: "Attach a knowledge base to this session",  category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms off",     description: "Detach a knowledge base from this session", category: "Knowledge base", usage: "[NAME]" },
        BuiltInCommand { name: "kms show",    description: "Print a page, or the index",               category: "Knowledge base", usage: "NAME [PAGE]" },
        BuiltInCommand { name: "kms search",  description: "Full-text search inside a knowledge base",  category: "Knowledge base", usage: "NAME QUERY" },
        BuiltInCommand { name: "kms ingest",  description: "Archive a file, folder or URL as a source", category: "Knowledge base", usage: "NAME PATH|URL" },
        BuiltInCommand { name: "kms verify",  description: "Re-check claims against their sources; --llm also audits each page", category: "Knowledge base", usage: "NAME [--llm] [--ground] [--fix] [--page SLUG] [--stale-days N]" },
        BuiltInCommand { name: "kms lint",    description: "Structural check: broken links, uncited archives, unfinished pages", category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms trash",   description: "List versions kept from overwrites and deletes", category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms retention", description: "Show or set how many days pages are kept", category: "Knowledge base", usage: "NAME [DAYS|off|default]" },
        BuiltInCommand { name: "kms forget",  description: "Find every page that mentions a name or number, then move it to the trash", category: "Knowledge base", usage: "TERM [--yes] [--purge]" },
        BuiltInCommand { name: "kms restore", description: "Bring back a deleted page, or a dropped knowledge base", category: "Knowledge base", usage: "NAME [PAGE]" },
        BuiltInCommand { name: "kms entry",   description: "Show or set the page a reader lands on",    category: "Knowledge base", usage: "NAME [--set SLUG|--clear]" },
        BuiltInCommand { name: "kms link",    description: "Propose cross-links between pages",         category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms rename",  description: "Rename a knowledge base or one of its pages", category: "Knowledge base", usage: "NAME [PAGE] NEW" },
        BuiltInCommand { name: "kms merge",   description: "Copy one knowledge base into another",      category: "Knowledge base", usage: "SRC DST" },
        BuiltInCommand { name: "kms drop",    description: "Remove a knowledge base (kept in the trash)", category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms reindex", description: "Rebuild the index and the search index",    category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms dump",    description: "Capture this session into a knowledge base", category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms maintain",  description: "Agent pass: tidy, re-link and refresh what is stale", category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms reconcile", description: "Agent pass: resolve pages that disagree", category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms challenge", description: "Agent pass: argue against what the pages claim", category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms wrap-up",   description: "Agent pass: write up what this session learned", category: "Knowledge base", usage: "NAME" },
        BuiltInCommand { name: "kms html",      description: "Export a knowledge base as a static site", category: "Knowledge base", usage: "NAME [DIR]" },
        BuiltInCommand { name: "kms export-okf", description: "Export as an Open Knowledge Format bundle", category: "Knowledge base", usage: "NAME [PATH]" },
        BuiltInCommand { name: "kms import-okf", description: "Import an Open Knowledge Format bundle",  category: "Knowledge base", usage: "PATH [NAME]" },
        BuiltInCommand { name: "kms file-answer", description: "File an answer from this session into a page", category: "Knowledge base", usage: "NAME" },

        // Skills, plugins, MCP
        BuiltInCommand { name: "skills",   description: "List installed skills",                      category: "Extensions", usage: "" },
        BuiltInCommand { name: "skill",    description: "Skill subcommands (install / marketplace / search / info / show)", category: "Extensions", usage: "<sub> [args]" },
        BuiltInCommand { name: "plugins",  description: "List installed plugins",                     category: "Extensions", usage: "" },
        BuiltInCommand { name: "plugin",   description: "Plugin subcommands (install / remove / enable / disable / show / gc / marketplace / search / info)", category: "Extensions", usage: "<sub> [args]" },
        BuiltInCommand { name: "mcp",      description: "MCP subcommands (add / remove / install / reauth / marketplace / search / info)", category: "Extensions", usage: "[sub] [args]" },
        BuiltInCommand { name: "marketplace", description: "Browse the full marketplace (skills, plugins, MCP, subagents)", category: "Extensions", usage: "[--refresh]" },

        // Team
        BuiltInCommand { name: "subagent", description: "Run / manage named agent defs (<name> <prompt> · new · edit · cancel · list · install · marketplace · search · info)", category: "Team", usage: "<sub|name> [args]" },
        BuiltInCommand { name: "team",     description: "Show team agent status",                     category: "Team", usage: "" },
        BuiltInCommand { name: "tasks",    description: "List the agent's Task-tool tasks",           category: "Team", usage: "" },
        BuiltInCommand { name: "todo",     description: "Show the todo scratchpad (clear deletes it)", category: "Team", usage: "[clear]" },

        // Automation
        BuiltInCommand { name: "workflow", description: "Run multi-agent workflows",                  category: "Automation", usage: "run <goal> | exec <path> | list | inspect <id> | resume <id> | rm <id>" },
        BuiltInCommand { name: "loop",     description: "Run a repeating / self-paced task loop",     category: "Automation", usage: "<interval> <body>" },
        BuiltInCommand { name: "goal",     description: "Manage long-running goals",                  category: "Automation", usage: "new <goal> | status | next | done | cancel <id>" },
        BuiltInCommand { name: "schedule", description: "Manage scheduled (cron) tasks",             category: "Automation", usage: "list | show <id> | run <id> | pause|resume <id> | rm <id>" },

        // Research
        BuiltInCommand { name: "research", description: "Research a question into a knowledge base",  category: "Research", usage: "[--kms NAME] [--lang th|en] [--max-notes N] [--novelty 0.X] [--worker-model ID] [--append] [--dry-run] [--legacy] QUERY" },
        BuiltInCommand { name: "research refresh", description: "Re-research existing notes and add what is new", category: "Research", usage: "[KMS] SLUG… | [KMS] --all [--older-than N]" },
        BuiltInCommand { name: "research list",    description: "Show research jobs",                   category: "Research", usage: "" },
        BuiltInCommand { name: "research status",  description: "Where one job has got to",             category: "Research", usage: "ID" },
        BuiltInCommand { name: "research show",    description: "Print what a finished job produced",    category: "Research", usage: "ID" },
        BuiltInCommand { name: "research cancel",  description: "Stop a running job",                   category: "Research", usage: "ID" },
        BuiltInCommand { name: "research wait",    description: "Block until a job finishes",           category: "Research", usage: "ID" },

        // Enterprise
        BuiltInCommand { name: "policy", description: "Active org policy + audit sinks",              category: "Enterprise", usage: "status" },

        // Deploy
        BuiltInCommand { name: "deploy",   description: "Ship .thclaws/ to a remote pod (dev-plan/28)", category: "Deploy", usage: "[--pod URL] [--token T] [--dry-run] [--full] [--no-restart]" },

        // Cloud (dev-plan/34)
        BuiltInCommand { name: "cloud",    description: "thClaws.cloud catalog — list / get / status (dev-plan/34)", category: "Cloud", usage: "list [--mine] | get <slug> | status" },
        BuiltInCommand { name: "publish",  description: "Put a single HTML file on the web at a private URL", category: "Cloud", usage: "<file.html>" },

        // Learn
        BuiltInCommand { name: "quiz",     description: "Generate & play a study quiz from a URL, file, or topic", category: "Learn", usage: "<topic|url|file>" },

        // System
        BuiltInCommand { name: "help",     description: "Show this help",                             category: "System", usage: "" },
        BuiltInCommand { name: "version",  description: "Show version",                               category: "System", usage: "" },
        BuiltInCommand { name: "logs",     description: "Tail the engine log; `panic` for crashes",   category: "System", usage: "[lines] [panic]" },
        BuiltInCommand { name: "cwd",      description: "Show current working directory",             category: "System", usage: "" },
        BuiltInCommand { name: "usage",    description: "Show token usage by provider and model",     category: "System", usage: "" },
        BuiltInCommand { name: "cost",     description: "Show or reset accumulated session cost",     category: "System", usage: "[reset]" },
        BuiltInCommand { name: "doctor",   description: "Diagnostics + agent-dependency preflight (--fix installs missing deps)", category: "System", usage: "[--fix]" },
        BuiltInCommand { name: "config",   description: "Set a config value (session-only)",          category: "System", usage: "key=value" },
        BuiltInCommand { name: "quit",     description: "Exit",                                       category: "System", usage: "" },
    ]
}

/// Format `/system` output for one of the three view modes. Pure
/// (no IO, no state mutation) so both CLI and GUI dispatch share the
/// same renderer.
///
/// `Full` returns the prompt verbatim. `Stats` walks Markdown headers
/// (`#`, `##`, `###`) and reports each section's line + byte count
/// without dumping content. `Grep(pat)` keeps only sections whose body
/// (after the header) contains `pat` (case-insensitive).
pub fn render_system_prompt_view(prompt: &str, mode: &SystemPromptViewMode) -> String {
    match mode {
        SystemPromptViewMode::Full => {
            let bytes = prompt.len();
            let lines = prompt.lines().count();
            format!("=== SYSTEM PROMPT ({lines} lines, {bytes} bytes) ===\n\n{prompt}")
        }
        SystemPromptViewMode::Stats => {
            let mut out = String::new();
            out.push_str(&format!(
                "=== SYSTEM PROMPT STATS ({} lines, {} bytes) ===\n\n",
                prompt.lines().count(),
                prompt.len()
            ));
            // Walk headers, accumulate per-section size.
            let mut current: Option<(String, usize, usize)> = None; // (heading, lines, bytes)
            let flush = |out: &mut String, sec: &(String, usize, usize)| {
                out.push_str(&format!("  {} ({} lines, {} bytes)\n", sec.0, sec.1, sec.2));
            };
            for line in prompt.lines() {
                let is_header =
                    line.trim_start().starts_with('#') && line.trim_start().contains(' ');
                if is_header {
                    if let Some(prev) = &current {
                        flush(&mut out, prev);
                    }
                    current = Some((line.trim().to_string(), 0, 0));
                } else if let Some(sec) = current.as_mut() {
                    sec.1 += 1;
                    sec.2 += line.len() + 1;
                }
            }
            if let Some(prev) = &current {
                flush(&mut out, prev);
            }
            if current.is_none() {
                out.push_str("(no Markdown headers found — prompt has no sectioned structure)\n");
            }
            out
        }
        SystemPromptViewMode::Grep(pat) => {
            let needle = pat.to_ascii_lowercase();
            let mut out = String::new();
            out.push_str(&format!("=== SYSTEM PROMPT GREP '{}' ===\n\n", pat));
            // Group lines by Markdown header. Emit any group whose
            // accumulated text (header + body) contains the pattern.
            let mut current_header: Option<String> = None;
            let mut current_body = String::new();
            let mut hits = 0usize;
            let flush = |out: &mut String, hits: &mut usize, hdr: &Option<String>, body: &str| {
                let hay_text = match hdr {
                    Some(h) => format!("{h}\n{body}"),
                    None => body.to_string(),
                };
                if hay_text.to_ascii_lowercase().contains(&needle) {
                    *hits += 1;
                    if let Some(h) = hdr {
                        out.push_str(&format!("{h}\n"));
                    }
                    out.push_str(body);
                    if !body.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push('\n');
                }
            };
            for line in prompt.lines() {
                let is_header =
                    line.trim_start().starts_with('#') && line.trim_start().contains(' ');
                if is_header {
                    flush(&mut out, &mut hits, &current_header, &current_body);
                    current_header = Some(line.to_string());
                    current_body.clear();
                } else {
                    current_body.push_str(line);
                    current_body.push('\n');
                }
            }
            flush(&mut out, &mut hits, &current_header, &current_body);
            if hits == 0 {
                out.push_str(&format!("(no sections matched '{pat}')\n"));
            } else {
                out.push_str(&format!("\n=== {hits} section(s) matched '{pat}' ===\n"));
            }
            out
        }
    }
}

/// Truncate a string for one-line REPL display, with character-aware
/// boundary so multi-byte (Thai, Japanese) doesn't split mid-grapheme.
fn truncate_for_repl(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Helper for `/schedule pause` and `/schedule resume` — flips the
/// `enabled` flag on a single schedule and persists. Errors on
/// missing id, store load failure, or save failure.
fn toggle_schedule_enabled(id: &str, enabled: bool) -> crate::error::Result<()> {
    let mut store = crate::schedule::ScheduleStore::load()?;
    let entry = store
        .get_mut(id)
        .ok_or_else(|| crate::error::Error::Config(format!("no schedule with id '{id}'")))?;
    entry.enabled = enabled;
    store.save()
}

pub fn render_help() -> &'static str {
    "Shell escape:\n  \
     !<command>        Run <command> in a subshell — sandbox-restricted to \n  \
                       the project directory, non-interactive env vars set \n  \
                       (CI=1, NPM_CONFIG_YES, TERM=dumb, etc.). Output is \n  \
                       displayed but NOT pushed to agent history. Use this \n  \
                       for quick checks between turns (`!git status`, \n  \
                       `!cargo check`). The agent doesn't see the output. \n\n\
     Slash commands:\n  \
     /help             Show this help\n  \
     /quit             Exit\n  \
     /clear            Clear conversation history\n  \
     /history          Print message-history summary\n  \
     /model [NAME]     Show current model, or switch to NAME\n  \
     /models           List models available from the current provider\n  \
     /provider NAME    Switch provider to its default model\n  \
     /providers        List all supported providers + defaults\n  \
     /config key=val   Set a config value (session-only for now)\n  \
     /save             Force-save the current session\n  \
     /load ID|NAME     Load a saved session by id or (renamed) title\n  \
     /resume [ID|NAME] Resume the latest session (or a specific one by id/name)\n  \
     /sessions         List saved sessions\n  \
     /rename [NAME]    Rename the current session (no arg clears the title)\n  \
     /memory           List memory entries\n  \
     /memory read NAME Show a memory entry by name\n  \
     /tools            List the tools actually registered this session\n  \
     /mcp              List active MCP servers and their tools\n  \
     /mcp add [--user] <name> <url> [--header \"K: V\"]\n  \
                       Register a remote (HTTP) MCP server. Writes to\n  \
                       .thclaws/mcp.json (or ~/.config/thclaws/mcp.json\n  \
                       with --user), then connects and registers tools.\n  \
                       --header (repeatable) sets auth headers, e.g.\n  \
                       --header \"X-API-KEY: ${MY_KEY}\" (${VAR} resolves\n  \
                       from the environment at connect time).\n  \
     /mcp add [--user] <name> <command> [args...]\n  \
                       Register a local (stdio) MCP server. Same persist\n  \
                       + spawn flow; first arg is the binary, remaining\n  \
                       tokens are passed as args. Edit mcp.json to add env\n  \
                       vars if the server needs them (LDR, GitHub MCP, ...).\n  \
     /mcp remove [--user] <name>\n  \
                       Remove an MCP server from the config file.\n  \
     /plugins          List installed plugins\n  \
     /plugin install [--user] <url>\n  \
                       Install a plugin bundle (git or .zip URL) with\n  \
                       skills, commands, and MCP servers under one manifest.\n  \
     /plugin remove [--user] <name>\n  \
                       Uninstall a plugin and remove its files.\n  \
     /plugin enable [--user] <name>\n  \
     /plugin disable [--user] <name>\n  \
                       Toggle a plugin on/off without uninstalling it.\n  \
     /plugin show <name>\n  \
                       Show full manifest details for an installed plugin.\n  \
     /tasks            List the agent's Task-tool tasks\n  \
     /todo [clear]     Show the todo scratchpad; clear deletes it\n  \
     /context          Show the current system prompt\n  \
     /thinking BUDGET  Set extended-thinking token budget (0 = off)\n  \
     /cwd              Show current working directory\n  \
     /version          Show version\n  \
     /subagent <name> <prompt>\n  \
     \x20                 Run a named agent def (.thclaws/agents/<name>.md)\n  \
     /subagent new|edit <name>   Create / edit an agent def (GUI)\n  \
     /subagent cancel <id> | list   Cancel / list active agents\n  \
     /subagent install|marketplace|search|info ...\n  \
     \x20                 Install/browse agent defs from the marketplace\n  \
     \x20                 (/agent is a deprecated alias)\n  \
     /team             Attach to team tmux session (or show status)\n  \
     /usage            Show token usage by provider and model\n  \
     /cost             Show accumulated session cost in USD\n  \
     /cost reset       Zero the session cost counter\n  \
     /skill show NAME  Show full description + path for a skill\n  \
     /skill install [--user] <url> [name]\n  \
     \x20                 Install a skill (or bundle) from a git repo or\n  \
     \x20                 a .zip URL into ./.thclaws/skills/ (default) or\n  \
     \x20                 ~/.config/thclaws/skills/ (--user)\n  \
     /skill update [--user] NAME\n  \
     \x20                 Replace an installed skill with the marketplace's copy\n  \
     /kms              List knowledge bases (* = active for this project)\n  \
     /kms new [--user] NAME\n  \
     \x20                 Create a new KMS under ./.thclaws/kms/\n  \
     \x20                 (default) or ~/.config/thclaws/kms/ (--user)\n  \
     /kms use NAME     Attach a KMS to this project's chats\n  \
     /kms off NAME     Detach a KMS\n  \
     /kms show NAME    Print the KMS index.md\n  \
     /kms ingest KMS FILE [as ALIAS] [--force]\n  \
     \x20                 Copy a working-dir file into KMS/pages/ and\n  \
     \x20                 add it to the index. Allowed: .md .markdown\n  \
     \x20                 .txt .rst .log .json\n  \
     /kms merge SRC DST\n  \
     \x20                 Merge pages + sources from SRC into DST.\n  \
     \x20                 On slug collision the incoming file is\n  \
     \x20                 renamed `<slug>-from-<SRC>.md`. SRC is left\n  \
     \x20                 intact — drop it after verifying.\n  \
     /kms drop NAME [--force]\n  \
     \x20                 Delete a KMS from disk. Dry-run by default;\n  \
     \x20                 prints the would-be-deleted counts. Pass\n  \
     \x20                 --force to actually remove the directory.\n  \
     /kms link [NAME] [--apply] [--llm] [--min-len N]\n  \
     \x20                 Insert [[slug]] wikilinks at the first\n  \
     \x20                 literal mention of every page's title /\n  \
     \x20                 aliases / slug inside other pages. Dry-run\n  \
     \x20                 by default. No NAME → iterates active KMSes.\n  \
     \x20                 --llm switches to a semantic per-page LLM\n  \
     \x20                 pass (synonyms + related concepts; slower\n  \
     \x20                 + costs tokens, still dry-run by default).\n  \
     /kms export-okf NAME [OUT]\n  \
     \x20                 Export a KMS as an Open Knowledge Format\n  \
     \x20                 (OKF v0.1) bundle to ./NAME-okf/ (or OUT).\n  \
     /kms import-okf BUNDLE NAME [--project]\n  \
     \x20                 Create a new KMS from an OKF bundle dir.\n  \
     \x20                 Defaults to ~/.config/thclaws/kms/ (--project\n  \
     \x20                 for ./.thclaws/kms/).\n  \
     /schedule         List scheduled jobs (use `thclaws schedule add` from\n  \
     \x20                 the shell to create one — multi-line prompts don't\n  \
     \x20                 fit a REPL line)\n  \
     /schedule show ID    Print one schedule as JSON\n  \
     /schedule run ID     Fire a schedule once, synchronously\n  \
     /schedule status     Daemon status + recent fires\n  \
     /schedule pause ID   Disable without removing\n  \
     /schedule resume ID  Re-enable a paused schedule\n  \
     /schedule rm ID      Remove a schedule from the store\n  \
     /schedule install    Install scheduler daemon (launchd / systemd-user)\n  \
     /schedule uninstall  Stop daemon + remove supervisor entry\n  \
     /agent NAME PROMPT   Spawn background subagent (GUI-only).\n  \
     \x20                   Runs concurrently with main, doesn't touch\n  \
     \x20                   main's history. Result lands as a side bubble.\n  \
     /agents              List active background agents (id, name, elapsed)\n  \
     /agent cancel ID     Cancel a running background agent by id\n  \
     /dream [FOCUS]       Consolidate KMS by mining recent sessions (GUI-only)\n  \
     \x20                   Built-in side-channel agent. Optional FOCUS biases\n  \
     \x20                   the consolidation toward a topic (e.g. /dream auth).\n  \
     /translate [--language=<code>] PROMPT\n  \
     \x20                   Alias for /agent translator PROMPT (GUI-only).\n  \
     \x20                   Runs the built-in translator subagent in the\n  \
     \x20                   background. --language=<code> (ISO 639-1, e.g. th)\n  \
     \x20                   pins the target language. Override its model via\n  \
     \x20                   settings.json `translator_subagent_model`.\n  \
     /summarize [--language=<code>] PROMPT\n  \
     \x20                   Alias for /agent summarizer PROMPT (GUI-only).\n  \
     \x20                   Runs the built-in summarizer subagent in the\n  \
     \x20                   background. --language=<code> (ISO 639-1) sets the\n  \
     \x20                   summary's output language.\n  \
     /extract PROMPT      Alias for /agent content-extractor PROMPT (GUI-only).\n  \
     \x20                   Clips a URL / file / pasted page into clean markdown\n  \
     \x20                   with images downloaded local. Runs isolated (keeps the\n  \
     \x20                   raw page out of your context); fan out for batch.\n  \
     /index [--language=<code>] FOLDER\n  \
     \x20                   Alias for /agent folder-indexer FOLDER (GUI-only).\n  \
     \x20                   Writes FOLDER/index.md — one row per file with a\n  \
     \x20                   description read from its content. Incremental:\n  \
     \x20                   only files whose bytes changed are re-read\n  \
     \x20                   (fingerprints cached in FOLDER/.thclaws-index.json).\n  \
     /cloud status        Show the configured catalog URL + whether a\n  \
     \x20                   CLI token is stored.\n  \
     /cloud doctor        Diagnose sign-in: where the token is stored,\n  \
     \x20                   whether the cloud answers, which account.\n  \
     /cloud list [--mine] Browse thClaws.cloud catalog (dev-plan/34).\n  \
     /cloud get <slug>    Install or update an agent into the current\n  \
     \x20                   folder. Empty folder → fresh install.\n  \
     \x20                   Matching UUID → safe update. Mismatched\n  \
     \x20                   UUID or no agent block → abort.\n  \
     /cloud publish       Tar the current folder + upload to the catalog\n  \
     \x20                   as a new version.\n  \
     /cloud unbind        Detach the folder's agent uuid — lets you\n  \
     \x20                   /cloud get a DIFFERENT agent here, or\n  \
     \x20                   /cloud publish it as a new (forked) entry.\n  \
     /cloud revision      Show the sync revision this folder and its\n  \
     \x20                   hosted workspace are each on. Read-only —\n  \
     \x20                   never wakes a paused workspace.\n  \
     \x20                   (Configure URL + token via Settings →\n  \
     \x20                   thClaws.cloud; mint tokens at /dashboard.)\n\n  \
     ! <command>       Run a shell command directly (e.g. ! git status)"
}

/// Resolve `(api_key, chat-completions URL)` for an OpenAI-compatible
/// provider: the thClaws Gateway overlay when enabled for this kind
/// (gateway access key + `<gateway>/<segment>/chat/completions`),
/// otherwise the env-overridable native upstream. Every cloud-routable
/// compat provider (DashScope, ZAi, DeepSeek, …) MUST build through
/// this — a `provider_segment` entry alone doesn't route anything.
fn compat_endpoint(
    config: &AppConfig,
    kind: ProviderKind,
    base_env: &str,
    default_base: &str,
    api_key: String,
) -> (String, String) {
    if let Some(o) = crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind) {
        return (o.access_key, format!("{}/chat/completions", o.base_url));
    }
    let base = std::env::var(base_env).unwrap_or_else(|_| default_base.to_string());
    let url = if base.ends_with("/chat/completions") {
        base
    } else {
        format!("{}/chat/completions", base.trim_end_matches('/'))
    };
    (api_key, url)
}

/// Build a Provider for the current `config.model`. Picks the impl based on the
/// model prefix. Anthropic / OpenAI / Gemini read an env var for auth;
/// Ollama uses a local endpoint with no auth (base URL overridable via
/// `OLLAMA_BASE_URL`).
pub fn build_provider(config: &AppConfig) -> Result<Arc<dyn Provider>> {
    crate::cloudgate::set_local_models(&config.local_models);
    crate::cloudgate::set_ask_always(config.closed_ask_always);
    build_provider_ungated(config).map(crate::cloudgate::wrap)
}

fn build_provider_ungated(config: &AppConfig) -> Result<Arc<dyn Provider>> {
    let kind = config.detect_provider_kind()?;

    // Shared-agent mode (dev-plan/41) is gateway-only: reject any provider
    // that has no gateway route, so a member can't `/model` onto a native,
    // un-metered backend (ollama/lmstudio/…) on a company-billed agent.
    // Gateway-routable providers still get the overlay further down.
    if crate::shared::is_active()
        && crate::providers::thclaws_gateway::provider_name_for_config(kind).is_none()
    {
        return Err(crate::error::Error::Config(format!(
            "shared agents are gateway-only — '{}' has no gateway route",
            config.model
        )));
    }

    // Gateway-locked install (THCLAWS_GATEWAY_PROVIDERS set): the same rule,
    // keyed on the providers that install's gateway actually routes — so
    // `/model` cannot reach the Agent SDK, a local runtime or any upstream
    // the gateway does not serve. Keyed on the per-model overlay, not just
    // `for_kind`: an unpriced model has no overlay and would otherwise fall
    // through to the branches below on a local key, off the gateway.
    if crate::shared::gateway_providers_locked()
        && crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind).is_none()
    {
        return Err(crate::error::Error::Config(format!(
            "'{}' is not available on this deployment — only its gateway's models can be used",
            config.model
        )));
    }

    // Org policy gateway (EE Phase 3): when policies.gateway.enabled and
    // this provider should route through the gateway, replace the entire
    // provider with an OpenAI-compatible client pointing at the gateway
    // URL. The gateway (LiteLLM, Portkey, etc.) handles upstream routing
    // based on the model id and applies its own auth. User's per-provider
    // API keys are deliberately ignored — gateway owns credentials.
    if crate::providers::gateway::should_route(kind) {
        if let Some(url) = crate::providers::gateway::gateway_url() {
            let chat_url = if url.ends_with("/chat/completions") {
                url
            } else {
                format!("{}/chat/completions", url.trim_end_matches('/'))
            };
            // The gateway's auth header replaces normal Bearer-with-key.
            // Empty string is fine — OpenAIProvider always sends some
            // Authorization, and gateways without auth ignore it.
            let auth = crate::providers::gateway::resolve_auth_header().unwrap_or_default();
            return Ok(Arc::new(
                OpenAIProvider::new(auth)
                    .with_base_url(chat_url)
                    .with_gateway_correlation(),
            ));
        }
    }

    // Auth-less providers build directly.
    match kind {
        ProviderKind::AgentSdk => {
            let bin = crate::providers::agent_sdk::claude_bin();
            // SDK MCP bridge: Claude Code's built-in tools are
            // disabled (via --tools "") and thClaws's tool
            // registry is exposed over the in-process SDK MCP
            // channel. The model sees `mcp__thclaws__KmsWrite`,
            // `mcp__thclaws__Bash`, … instead of Claude Code's
            // Write/Bash/etc. Solves the long-standing UX gap
            // where KMS / Memory tools were unreachable on agent/*.
            let mut bridge =
                crate::providers::agent_sdk::AgentSdkProvider::default_bridge_registry();
            // The bridge is a second, independent registry — the
            // operator's --allowed-tools / --disallowed-tools were
            // applied to the agent's registry only, so under agent/* a
            // run restricted to `Read` still advertised Bash, Write and
            // Edit over the bridge and the model could call them. Apply
            // the same lists here.
            for name in bridge
                .names()
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
            {
                if !tool_passes_filters(
                    &name,
                    config.allowed_tools.as_deref(),
                    config.disallowed_tools.as_deref(),
                ) {
                    bridge.remove(&name);
                }
            }
            return Ok(Arc::new(
                crate::providers::agent_sdk::AgentSdkProvider::new()
                    .with_bin(bin)
                    .with_tools(Arc::new(bridge)),
            ));
        }
        ProviderKind::Ollama => {
            let base = std::env::var("OLLAMA_BASE_URL")
                .unwrap_or_else(|_| crate::providers::ollama::DEFAULT_BASE_URL.to_string());
            return Ok(Arc::new(OllamaProvider::new().with_base_url(base)));
        }
        ProviderKind::OllamaAnthropic => {
            // Ollama's Anthropic-compatible endpoint at /v1/messages.
            // Uses the Anthropic wire format but with "ollama" as the auth token.
            // No prompt caching, no extended thinking — Ollama doesn't support them.
            let base = std::env::var("OLLAMA_BASE_URL")
                .unwrap_or_else(|_| crate::providers::ollama::DEFAULT_BASE_URL.to_string());
            let url = format!("{}/v1/messages", base.trim_end_matches('/'));
            return Ok(Arc::new(
                AnthropicProvider::new("ollama").with_base_url(url),
            ));
        }
        ProviderKind::LMStudio => {
            // LMStudio is OpenAI-compatible at /v1 with no auth. Default
            // base http://localhost:1234/v1; user-configurable via the
            // Settings UI or LMSTUDIO_BASE_URL env. Pass a dummy bearer
            // token — LMStudio ignores Authorization but the OpenAI
            // client always sends one.
            let base = std::env::var("LMSTUDIO_BASE_URL")
                .unwrap_or_else(|_| "http://localhost:1234/v1".to_string());
            let url = if base.ends_with("/chat/completions") {
                base
            } else {
                format!("{}/chat/completions", base.trim_end_matches('/'))
            };
            return Ok(Arc::new(
                OpenAIProvider::new("lm-studio".to_string())
                    .with_base_url(url)
                    .with_strip_model_prefix("lmstudio/"),
            ));
        }
        ProviderKind::VLlm | ProviderKind::LlamaCpp => {
            // Self-hosted OpenAI-compatible servers. Auth is off by default
            // (vLLM only checks a key when launched with --api-key), so send
            // a placeholder — the OpenAI client always emits an
            // Authorization header and both servers ignore it when unset.
            // Honors the per-kind base-URL env, then the Settings-editable
            // default.
            let (env_var, fallback, prefix) = match kind {
                ProviderKind::VLlm => ("VLLM_BASE_URL", "http://localhost:8000/v1", "vllm/"),
                _ => ("LLAMACPP_BASE_URL", "http://localhost:8080/v1", "llamacpp/"),
            };
            let base = std::env::var(env_var).unwrap_or_else(|_| fallback.to_string());
            let url = if base.ends_with("/chat/completions") {
                base
            } else {
                format!("{}/chat/completions", base.trim_end_matches('/'))
            };
            return Ok(Arc::new(
                OpenAIProvider::new("local-no-auth".to_string())
                    .with_base_url(url)
                    .with_strip_model_prefix(prefix),
            ));
        }
        ProviderKind::LiteLlm => {
            // Self-hosted LiteLLM proxy — OpenAI-compatible at /v1, default
            // port 4000. Auth is optional: only a proxy started with a
            // `master_key` (or issuing virtual keys) checks the bearer, so a
            // missing LITELLM_API_KEY falls back to a placeholder instead of
            // failing the build like a cloud provider would.
            let base = std::env::var("LITELLM_BASE_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "http://localhost:4000/v1".to_string());
            let url = if base.ends_with("/chat/completions") {
                base
            } else {
                format!("{}/chat/completions", base.trim_end_matches('/'))
            };
            let key = config
                .api_key_from_env()
                .unwrap_or_else(|| "local-no-auth".to_string());
            // On an EE Pack box the gateway sits in front of LiteLLM and
            // meters it; without this the overlay is computed and ignored.
            let (key, url) =
                match crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind) {
                    Some(o) => (o.access_key, format!("{}/chat/completions", o.base_url)),
                    None => (key, url),
                };
            return Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("litellm/"),
            ));
        }
        ProviderKind::ChatGptCodex => {
            // ChatGPT-subscription Codex auth: read CodexAuth from
            // ~/.config/thclaws/auth/default.json, falling back to legacy
            // ~/.config/thclaws/auth.json, falling back to importing
            // ~/.codex/auth.json (the Codex CLI's own auth file). No env
            // var fallback — if the user hasn't run `codex login` yet,
            // we error with a clear hint.
            let profile = "default";
            let auth = crate::codex_auth_store::resolve_for_profile(profile)?.ok_or_else(|| {
                Error::Config(
                    "no ChatGPT/Codex auth found — run `codex login` (Codex CLI) \
                         to create ~/.codex/auth.json, or save your own \
                         ~/.config/thclaws/auth/default.json"
                        .to_string(),
                )
            })?;
            // The base URL is fixed — chatgpt.com/backend-api/codex/responses
            // is undocumented and locked to match themion's known-good
            // wire shape. Token refresh isn't implemented yet (v1 patch);
            // if the access_token expires, the user re-runs `codex login`.
            return Ok(Arc::new(
                crate::providers::openai_responses::OpenAIResponsesProvider::new(
                    auth.access_token.clone(),
                )
                .with_base_url("https://chatgpt.com/backend-api/codex/responses")
                .with_chatgpt_account_id(auth.account_id.clone()),
            ));
        }
        _ => {}
    }

    let api_key = match config.api_key_from_env() {
        Some(k) => k,
        // Gateway overlay active for this provider: the gateway holds
        // the real upstream credential and the native key is never
        // sent, so its absence must not block the build. Hosted
        // runners provisioned before the placeholder-env expansion
        // (pre-v0.45.8) carry no per-provider placeholders at all —
        // without this carve-out every compat provider on them dies
        // here with "no API key" before the overlay is consulted.
        None if crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind)
            .is_some() =>
        {
            String::from("gateway-placeholder")
        }
        // OpenAI-compatible endpoints are commonly local runtimes (vLLM /
        // llama.cpp / SGLang / Atlas) with no auth. The OpenAI client always
        // sends *some* Authorization header, so a placeholder is harmless —
        // never block a local compat endpoint on a missing key.
        None if matches!(kind, ProviderKind::OpenAICompat) => String::from("local-no-auth"),
        None => {
            let envar = kind.api_key_env().unwrap_or("<none>");
            return Err(Error::Config(format!(
                "no API key found for provider '{}' — set {envar}",
                kind.name()
            )));
        }
    };
    match kind {
        ProviderKind::OpenRouter => {
            // OpenAI-compatible; models use openrouter/<vendor>/<model> form
            // (e.g. openrouter/anthropic/claude-sonnet-4-6). Strip the
            // "openrouter/" prefix before forwarding to the upstream API.
            let overlay =
                crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind);
            let (key, base) = match overlay {
                Some(o) => (
                    o.access_key,
                    format!("{}/api/v1/chat/completions", o.base_url),
                ),
                None => (
                    api_key,
                    "https://openrouter.ai/api/v1/chat/completions".to_string(),
                ),
            };
            let mut provider = OpenAIProvider::new(key)
                .with_base_url(base)
                .with_strip_model_prefix("openrouter/");
            // `openrouter/fusion+` is a thClaws pseudo-model: call the
            // configured outer model with the `openrouter:fusion` tool
            // attached so the user's panel / judge / limits take effect.
            if config.model == crate::config::FUSION_PLUS_MODEL {
                let f = &config.openrouter_fusion;
                provider = provider
                    .with_model_override(f.outer_model.clone())
                    .with_injected_tool(f.tool_json());
                if let Some(tc) = f.tool_choice_value() {
                    provider = provider.with_tool_choice(tc);
                }
            }
            Ok(Arc::new(provider))
        }
        ProviderKind::AtlasCloud => {
            // Atlas Cloud exposes an OpenAI-compatible LLM API. Model ids
            // use the `atlascloud/<id>` routing prefix locally, stripped
            // before the upstream request so Atlas sees ids such as
            // `qwen/qwen3.5-flash` or `deepseek-ai/deepseek-v4-pro`.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "ATLASCLOUD_BASE_URL",
                "https://api.atlascloud.ai/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("atlascloud/"),
            ))
        }
        ProviderKind::Unifically => {
            // Unifically exposes an OpenAI-compatible API for its text models.
            // Ids use the `unifically/<id>` routing prefix locally, stripped
            // before the upstream request.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "UNIFICALLY_BASE_URL",
                "https://api.unifically.com/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("unifically/"),
            ))
        }
        ProviderKind::Requesty => {
            // Requesty is an OpenAI-compatible router. Ids use the
            // `requesty/<id>` routing prefix locally, stripped before the
            // upstream request so Requesty sees `openai/gpt-4o-mini` or a
            // managed policy id such as `claude-sonnet-4-6`.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "REQUESTY_BASE_URL",
                "https://router.requesty.ai/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("requesty/"),
            ))
        }
        ProviderKind::MetaAi => {
            // Meta AI (api.meta.ai) — OpenAI-compatible chat/completions.
            // BYOK only: there is no gateway segment for it, so a hosted
            // workspace without META_API_KEY simply cannot reach it.
            //
            // muse-spark reasons before answering and bills that to the same
            // budget as the reply — "2+2" spends ~257 reasoning tokens for an
            // 11-token answer. Too small a max_tokens returns HTTP 200 with
            // empty content and finish_reason=length, which reads like a
            // broken provider rather than an exhausted budget.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "META_BASE_URL",
                "https://api.meta.ai/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("meta/"),
            ))
        }
        ProviderKind::NineRouter => {
            // 9router (github.com/decolua/9router) — self-hosted OpenAI-
            // compatible router/gateway (default localhost:20128). Model ids
            // use the `9router/<alias>/<model>` routing prefix locally; the
            // `9router/` prefix is stripped before the request so 9router sees
            // `<alias>/<model>` (e.g. `kr/claude-sonnet-4.5`), which its model
            // resolver splits on the first `/`. BYOK — the user runs the
            // instance and supplies NINEROUTER_API_KEY.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "NINEROUTER_BASE_URL",
                "http://localhost:20128/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("9router/"),
            ))
        }
        ProviderKind::TokenRouter => {
            // TokenRouter (tokenrouter.com) — OpenAI-compatible unified
            // gateway to 300+ models. Models use the
            // `tokenrouter/<vendor>/<model>` form; the prefix is stripped
            // before the request reaches the upstream. Override the base
            // via TOKENROUTER_BASE_URL.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "TOKENROUTER_BASE_URL",
                "https://api.tokenrouter.com/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("tokenrouter/"),
            ))
        }
        ProviderKind::Anthropic => {
            let overlay =
                crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind);
            let provider = match overlay {
                // Gateway preserves Anthropic's `/v1/messages` path; the
                // gateway injects the real x-api-key + anthropic-version
                // upstream. Desktop keeps its native `x-api-key: …`
                // header — gateway recognises that scheme as the
                // access-key carrier.
                Some(o) => AnthropicProvider::new(o.access_key)
                    .with_base_url(format!("{}/v1/messages", o.base_url)),
                None => AnthropicProvider::new(api_key),
            };
            Ok(Arc::new(provider))
        }
        ProviderKind::OpenAI => {
            let overlay =
                crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind);
            let provider = match overlay {
                Some(o) => OpenAIProvider::new(o.access_key)
                    .with_base_url(format!("{}/v1/chat/completions", o.base_url)),
                None => OpenAIProvider::new(api_key),
            };
            Ok(Arc::new(provider))
        }
        ProviderKind::OpenAIResponses => Ok(Arc::new(
            crate::providers::openai_responses::OpenAIResponsesProvider::new(api_key),
        )),
        ProviderKind::Gemini => {
            let overlay =
                crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind);
            let provider = match overlay {
                Some(o) => GeminiProvider::new(o.access_key).with_base_url(o.base_url),
                None => GeminiProvider::new(api_key),
            };
            Ok(Arc::new(provider))
        }
        ProviderKind::DashScope => {
            // Mainland Alibaba DashScope (`dashscope.aliyuncs.com`).
            // Catalogue rows are stored with a `dashscope/` routing
            // prefix (e.g. `dashscope/qwen-max`, `dashscope/deepseek-v3.2`)
            // so heterogeneous Alibaba-hosted families (qwen, deepseek,
            // glm, kimi, …) all route through one provider regardless of
            // whether the bare id would have been disambiguating. The
            // prefix is stripped here before the request reaches the
            // OpenAI-compat upstream so it sees the bare id it expects.
            // Bare `qwen-*` ids (legacy settings) flow through unchanged.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "DASHSCOPE_BASE_URL",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("dashscope/"),
            ))
        }
        ProviderKind::QwenCloud => {
            // Singapore-region DashScope (`dashscope-intl.aliyuncs.com`).
            // Identical wire protocol to mainland DashScope — same
            // OpenAI-compatible /chat/completions shape. Models use the
            // short `qc/` prefix in our catalogue; the prefix is
            // stripped before the request reaches Alibaba's upstream
            // so it sees the bare `qwen-*` id it expects.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "QWENCLOUD_BASE_URL",
                "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("qc/"),
            ))
        }
        ProviderKind::Sis => {
            // Alibaba Model Studio workspace endpoint. Identical
            // OpenAI-compatible wire to DashScope; models carry a `sis/`
            // prefix in our catalogue, stripped before the request so
            // the upstream sees the bare id.
            //
            // No default base URL, deliberately: the host embeds a
            // workspace id (`ws-<id>.<region>.maas.aliyuncs.com`), so
            // it is per-account. Falling back to a shared default would
            // point one customer's traffic at another's workspace —
            // refuse instead, the way AzureAIFoundry does for the same
            // reason.
            // Gateway first, when one is configured: the hosted path meters
            // this provider like every other, and the gateway holds the key
            // and the workspace URL so neither has to exist on the runner.
            // Without this arm the overlay is computed and then ignored —
            // the request goes straight to the upstream and NOTHING is
            // metered, which is exactly the failure the three-layer rule
            // warns about.
            let (api_key, url) =
                match crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind) {
                    Some(o) => (o.access_key, format!("{}/chat/completions", o.base_url)),
                    None => {
                        let base = std::env::var("SIS_BASE_URL")
                            .ok()
                            .map(|u| u.trim().to_string())
                            .filter(|u| !u.is_empty())
                            .ok_or_else(|| {
                                Error::Config(
                                    "SIS_BASE_URL not set — a SIS endpoint is workspace-specific \
                                 (https://ws-<id>.<region>.maas.aliyuncs.com/compatible-mode/v1). \
                                 Add it in Settings or export the env var."
                                        .into(),
                                )
                            })?;
                        // Same shape `compat_endpoint` produces, minus its
                        // default: accept a base or an already-complete endpoint.
                        let url = if base.ends_with("/chat/completions") {
                            base
                        } else {
                            format!("{}/chat/completions", base.trim_end_matches('/'))
                        };
                        (api_key, url)
                    }
                };
            Ok(Arc::new(
                OpenAIProvider::new(api_key)
                    .with_base_url(url)
                    .with_strip_model_prefix("sis/"),
            ))
        }
        ProviderKind::ZAi => {
            // Z.ai GLM Coding Plan endpoint. Models use `zai/<id>` form
            // (e.g. zai/glm-4.6). Strip the prefix before forwarding to
            // the OpenAI-compatible upstream. Power users with the
            // general BigModel SKU (https://open.bigmodel.cn/api/paas/v4)
            // can override via ZAI_BASE_URL.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "ZAI_BASE_URL",
                "https://api.z.ai/api/coding/paas/v4",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("zai/"),
            ))
        }
        ProviderKind::Moonshot => {
            // Moonshot AI (Kimi family). OpenAI-compatible /chat/completions.
            // Models use `moonshot/<id>` form (e.g. moonshot/kimi-k2.6);
            // strip the prefix before forwarding to the upstream. Defaults
            // to the international endpoint; mainland users override to
            // https://api.moonshot.cn/v1 via MOONSHOT_BASE_URL.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "MOONSHOT_BASE_URL",
                "https://api.moonshot.ai/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("moonshot/"),
            ))
        }
        ProviderKind::SisHub => {
            // SIS Hub Gateway — OpenAI-compatible, one URL for every
            // customer; SIS_HUB_BASE_URL overrides it (e.g. a test gateway).
            let (key, url) = compat_endpoint(
                config,
                kind,
                "SIS_HUB_BASE_URL",
                "https://gateway.sisthai.com/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("sis-hub/"),
            ))
        }
        ProviderKind::XAi => {
            // xAI (Grok). OpenAI-compatible /chat/completions at
            // api.x.ai/v1. Canonical ids use `xai/<id>` form
            // (e.g. xai/grok-4.3); strip the prefix before forwarding.
            // Bare `grok-*` ids have no prefix and pass through as-is.
            // Override the base via XAI_BASE_URL.
            let (key, url) =
                compat_endpoint(config, kind, "XAI_BASE_URL", "https://api.x.ai/v1", api_key);
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("xai/"),
            ))
        }
        ProviderKind::Groq => {
            // Groq (LPU cloud). OpenAI-compatible /chat/completions at
            // api.groq.com/openai/v1. Models use `groq/<id>` form
            // (e.g. groq/llama-3.3-70b-versatile); strip the prefix
            // before forwarding. Override the base via GROQ_BASE_URL.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "GROQ_BASE_URL",
                "https://api.groq.com/openai/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("groq/"),
            ))
        }
        ProviderKind::AzureAIFoundry => {
            let endpoint = std::env::var("AZURE_AI_FOUNDRY_ENDPOINT").map_err(|_| {
                Error::Config(
                    "AZURE_AI_FOUNDRY_ENDPOINT not set — add it in Settings or export the env var"
                        .into(),
                )
            })?;
            let base = endpoint.trim_end_matches('/');
            // Foundry exposes two distinct surfaces:
            //   /anthropic/v1/messages         → Claude deployments
            //   /openai/v1/chat/completions    → GPT and OpenAI-protocol deployments
            // Pick by inspecting the model id after stripping the
            // `azure/` prefix — keeps a single user-facing provider
            // prefix while routing each call to the right protocol.
            let azure_model = config
                .model
                .strip_prefix("azure/")
                .unwrap_or(&config.model)
                .to_lowercase();
            if azure_model.contains("claude") {
                let messages_url = format!("{base}/anthropic/v1/messages");
                Ok(Arc::new(
                    AnthropicProvider::new(api_key).with_base_url(messages_url),
                ))
            } else {
                let chat_url = format!("{base}/openai/v1/chat/completions");
                Ok(Arc::new(
                    OpenAIProvider::new(api_key)
                        .with_base_url(chat_url)
                        .with_strip_model_prefix("azure/"),
                ))
            }
        }
        ProviderKind::OpenAICompat => {
            // Generic OpenAI-compatible endpoint (SML Gateway, LiteLLM,
            // Portkey, Helicone, vLLM, internal corporate proxies, etc.).
            // Models use `oai/<id>` form (e.g. oai/gpt-4o-mini); the
            // "oai/" prefix is stripped before the request reaches the
            // upstream. Auth is `Bearer $OPENAI_COMPAT_API_KEY`.
            let base = std::env::var("OPENAI_COMPAT_BASE_URL")
                .unwrap_or_else(|_| "http://localhost:8000/v1".to_string());
            let url = if base.ends_with("/chat/completions") {
                base
            } else {
                format!("{}/chat/completions", base.trim_end_matches('/'))
            };
            Ok(Arc::new(
                OpenAIProvider::new(api_key)
                    .with_base_url(url)
                    .with_strip_model_prefix("oai/"),
            ))
        }
        ProviderKind::DeepSeek => {
            // DeepSeek's hosted endpoint is OpenAI-compatible. Model IDs
            // (deepseek-chat, deepseek-reasoner) are bare — no prefix to
            // strip. Override via DEEPSEEK_BASE_URL for proxies / self-
            // hosted deployments.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "DEEPSEEK_BASE_URL",
                "https://api.deepseek.com/v1",
                api_key,
            );
            Ok(Arc::new(OpenAIProvider::new(key).with_base_url(url)))
        }
        ProviderKind::ThaiLLM => {
            // NSTDA / สวทช Thai LLM aggregator (thaillm.or.th). OpenAI-
            // compatible endpoint hosting OpenThaiGPT, Typhoon-S,
            // Pathumma, and THaLLE. Models use the `thaillm/<id>` form;
            // the prefix is stripped before the request reaches the
            // upstream. Override via THAILLM_BASE_URL for testing.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "THAILLM_BASE_URL",
                "http://thaillm.or.th/api/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("thaillm/"),
            ))
        }
        ProviderKind::Minimax => {
            // MiniMax (minimax.io) — Chinese AI lab. OpenAI-compatible
            // endpoint at api.minimax.io/v1 (international). Models use
            // the `minimax/<id>` form (e.g. `minimax/MiniMax-M2`); the
            // prefix is stripped before the request reaches the
            // upstream. Override via MINIMAX_BASE_URL for the China
            // endpoint (api.minimax.chat) or self-hosted proxies.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "MINIMAX_BASE_URL",
                "https://api.minimax.io/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("minimax/"),
            ))
        }
        ProviderKind::Nvidia => {
            // NVIDIA NIM — OpenAI-compatible hosted inference at
            // integrate.api.nvidia.com. The `/v1/models` endpoint serves
            // many vendor namespaces (`nvidia/…`, `meta/…`, `google/…`,
            // `mistralai/…`); we store every entry under a uniform
            // `nvidia/` routing prefix so `from_model_id` auto-routes the
            // whole NIM catalog with one rule. Strip the prefix before
            // hitting the upstream so NVIDIA-owned models stored as
            // `nvidia/nvidia/<name>` reach the API as `nvidia/<name>`,
            // and third-party-owned models like `nvidia/meta/<name>` go
            // out as `meta/<name>`. Override via NVIDIA_BASE_URL for
            // on-prem NIM deployments.
            let (key, url) = compat_endpoint(
                config,
                kind,
                "NVIDIA_BASE_URL",
                "https://integrate.api.nvidia.com/v1",
                api_key,
            );
            Ok(Arc::new(
                OpenAIProvider::new(key)
                    .with_base_url(url)
                    .with_strip_model_prefix("nvidia/"),
            ))
        }
        ProviderKind::OpenCodeGo => {
            // OpenCodeGo (opencode.ai) — multi-format hosted gateway.
            // Routes to the correct endpoint based on model id:
            // OpenAI-compatible (/chat/completions), Anthropic-compatible
            // (/messages), or Alibaba-compatible (/chat/completions).
            // Models use the `opencode-go/<id>` prefix. The base URL can
            // be overridden via OPENCODE_GO_BASE_URL for self-hosted proxies.
            // Gateway overlay swaps base + key; the provider appends its
            // own per-protocol path, which the gateway forwards verbatim.
            let overlay =
                crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind);
            let (key, base) = match overlay {
                Some(o) => (o.access_key, o.base_url),
                None => (
                    api_key,
                    std::env::var("OPENCODE_GO_BASE_URL")
                        .unwrap_or_else(|_| "https://opencode.ai/zen/go/v1".to_string()),
                ),
            };
            Ok(Arc::new(OpencodeGoProvider::new(key).with_base_url(base)))
        }

        ProviderKind::Ollama
        | ProviderKind::OllamaAnthropic
        | ProviderKind::LMStudio
        | ProviderKind::VLlm
        | ProviderKind::LlamaCpp
        | ProviderKind::LiteLlm
        | ProviderKind::AgentSdk
        | ProviderKind::ChatGptCodex => {
            unreachable!("handled above")
        }
        ProviderKind::OllamaCloud => {
            let overlay =
                crate::providers::thclaws_gateway::gateway_overlay_for_model(config, kind);
            let provider = match overlay {
                Some(o) => OllamaCloudProvider::new(o.access_key).with_base_url(o.base_url),
                None => OllamaCloudProvider::new(api_key),
            };
            Ok(Arc::new(provider))
        }
    }
}

/// A no-op provider that errors friendly on every stream attempt.
/// Used at REPL startup when literally no provider has credentials and
/// Ollama isn't running, so the app can still open the Settings modal
/// instead of exiting before the user sees the window.
struct NoProviderPlaceholder;

#[async_trait::async_trait]
impl Provider for NoProviderPlaceholder {
    async fn stream(
        &self,
        _req: crate::providers::StreamRequest,
    ) -> Result<crate::providers::EventStream> {
        Err(Error::Config(
            "No LLM provider configured yet. Open Settings → Provider API keys (the gear icon in the status bar) to paste a key, or start Ollama locally and run `/model ollama/gemma4:26b`.".into()
        ))
    }
}

/// Try [`build_provider`] with the configured model, then fall back to
/// any provider that actually has a working API key. Used at REPL
/// startup so a missing `~/.config/thclaws/.env` (or a since-rotated
/// key) doesn't crash the app — the user ends up on whichever provider
/// is actually configured, with a yellow warning explaining the swap.
///
/// Fallback order is local-only (Ollama variants) and every entry is
/// probed before it's offered — a user with no key and no local runtime
/// gets `None` and an actionable error, not a swap to something that
/// isn't installed. Nothing here is persisted: the swap lives in the
/// caller's in-memory `AppConfig`, so `settings.json` and any `--model`
/// override survive untouched. If *nothing* is available, returns `None`
/// so the caller can start the REPL in a degraded state where the user is
/// prompted to configure a key before the first turn.
pub async fn build_provider_with_fallback(
    config: &mut AppConfig,
) -> (Option<Arc<dyn Provider>>, Option<String>) {
    // 1. Try the configured model.
    if let Ok(p) = build_provider(config) {
        return (Some(p), None);
    }
    let original = config.model.clone();

    // 2. Walk a free-fallback list ONLY. Paid providers are
    //    deliberately excluded: silently swapping a user's
    //    openrouter (or other) configuration to Anthropic when a
    //    transient build failure happens has caused real bill
    //    surprises. Ollama variants always *build* successfully so
    //    we probe the daemon before offering them — otherwise a
    //    user with no key AND no local Ollama gets a noisy
    //    "model not found" loop on the first prompt.
    let fallback_order: &[ProviderKind] = &[
        ProviderKind::Ollama,
        ProviderKind::OllamaAnthropic,
        ProviderKind::OllamaCloud,
    ];
    let ollama_alive = ollama_is_reachable().await;
    for kind in fallback_order {
        let is_ollama = matches!(kind, ProviderKind::Ollama | ProviderKind::OllamaAnthropic);
        if is_ollama && !ollama_alive {
            continue;
        }
        config.model = kind.default_model().to_string();
        if let Ok(p) = build_provider(config) {
            let warning = format!(
                "{} couldn't be built — falling back to local {} (model: {}). Fix the credential or run `/model <provider>/<model>` to switch.",
                ProviderKind::detect(&original)
                    .map(|k| k.name())
                    .unwrap_or("<unknown>"),
                kind.name(),
                config.model
            );
            return (Some(p), Some(warning));
        }
    }

    // 3. Nothing free works — restore the original model so the
    //    user's settings.json is untouched and let the caller
    //    degrade gracefully. No silent swap to a paid provider.
    config.model = original;
    if let Some(hint) = crate::providers::locked_sign_in_hint() {
        let offered: Vec<&str> = crate::providers::locked_offered_providers()
            .iter()
            .map(|k| k.name())
            .collect();
        return (
            None,
            Some(format!(
                "{hint} This deployment offers: {}.",
                offered.join(", ")
            )),
        );
    }
    (None, Some(
        format!(
            "no usable LLM provider for `{}` and no local fallback (Ollama / LMStudio / vLLM / llama.cpp) reachable. Set an API key via Settings → Provider API keys, run `/model <provider>/<model>` to switch, or start a local runtime (see Chapter 2).",
            config.model
        ),
    ))
}

/// Quick HEAD-style probe against Ollama's `/api/version` to decide
/// whether it's worth offering as a startup fallback. 500 ms timeout
/// so we don't hold up a fresh-install launch.
async fn ollama_is_reachable() -> bool {
    let base = std::env::var("OLLAMA_BASE_URL")
        .unwrap_or_else(|_| crate::providers::ollama::DEFAULT_BASE_URL.to_string());
    let url = format!("{}/api/version", base.trim_end_matches('/'));
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(500))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    matches!(client.get(&url).send().await, Ok(r) if r.status().is_success())
}

/// Save model to project-level `.thclaws/settings.json`.
/// Book one REPL turn's usage — the per-model tracker, the ledger, the
/// session's cost, and the session's side calls (subagents, compaction, …)
/// since the last footer — and return its `[tokens: …]` line. `stopped`
/// marks a turn that ended without `Done`.
fn book_repl_turn(
    config: &AppConfig,
    session: &mut Session,
    session_cost_usd: &mut f64,
    session_cost_for: &mut String,
    usage: &crate::providers::Usage,
    elapsed: std::time::Duration,
    stopped: Option<&str>,
) -> String {
    let provider_name = config.detect_provider().unwrap_or("unknown");
    let tracker = crate::usage::UsageTracker::new(crate::usage::UsageTracker::default_path());
    tracker.record(provider_name, &config.model, usage);
    if let Ok(cwd) = std::env::current_dir() {
        crate::usage::append_usage_ledger(&cwd, "main", provider_name, &config.model, usage);
    }
    let side = crate::usage::take_side_usage(&session.id);
    if let Some(side) = &side {
        side.record(&tracker);
    }
    if *session_cost_for != session.id {
        *session_cost_usd = session.cost_usd();
        *session_cost_for = session.id.clone();
    }
    // Cost: unknown / tier-billed models price as None — no cost suffix.
    let turn_cost = crate::model_catalogue::EffectiveCatalogue::load()
        .compute_cost_usd(
            &config.model,
            &crate::model_catalogue::TokenUsage::from_usage(usage),
        )
        .unwrap_or(0.0)
        + side.as_ref().map_or(0.0, |s| s.cost_usd);
    *session_cost_usd += turn_cost;
    let cost_str = if *session_cost_usd > 0.0 {
        format!(" · ${:.4} session", *session_cost_usd)
    } else {
        String::new()
    };
    let line = format!(
        "[tokens: {}{} · {}{}{}]",
        usage.tokens_note(),
        side.as_ref().map(|s| s.footer_note()).unwrap_or_default(),
        format_duration(elapsed),
        stopped.map(|s| format!(" · {s}")).unwrap_or_default(),
        cost_str
    );
    session.turn_usage.push(crate::session::TurnUsage {
        after: session.messages.len(),
        text: line.clone(),
        cost_usd: turn_cost,
    });
    line
}

/// Format a turn duration for the `[tokens: ... · 3.2s]` line.
/// Short durations render in ms, sub-minute in seconds with one decimal,
/// longer runs as `1m 23s`.
fn format_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        let secs = d.as_secs();
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

fn save_project_model(model: &str) {
    let mut project = ProjectConfig::load().unwrap_or_default();
    project.set_model(model);
    if let Err(e) = project.save() {
        eprintln!("{COLOR_YELLOW}warning: could not save settings.json: {e}{COLOR_RESET}");
    }
}

// M6.33: ReplAgentFactory was promoted to `crate::subagent::ProductionAgentFactory`
// so the GUI's `shared_session::build_state` can register the Task tool too
// (SUB1). Same shape, same fields, same propagation semantics — just lifted
// to a shared location.

/// Spawn every configured MCP server and register its discovered tools into
/// the passed-in registry. Returns the spawned clients (must stay alive for
/// the REPL duration) and a per-server summary used by `/mcp`. Failures per
/// server are warnings, not fatal errors.
async fn load_mcp_servers(
    servers: &[McpServerConfig],
    registry: &mut ToolRegistry,
) -> (Vec<Arc<McpClient>>, Vec<(String, Vec<String>)>) {
    let mut clients: Vec<Arc<McpClient>> = Vec::new();
    let mut summary: Vec<(String, Vec<String>)> = Vec::new();

    // MCP load progress is diagnostics, not result — emit on STDERR so a
    // piped or scheduler-captured STDOUT stays clean (just the agent's
    // answer → the workspace result file). ANSI only when stderr is a TTY.
    let use_color = std::io::IsTerminal::is_terminal(&std::io::stderr())
        && std::env::var_os("NO_COLOR").is_none();
    let dim = if use_color { COLOR_DIM } else { "" };
    let warn = if use_color { COLOR_YELLOW } else { "" };
    let reset = if use_color { COLOR_RESET } else { "" };

    for cfg in servers {
        eprint!("{dim}[mcp] {} … {reset}", cfg.name);
        let _ = std::io::stderr().flush();

        match McpClient::spawn(cfg.clone()).await {
            Ok(client) => match client.list_tools().await {
                Ok(tools) => {
                    let names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
                    eprintln!("{dim}{} tool(s){reset}", tools.len());
                    for info in tools {
                        let tool = McpTool::new(client.clone(), info);
                        registry.register(Arc::new(tool));
                    }
                    summary.push((cfg.name.clone(), names));
                    clients.push(client);
                }
                Err(e) => {
                    eprintln!("{warn}list_tools failed: {e}{reset}");
                }
            },
            Err(e) => {
                eprintln!("{warn}spawn failed: {e}{reset}");
            }
        }
    }
    (clients, summary)
}

/// Non-interactive mode: run a single prompt and print the result to stdout.
/// Matches the Python `--print` flag behavior.
/// Persist a CLI `/permissions <mode>` choice to `.thclaws/settings.json`
/// so it survives the session — matching the GUI/serve behavior
/// (`shell_dispatch::persist_permission_mode`). Before this, a CLI
/// `/permissions auto` only changed the in-memory mode, so the
/// documented "set auto in CLI, then run `--telegram`" flow silently
/// reverted on restart (issue #160). Returns a short status note.
fn persist_permission_mode_cli(mode: &str) -> &'static str {
    let mut project = crate::config::ProjectConfig::load().unwrap_or_default();
    project.set_permissions_mode(mode);
    match project.save() {
        Ok(()) => "saved to .thclaws/settings.json",
        Err(_) => "warning: could not save to .thclaws/settings.json",
    }
}

pub async fn run_print_mode(config: AppConfig, prompt: &str, verbose: bool) -> Result<()> {
    run_print_mode_with(config, prompt, verbose, true).await
}

/// Exit codes of `thclaws -p`, for harnesses that run it in batches.
pub mod print_exit {
    pub const OK: i32 = 0;
    pub const ERROR: i32 = 1;
    pub const MAX_ITERATIONS: i32 = 3;
    pub const TOOL_LOOP: i32 = 4;
    /// Same as GNU `timeout(1)` and `thclaws schedule run`.
    pub const TIMEOUT: i32 = 124;
}

#[derive(Debug, Clone, Default)]
pub struct PrintOptions {
    pub verbose: bool,
    pub save_session: bool,
    /// `--output-format json`: stdout is one JSON object at the end instead
    /// of streamed text.
    pub json: bool,
    /// Wall-clock limit for the whole turn. On expiry the turn is dropped,
    /// what history exists is saved, and the exit code is `TIMEOUT`.
    pub timeout: Option<std::time::Duration>,
    /// Sent as `temperature` / `top_p` by OpenAI-compatible providers.
    /// Fallback: `THCLAWS_TEMPERATURE` / `THCLAWS_TOP_P`.
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    /// Sent as `seed` (vLLM, OpenAI). Fallback: `THCLAWS_SEED`.
    pub seed: Option<u64>,
    /// JSONL file that gets every request body sent to the model.
    /// Fallback: `THCLAWS_REQUEST_LOG`.
    pub request_log: Option<std::path::PathBuf>,
}

fn env_f64(name: &str) -> Result<Option<f64>> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| crate::error::Error::Config(format!("{name}={v} is not a number"))),
        _ => Ok(None),
    }
}

fn print_exit_code(stop_reason: Option<&str>, timed_out: bool, error: bool) -> i32 {
    if error {
        print_exit::ERROR
    } else if timed_out {
        print_exit::TIMEOUT
    } else {
        match stop_reason {
            Some("max_iterations") => print_exit::MAX_ITERATIONS,
            Some("degenerate_tool_loop") => print_exit::TOOL_LOOP,
            _ => print_exit::OK,
        }
    }
}

/// dev-plan/heartbeat: `-p` upgraded to a full headless surface — Task
/// (subagents), session persist + `--resume`, and lifecycle hooks, matching
/// REPL/GUI capability. Pre-upgrade `-p` had none of these: prompts that
/// needed a subagent role-played it in one context (the "-p measures wrong"
/// gotcha), every run was amnesiac, and hooks silently didn't fire. Sessions
/// land in the same per-workspace store as the REPL so
/// `thclaws -p --resume <id|last>` chains history across fires — the primitive
/// `thclaws schedule --resume-session` heartbeats build on.
/// `save_session=false` (`--no-session`) restores the old leave-no-trace
/// behavior for one-shot scripting.
pub async fn run_print_mode_with(
    config: AppConfig,
    prompt: &str,
    verbose: bool,
    save_session: bool,
) -> Result<()> {
    let opts = PrintOptions {
        verbose,
        save_session,
        ..Default::default()
    };
    match run_print_mode_opts(config, prompt, opts).await? {
        print_exit::OK => Ok(()),
        code => std::process::exit(code),
    }
}

/// `-p` with harness options; returns the process exit code (see
/// [`print_exit`]). The session is saved before any non-zero code.
pub async fn run_print_mode_opts(
    config: AppConfig,
    prompt: &str,
    opts: PrintOptions,
) -> Result<i32> {
    let PrintOptions {
        verbose,
        save_session,
        json: json_out,
        timeout,
        temperature,
        top_p,
        seed,
        request_log,
    } = opts;
    // Both binaries call THIS, not the `run_print_mode` wrapper — a hook on
    // the wrapper armed nothing and `-p` shipped PII unmasked.
    config.apply_process_globals();
    crate::providers::headless::set_sampling(crate::providers::headless::Sampling {
        temperature: temperature.map_or_else(|| env_f64("THCLAWS_TEMPERATURE"), |t| Ok(Some(t)))?,
        top_p: top_p.map_or_else(|| env_f64("THCLAWS_TOP_P"), |p| Ok(Some(p)))?,
        seed: match seed {
            Some(n) => Some(n),
            None => match std::env::var("THCLAWS_SEED") {
                Ok(v) if !v.trim().is_empty() => Some(v.trim().parse().map_err(|_| {
                    crate::error::Error::Config(format!("THCLAWS_SEED={v} is not an integer"))
                })?),
                _ => None,
            },
        },
    });
    if let Some(path) = request_log.or_else(|| {
        std::env::var_os("THCLAWS_REQUEST_LOG")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
    }) {
        crate::providers::headless::open_request_log(&path).map_err(|e| {
            crate::error::Error::Config(format!("request log {}: {e}", path.display()))
        })?;
    }
    crate::desktop_update::spawn_cli_check();
    let cwd = std::env::current_dir()?;

    let mut tool_registry = ToolRegistry::with_builtins();
    // Opt-in native Gemini image tools — same gating as the
    // GUI/serve + HTTP-API registrations (settings flag; env-key
    // presence is enforced by the tools' requires_env).
    if config.image_tools_enabled {
        tool_registry.register(Arc::new(crate::tools::TextToImageTool));
        tool_registry.register(Arc::new(crate::tools::ImageToImageTool));
        tool_registry.register(Arc::new(crate::tools::TextToSpeechTool));
        tool_registry.register(Arc::new(crate::tools::RenderSlidesTool));
        tool_registry.register(Arc::new(crate::tools::TextToVideoTool));
        tool_registry.register(Arc::new(crate::tools::ImageToVideoTool));
        tool_registry.register(Arc::new(crate::tools::MediaJobStatusTool));
    }

    if config.hal_enabled {
        tool_registry.register(Arc::new(crate::tools::YouTubeTranscriptTool::new()));
        tool_registry.register(Arc::new(crate::tools::WebScrapeTool::new()));
    }

    // KMS tools always-on (pre-fix this was gated by
    // `!kms_active.is_empty()`, but /dream's side-channel agent
    // inherits this registry and needs KmsCreate/KmsWrite to
    // bootstrap its `dreams` audit KMS even when the user hasn't
    // run `/kms use ...` yet). Same reasoning as shared_session.rs.
    tool_registry.register(Arc::new(crate::tools::KmsReadTool));
    tool_registry.register(Arc::new(crate::tools::KmsSearchTool));
    // M6.25 BUG #1: write tools alongside read tools.
    tool_registry.register(Arc::new(crate::tools::KmsWriteTool));
    tool_registry.register(Arc::new(crate::tools::KmsWriteSourceTool));
    tool_registry.register(Arc::new(crate::tools::KmsAppendTool));
    tool_registry.register(Arc::new(crate::tools::KmsEditTool));
    tool_registry.register(Arc::new(crate::tools::KmsDeleteTool));
    // KmsCreate for /dream's `dreams` audit-log KMS bootstrap.
    tool_registry.register(Arc::new(crate::tools::KmsCreateTool));
    // M6.26 BUG #1: Memory tools always-on (model can create first entry).
    tool_registry.register(Arc::new(crate::tools::MemoryReadTool));
    tool_registry.register(Arc::new(crate::tools::MemoryWriteTool));
    tool_registry.register(Arc::new(crate::tools::MemoryAppendTool));
    // M6.46: SessionRename — primarily for the dream subagent so it
    // can re-title sessions while mining them. Registered always-on
    // because tool filtering happens via per-agent allow-lists, not
    // here.
    tool_registry.register(Arc::new(crate::tools::SessionRenameTool));

    // Tool-parity audit fix: print mode now respects the configured
    // search engine override (REPL had this since day one; print
    // silently fell back to "auto" / DuckDuckGo regardless of
    // settings.json::searchEngine). HashMap::insert in `register`
    // overwrites the default "auto" WebSearchTool from
    // ToolRegistry::with_builtins by name.
    if config.search_engine != "auto" {
        tool_registry.register(Arc::new(crate::tools::WebSearchTool::new(
            &config.search_engine,
        )));
    }

    // Tool-parity audit fix: Task tools (TodoWrite + the subagent
    // task queue) — REPL + GUI register these; print mode used to
    // omit them, so `thclaws -p "do multi-step thing"` couldn't use
    // the TodoWrite scaffolding the default system prompt explicitly
    // tells it to use. `register_task_tools` returns a TaskStore
    // handle; print mode has no subagent factory wiring (single-shot,
    // no /spawn slash commands) so the returned handle is dropped.
    let _task_store = crate::tools::tasks::register_task_tools(&mut tool_registry);

    // Tool-parity audit fix: Team tools (`TeamCreate` / `SpawnTeammate`
    // / `SendMessage` / `CheckInbox` / `TeamStatus` / `TeamTask*` /
    // `TeamMerge`) — gated on the same `team_enabled` config flag
    // REPL + GUI use. agent_runtime HTTP intentionally skips this
    // (daemon safety — clients shouldn't spawn subprocesses); print
    // mode is single-user-on-their-own-machine, same security
    // posture as REPL, so we mirror REPL.
    let team_agent_name = std::env::var("THCLAWS_TEAM_AGENT").ok();
    let team_role = team_agent_name.as_deref().unwrap_or("lead");
    let team_enabled = team_agent_name.is_some()
        || crate::config::ProjectConfig::load()
            .and_then(|c| c.team_enabled)
            .unwrap_or(false);
    if team_enabled {
        let _team_mailbox = crate::team::register_team_tools(&mut tool_registry, team_role);
    }

    // dev-plan/35 followup #2: print mode picks up skills too so
    // one-shot prompts (`thclaws -p "make a PDF of …"`) reach for
    // the matching skill the same way the REPL / GUI / --serve
    // surfaces do. Pre-fix print mode silently skipped skill
    // discovery — the model never saw the catalog, never called
    // `Skill(...)`. ~10ms startup cost for the discover() walk,
    // worth the parity. Same plugin-skill-dir fan-in as the REPL.
    let plugin_skill_dirs = crate::plugins::plugin_skill_dirs();
    let skill_store = crate::skills::SkillStore::discover_with_extra(&plugin_skill_dirs);
    // Tool-parity audit fix: Skill family registers unconditionally
    // across all 4 surfaces (GUI/serve was already always-on; REPL +
    // print + HTTP gated on `!is_empty()` and diverged). The tool
    // returns "skill 'X' not found" when called against an empty
    // store — graceful enough that the model can recover, and far
    // simpler than threading a re-registration hook through every
    // mid-session catalog change. The system prompt's
    // `# Available skills` section still correctly skips when the
    // catalog is empty (see `prompts::build_full_system_prompt`).
    let skill_tool = crate::skills::SkillTool::new(skill_store.clone());
    let store_handle = skill_tool.store_handle();
    tool_registry.register(Arc::new(skill_tool));
    tool_registry.register(Arc::new(crate::skills::SkillListTool::new_from_handle(
        store_handle.clone(),
    )));
    tool_registry.register(Arc::new(crate::skills::SkillSearchTool::new_from_handle(
        store_handle,
    )));
    let store_ref = if skill_store.skills.is_empty() {
        None
    } else {
        Some(&skill_store)
    };

    // Load MCPs BEFORE building the system prompt so their
    // `InitializeResult.instructions` make it into the
    // `# MCP server instructions` section on the very first turn.
    // Print mode is single-shot — no later rebuild opportunity.
    //
    // Tool-parity audit fix: merge plugin-contributed MCPs (same
    // shape as repl.rs:~4189 + agent_runtime.rs:~123). Without
    // this, a plugin-installed MCP server was invisible in print
    // mode unless the user manually duplicated it into mcp.json.
    let mut merged_mcp = config.mcp_servers.clone();
    for p_mcp in crate::plugins::plugin_mcp_servers() {
        if !merged_mcp.iter().any(|s| s.name == p_mcp.name) {
            merged_mcp.push(p_mcp);
        }
    }
    let (mcp_clients, _mcp_summary) = load_mcp_servers(&merged_mcp, &mut tool_registry).await;
    let mcp_instructions = crate::mcp::collect_mcp_instructions(&mcp_clients);

    let system = crate::prompts::build_full_system_prompt(
        &config,
        &cwd,
        store_ref,
        &mcp_instructions,
        crate::prompts::SurfaceHints::Headless,
    );

    let provider = build_provider(&config)?;
    let perm_mode = if config.permissions == "auto" {
        PermissionMode::Auto
    } else {
        PermissionMode::Ask
    };

    // Tool filtering MUST run before the Task factory snapshots the
    // registry (same M6.33 SUB3 ordering as the REPL) — otherwise a
    // parent forbidden from Bash could spawn a subagent that has it.
    let no_keep: std::collections::HashSet<&str> = std::collections::HashSet::new();
    tool_registry.apply_filter(
        config.allowed_tools.as_deref(),
        config.disallowed_tools.as_deref(),
        &no_keep,
    );

    // dev-plan/heartbeat: `-p` now registers the subagent Task tool —
    // same headless pattern as run_agent_workflow (AutoApprover sink;
    // the permission MODE still gates what needs gating). Prompts that
    // fan out (WorkflowRun pipelines, `Task(agent: …)`) behave like
    // they do on every other surface instead of role-playing.
    let hooks_arc = std::sync::Arc::new(config.hooks.clone());
    let headless_approver: Arc<dyn crate::permissions::ApprovalSink> =
        Arc::new(crate::permissions::AutoApprover);
    let mut agent_defs =
        crate::agent_defs::AgentDefsConfig::load_with_extra(&crate::plugins::plugin_agent_dirs());
    agent_defs.apply_builtin_subagent_overrides(&config);
    let factory_snapshot =
        std::sync::Arc::new(std::sync::RwLock::new(crate::subagent::FactorySnapshot {
            system: system.clone(),
            tools: tool_registry.clone(),
            model: config.model.clone(),
            provider: provider.clone(),
        }));
    let factory = Arc::new(ProductionAgentFactory {
        snapshot: factory_snapshot,
        max_iterations: config.max_iterations,
        max_depth: crate::subagent::DEFAULT_MAX_DEPTH,
        max_tokens: config.max_tokens,
        agent_defs: agent_defs.clone(),
        approver: headless_approver,
        permission_mode: perm_mode,
        cancel: None,
        hooks: Some(hooks_arc.clone()),
    });
    let subagent_arc: Arc<dyn crate::tools::Tool> = Arc::new(
        SubAgentTool::new(factory)
            .with_depth(0)
            .with_agent_defs(agent_defs),
    );
    tool_registry.register(subagent_arc.clone());

    // WorkflowRun: model-callable wrapper around `/workflow run`.
    // `subagent_arc` is threaded in so scripts' `thclaws.subagent(...)`
    // calls dispatch to the Task tool above (pre-upgrade `-p` passed
    // None here and workflow subagent calls errored).
    tool_registry.register(Arc::new(crate::tools::WorkflowRunTool::new(
        provider.clone(),
        config.model.clone(),
        Some(subagent_arc),
    )));
    // Again, now that Task and WorkflowRun exist. The first pass has to run
    // before the Task factory snapshots the registry; this one is what keeps
    // those two from escaping both lists (issue #221).
    tool_registry.apply_filter(
        config.allowed_tools.as_deref(),
        config.disallowed_tools.as_deref(),
        &no_keep,
    );

    // Diagnostic run header → STDERR (the scheduler captures stderr into
    // the run log; interactive `-p` shows it in the terminal). Records the
    // model + the tools the model can actually see this run — so a
    // scheduled log answers "which model? was WebSearch even available?"
    // at a glance. stdout / the result file stays the clean answer.
    {
        let mut tool_names = tool_registry.names();
        tool_names.sort_unstable();
        eprintln!(
            "[run] model={} · permissions={} · {} tools: {}",
            config.model,
            config.permissions,
            tool_names.len(),
            tool_names.join(", "),
        );
    }

    let agent = Agent::new(provider, tool_registry, config.model.clone(), system)
        .with_max_iterations(config.max_iterations)
        .with_max_tokens(config.max_tokens)
        .with_thinking_budget(config.thinking_budget)
        .with_browser_fast_steps(config.browser_fast_steps)
        .with_permission_mode(perm_mode)
        .with_ask_tools(config.ask_tools.clone().unwrap_or_default())
        .with_hooks(hooks_arc.clone());

    // dev-plan/heartbeat: sessions in print mode. Same per-workspace store
    // as the REPL; `--resume <id|last>` loads prior history so scheduled
    // fires chain into one growing conversation. Notices go to STDERR —
    // stdout stays the clean answer.
    let session_store = if save_session {
        SessionStore::default_path().map(SessionStore::new)
    } else {
        None
    };
    let mut session = Session::new(&config.model, cwd.to_string_lossy());
    if let Some(ref resume_id) = config.resume_session {
        if let Some(ref store) = session_store {
            let loaded = if resume_id == "last" {
                store.latest().ok().flatten()
            } else {
                store.load(resume_id).ok()
            };
            if let Some(s) = loaded {
                agent.set_history(s.messages.clone());
                // Rehydrate the provider-side session id (SDK provider
                // resumes its server-side conversation) — same as the
                // REPL's --resume path.
                agent
                    .provider()
                    .set_provider_session_id(s.provider_session_id.clone());
                session = s;
                eprintln!(
                    "[session] resumed {} ({} messages)",
                    session.id,
                    session.messages.len()
                );
            } else {
                eprintln!("[session] not found: {resume_id} — starting fresh");
            }
        } else if save_session {
            eprintln!("[session] no session store — --resume ignored");
        } else {
            eprintln!("[session] --no-session set — --resume ignored");
        }
    }

    let turn_start = std::time::Instant::now();
    let mut final_text = String::new();
    let mut stop_reason: Option<String> = None;
    let mut last_usage: Option<crate::providers::Usage> = None;
    let mut error: Option<String> = None;
    let mut timed_out = false;
    let mut iterations = 0usize;
    let mut tool_calls = 0usize;
    let deadline = tokio::time::sleep(timeout.unwrap_or(std::time::Duration::MAX / 4));
    tokio::pin!(deadline);
    // Live reasoning is shown only on a TTY. When piped (`-p | jq`) or
    // captured by the scheduler into a run log, streaming the model's
    // thinking onto stdout buries the actual answer and corrupts
    // downstream parsers — so the captured output is just the final text.
    let stdout_is_tty = std::io::IsTerminal::is_terminal(&std::io::stdout()) && !json_out;
    crate::gateway_turn::set_session(&session.id);
    let mut stream = Box::pin(agent.run_turn(prompt.to_string()));
    let mut last_was_thinking = false;
    loop {
        let ev = tokio::select! {
            ev = stream.next() => match ev {
                Some(ev) => ev,
                None => break,
            },
            _ = &mut deadline, if timeout.is_some() => {
                timed_out = true;
                eprintln!("\n[timeout] turn stopped after {}", format_duration(turn_start.elapsed()));
                break;
            }
        };
        match ev {
            Ok(AgentEvent::IterationStart { .. }) => iterations += 1,
            Ok(AgentEvent::Text(s)) => {
                if last_was_thinking {
                    println!();
                    last_was_thinking = false;
                }
                final_text.push_str(&s);
                if !json_out {
                    // a run thClaws started itself saves this as a file: the
                    // mark goes in before the text, so a run that is stopped
                    // half way leaves it too
                    if std::env::var_os("THCLAWS_RESULT_FILE").is_some() {
                        print!("{}", crate::cloudgate::for_log(&s));
                    } else {
                        print!("{s}");
                    }
                    let _ = std::io::stdout().flush();
                }
            }
            Ok(AgentEvent::Thinking(s)) => {
                // Reasoning models (DeepSeek v4/r1, OpenAI o-series, NVIDIA NIM
                // glm4.7, …) emit reasoning_content before the final answer.
                // On a TTY, print dim-italic so the user sees progress while
                // the model thinks. When piped / captured (scheduler log),
                // skip it — the consumer wants the answer, not the reasoning.
                if stdout_is_tty {
                    print!("\x1b[2;3m{s}\x1b[0m");
                    last_was_thinking = true;
                    let _ = std::io::stdout().flush();
                }
            }
            Ok(AgentEvent::ToolCallStart { name, input, .. }) => {
                // Trace tool calls to STDERR so the scheduler's run log
                // shows what the agent actually did (e.g. did it call
                // WebSearch?) without polluting the result on stdout. A
                // short, char-safe input preview tags each call.
                if last_was_thinking {
                    println!();
                    last_was_thinking = false;
                }
                tool_calls += 1;
                // Text before a tool call was narration, not the answer.
                final_text.clear();
                let raw = input.to_string();
                let preview: String = raw.chars().take(140).collect();
                let ellipsis = if raw.chars().count() > 140 { "…" } else { "" };
                eprintln!("[tool] {name} {preview}{ellipsis}");
            }
            Ok(AgentEvent::ToolCallResult { ref output, .. }) => {
                if let Some(n) = crate::cloudgate::closed_notice(output) {
                    eprintln!("[closed] {n}");
                }
            }
            Ok(AgentEvent::Done {
                usage,
                stop_reason: reason,
            }) => {
                if !json_out {
                    println!();
                }
                stop_reason = reason;
                // Issue #69: the per-turn token line goes to stderr so
                // piped consumers (`thclaws -p ... | jq`) get clean stdout.
                // Emitted on --verbose OR whenever stdout isn't a TTY
                // (piped / scheduler-captured), so a scheduled run log
                // always ends with a token + duration footer.
                if verbose || !stdout_is_tty {
                    let elapsed = format_duration(turn_start.elapsed());
                    let side = crate::usage::take_side_usage(&session.id)
                        .map(|s| s.footer_note())
                        .unwrap_or_default();
                    eprintln!("[tokens: {}{side} · {elapsed}]", usage.tokens_note());
                }
                last_usage = Some(usage);
            }
            Err(e) => {
                eprintln!("\nerror: {e}");
                error = Some(e.to_string());
                break;
            }
            _ => {
                // Any other event after thinking should also start on a
                // new line so the dim-italic doesn't run into it.
                if last_was_thinking {
                    println!();
                    last_was_thinking = false;
                }
            }
        }
    }

    drop(stream);
    // dev-plan/heartbeat: persist the turn so the next `-p --resume` (or a
    // schedule with --resume-session) continues this conversation.
    if let Some(ref store) = session_store {
        session.sync(agent.history_snapshot());
        let provider_sid = agent.provider().provider_session_id();
        if provider_sid.is_some() {
            session.provider_session_id = provider_sid;
        }
        match store.save(&mut session) {
            Ok(_) => {
                eprintln!("[session] saved {}", session.id);
                // dev-plan/78 C5: the caller (a mail run) keeps the thread's session.
                if let Ok(p) = std::env::var("THCLAWS_PRINT_SESSION_OUT") {
                    if !p.is_empty() {
                        let _ = std::fs::write(p, &session.id);
                    }
                }
            }
            Err(e) => eprintln!("[session] save failed: {e}"),
        }
    }
    // A run thClaws started itself saves its answer as a file any later chat
    // can open; the file says when it holds closed text.
    if !json_out
        && std::env::var_os("THCLAWS_RESULT_FILE").is_some()
        && crate::cloudgate::messages_marked(&agent.history_snapshot())
    {
        println!(
            "\n{}",
            crate::cloudgate::fence(
                &crate::cloudgate::collections_in_messages(&agent.history_snapshot()),
                ""
            )
        );
    }
    let code = print_exit_code(stop_reason.as_deref(), timed_out, error.is_some());
    if json_out {
        let reason = if error.is_some() {
            "error".to_string()
        } else if timed_out {
            "timeout".to_string()
        } else {
            stop_reason
                .clone()
                .unwrap_or_else(|| "end_turn".to_string())
        };
        let usage = last_usage.map(|u| {
            serde_json::json!({
                "input_tokens": u.input_tokens,
                "output_tokens": u.output_tokens,
                "cache_read_input_tokens": u.cache_read_input_tokens,
                "cache_creation_input_tokens": u.cache_creation_input_tokens,
            })
        });
        let payments = crate::payments::payments_this_run();
        let mut out = serde_json::json!({
            "result": final_text,
            "stop_reason": reason,
            "exit_code": code,
            "error": error,
            "iterations": iterations,
            "tool_calls": tool_calls,
            "usage": usage,
            "elapsed_ms": turn_start.elapsed().as_millis() as u64,
            "model": config.model,
            "session_id": session_store.as_ref().map(|_| session.id.clone()),
        });
        if !payments.is_empty() {
            out["payments"] = serde_json::json!(payments);
        }
        println!("{out}");
    }
    Ok(code)
}

/// dev-plan/48.2: run an agent's pre-authored workflow headlessly with the
/// Task tool + MCP registered (unlike `-p`), so authors + CI can behaviorally
/// smoke-test a pipeline instead of only structurally linting it. Returns a
/// process exit code (0 = ok). `--dry-tools` skips MCP + the native media
/// tools so control-flow runs without real generation / external spend (Bash
/// still runs — full per-tool mocking is dev-plan/48.2's open question).
pub async fn run_agent_workflow(
    config: AppConfig,
    workflow_path: std::path::PathBuf,
    args: Option<serde_json::Value>,
    dry_tools: bool,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut tool_registry = ToolRegistry::with_builtins();

    // Always-on KMS + memory + session tools (mirror run_print_mode's set so
    // subagents inherit the same base toolset they'd have on any surface).
    tool_registry.register(Arc::new(crate::tools::KmsReadTool));
    tool_registry.register(Arc::new(crate::tools::KmsSearchTool));
    tool_registry.register(Arc::new(crate::tools::KmsWriteTool));
    tool_registry.register(Arc::new(crate::tools::KmsWriteSourceTool));
    tool_registry.register(Arc::new(crate::tools::KmsAppendTool));
    tool_registry.register(Arc::new(crate::tools::KmsEditTool));
    tool_registry.register(Arc::new(crate::tools::KmsDeleteTool));
    tool_registry.register(Arc::new(crate::tools::KmsCreateTool));
    tool_registry.register(Arc::new(crate::tools::MemoryReadTool));
    tool_registry.register(Arc::new(crate::tools::MemoryWriteTool));
    tool_registry.register(Arc::new(crate::tools::MemoryAppendTool));
    tool_registry.register(Arc::new(crate::tools::SessionRenameTool));
    if config.search_engine != "auto" {
        tool_registry.register(Arc::new(crate::tools::WebSearchTool::new(
            &config.search_engine,
        )));
    }
    if config.image_tools_enabled && !dry_tools {
        tool_registry.register(Arc::new(crate::tools::TextToImageTool));
        tool_registry.register(Arc::new(crate::tools::ImageToImageTool));
        tool_registry.register(Arc::new(crate::tools::TextToSpeechTool));
        tool_registry.register(Arc::new(crate::tools::RenderSlidesTool));
        tool_registry.register(Arc::new(crate::tools::TextToVideoTool));
        tool_registry.register(Arc::new(crate::tools::ImageToVideoTool));
        tool_registry.register(Arc::new(crate::tools::MediaJobStatusTool));
    }

    if config.hal_enabled && !dry_tools {
        tool_registry.register(Arc::new(crate::tools::YouTubeTranscriptTool::new()));
        tool_registry.register(Arc::new(crate::tools::WebScrapeTool::new()));
    }
    let _task_store = crate::tools::tasks::register_task_tools(&mut tool_registry);

    let plugin_skill_dirs = crate::plugins::plugin_skill_dirs();
    let skill_store = crate::skills::SkillStore::discover_with_extra(&plugin_skill_dirs);
    let skill_tool = crate::skills::SkillTool::new(skill_store.clone());
    let store_handle = skill_tool.store_handle();
    tool_registry.register(Arc::new(skill_tool));
    tool_registry.register(Arc::new(crate::skills::SkillListTool::new_from_handle(
        store_handle.clone(),
    )));
    tool_registry.register(Arc::new(crate::skills::SkillSearchTool::new_from_handle(
        store_handle,
    )));
    let store_ref = if skill_store.skills.is_empty() {
        None
    } else {
        Some(&skill_store)
    };

    let mcp_instructions = if dry_tools {
        eprintln!("· --dry-tools: skipping MCP + media tools (control-flow only)");
        Vec::new()
    } else {
        let mut merged_mcp = config.mcp_servers.clone();
        for p_mcp in crate::plugins::plugin_mcp_servers() {
            if !merged_mcp.iter().any(|s| s.name == p_mcp.name) {
                merged_mcp.push(p_mcp);
            }
        }
        let (mcp_clients, _) = load_mcp_servers(&merged_mcp, &mut tool_registry).await;
        crate::mcp::collect_mcp_instructions(&mcp_clients)
    };

    let system = crate::prompts::build_full_system_prompt(
        &config,
        &cwd,
        store_ref,
        &mcp_instructions,
        crate::prompts::SurfaceHints::Headless,
    );

    let provider = match build_provider(&config) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("✗ provider: {e}");
            return 1;
        }
    };

    // Headless → auto-approve (no interactive prompts).
    let approver: Arc<dyn crate::permissions::ApprovalSink> =
        Arc::new(crate::permissions::AutoApprover);
    let hooks_arc = std::sync::Arc::new(config.hooks.clone());
    let mut agent_defs =
        crate::agent_defs::AgentDefsConfig::load_with_extra(&crate::plugins::plugin_agent_dirs());
    agent_defs.apply_builtin_subagent_overrides(&config);
    let snapshot = std::sync::Arc::new(std::sync::RwLock::new(crate::subagent::FactorySnapshot {
        system: system.clone(),
        tools: tool_registry.clone(),
        model: config.model.clone(),
        provider: provider.clone(),
    }));
    let factory = Arc::new(ProductionAgentFactory {
        snapshot,
        max_iterations: config.max_iterations,
        max_depth: crate::subagent::DEFAULT_MAX_DEPTH,
        max_tokens: config.max_tokens,
        agent_defs: agent_defs.clone(),
        approver,
        permission_mode: PermissionMode::Auto,
        cancel: None,
        hooks: Some(hooks_arc),
    });
    let subagent_arc: Arc<dyn crate::tools::Tool> = Arc::new(
        SubAgentTool::new(factory)
            .with_depth(0)
            .with_agent_defs(agent_defs),
    );

    let wfrun = crate::tools::WorkflowRunTool::new(
        provider.clone(),
        config.model.clone(),
        Some(subagent_arc),
    );
    let input = serde_json::json!({
        "script_path": workflow_path.to_string_lossy(),
        "args": args.unwrap_or(serde_json::Value::Null),
    });
    eprintln!("· running workflow {} …", workflow_path.display());
    match crate::tools::Tool::call(&wfrun, input).await {
        Ok(out) => {
            println!("{out}");
            0
        }
        Err(e) => {
            eprintln!("✗ workflow failed: {e}");
            1
        }
    }
}

/// Recompose the REPL agent's system prompt from current project
/// state. Mirrors what `shared_session::rebuild_system_prompt` does
/// for the GUI worker — pre-fix the CLI captured `self.system` once
/// at startup (line ~4396) and never refreshed it, so mid-session
/// `/mcp add` / `/skill install` / `/kms use` etc. left their
/// contributions stranded in the live registries but absent from the
/// model's system prompt until `/reload` (full re-exec). The handle
/// (not the local snapshot) is the live skill catalog — `/skill
/// install` and `/plugin install` write through it, so reading from
/// it here picks up the additions automatically.
fn refresh_repl_system_prompt(
    agent: &mut Agent,
    system: &mut String,
    factory_snapshot: &std::sync::Arc<std::sync::RwLock<crate::subagent::FactorySnapshot>>,
    tool_registry: &crate::tools::ToolRegistry,
    config: &AppConfig,
    cwd: &std::path::Path,
    skill_store_handle: &Option<std::sync::Arc<std::sync::Mutex<crate::skills::SkillStore>>>,
    mcp_clients: &[std::sync::Arc<crate::mcp::McpClient>],
    addendum: &str,
) {
    let mcp_instructions = crate::mcp::collect_mcp_instructions(mcp_clients);
    let store_guard = skill_store_handle.as_ref().and_then(|h| h.lock().ok());
    let mut new_system = crate::prompts::build_full_system_prompt(
        config,
        cwd,
        store_guard.as_deref(),
        &mcp_instructions,
        crate::prompts::SurfaceHints::Repl,
    );
    // Re-apply the lead/teammate addendum that the team-agent setup
    // pushed onto `system` / `agent.system` before the slash loop
    // started. Without this, `/mcp add` / `/skill install` / `/kms
    // use` / `/reload-prompt` would silently drop the lead
    // delegation rules (lead mode) or the agent role + team
    // coordination rules (teammate mode) — set_system replaces
    // wholesale, and build_full_system_prompt has no knowledge of
    // those addenda.
    if !addendum.is_empty() {
        new_system.push_str(addendum);
    }
    agent.set_system(new_system.clone());
    *system = new_system.clone();
    // Propagate to the subagent factory's live snapshot. Pre-fix the
    // factory captured system + base_tools at construction and never
    // refreshed — subagents spawned after /mcp add etc. saw the
    // startup-time prompt with no new MCP tools. Now the factory
    // shares this Arc<RwLock<FactorySnapshot>> with us, so writing
    // here is the only update needed for both system AND tools.
    {
        // L2: recover from a poisoned lock rather than panicking.
        let mut snap = factory_snapshot.write().unwrap_or_else(|e| e.into_inner());
        snap.system = new_system;
        snap.tools = tool_registry.clone();
    }
}

/// Interactive REPL. Reads from stdin via `rustyline`, streams assistant
/// output live, handles slash commands. Runs until `/quit`, EOF, or Ctrl-C.
/// Whether `name` survives the operator's `--allowed-tools` /
/// `--disallowed-tools`. An absent list means "no restriction"; an
/// allow-list that doesn't name the tool removes it, and the deny-list
/// wins over the allow-list.
///
/// Split out because Task and WorkflowRun are registered *after* the
/// main filter pass (deliberately — the subagent has to inherit the
/// already-filtered `base_tools`), so they need the same rules applied
/// separately, and that pass sits too deep inside `run_repl` to test.
fn tool_passes_filters(
    name: &str,
    allowed: Option<&[String]>,
    disallowed: Option<&[String]>,
) -> bool {
    if disallowed.is_some_and(|d| d.iter().any(|t| t == name)) {
        return false;
    }
    allowed.is_none_or(|a| a.iter().any(|t| t == name))
}

pub async fn run_repl(mut config: AppConfig) -> Result<()> {
    // Push the configured stream-chunk timeout into the providers'
    // global atomic. Same hook the GUI/serve worker uses at boot —
    // ensures CLI users get the configurable timeout too (default
    // 120s, override via `stream_chunk_timeout_secs` in settings.json).
    config.apply_process_globals();
    crate::desktop_update::spawn_cli_check();

    let cwd = std::env::current_dir()?;
    // Keep `memory_store` around for the `/memory list/show/dump/...`
    // slash-command handlers further down (line ~5744 onward). The
    // system-prompt builder loads memory independently — this binding
    // is purely for the interactive commands the REPL exposes.
    let memory_store =
        crate::memory::MemoryStore::default_path().map(crate::memory::MemoryStore::new);

    // M6.11 (H1): daily auto-refresh of the marketplace catalog so
    // CLI users get fresh entries without having to remember
    // /skill marketplace --refresh. Same pattern the GUI worker uses;
    // no-op when the cache is < 24h old.
    crate::marketplace::spawn_daily_auto_refresh();

    // dev-plan/35 followup: defer system-prompt assembly until AFTER
    // skill discovery (line ~4177) so the unified builder gets the
    // populated SkillStore in one shot. Pre-fix, REPL inlined four
    // assembly steps here, then appended the skills section separately
    // at line ~4193, with the GUI/serve worker doing things in a
    // different order — every drift fix had to be applied twice.
    // `mut` because the lead-role addendum is appended later (~4342).
    let mut system: String;

    // Build the tool registry once, with built-ins + task tools + MCP tools.
    // Override WebSearch with the configured engine (with_builtins uses "auto").
    let mut tool_registry = ToolRegistry::with_builtins();
    // Opt-in native Gemini image tools — same gating as the
    // GUI/serve + HTTP-API registrations (settings flag; env-key
    // presence is enforced by the tools' requires_env).
    if config.image_tools_enabled {
        tool_registry.register(Arc::new(crate::tools::TextToImageTool));
        tool_registry.register(Arc::new(crate::tools::ImageToImageTool));
        tool_registry.register(Arc::new(crate::tools::TextToSpeechTool));
        tool_registry.register(Arc::new(crate::tools::RenderSlidesTool));
        tool_registry.register(Arc::new(crate::tools::TextToVideoTool));
        tool_registry.register(Arc::new(crate::tools::ImageToVideoTool));
        tool_registry.register(Arc::new(crate::tools::MediaJobStatusTool));
    }

    if config.hal_enabled {
        tool_registry.register(Arc::new(crate::tools::YouTubeTranscriptTool::new()));
        tool_registry.register(Arc::new(crate::tools::WebScrapeTool::new()));
    }

    // KMS tools always-on (pre-fix this was gated by
    // `!kms_active.is_empty()`, but /dream's side-channel agent
    // inherits this registry and needs KmsCreate/KmsWrite to
    // bootstrap its `dreams` audit KMS even when the user hasn't
    // run `/kms use ...` yet). Same reasoning as shared_session.rs.
    tool_registry.register(Arc::new(crate::tools::KmsReadTool));
    tool_registry.register(Arc::new(crate::tools::KmsSearchTool));
    // M6.25 BUG #1: write tools alongside read tools.
    tool_registry.register(Arc::new(crate::tools::KmsWriteTool));
    tool_registry.register(Arc::new(crate::tools::KmsWriteSourceTool));
    tool_registry.register(Arc::new(crate::tools::KmsAppendTool));
    tool_registry.register(Arc::new(crate::tools::KmsEditTool));
    tool_registry.register(Arc::new(crate::tools::KmsDeleteTool));
    // KmsCreate for /dream's `dreams` audit-log KMS bootstrap.
    tool_registry.register(Arc::new(crate::tools::KmsCreateTool));
    // M6.26 BUG #1: Memory tools always-on (model can create first entry).
    tool_registry.register(Arc::new(crate::tools::MemoryReadTool));
    tool_registry.register(Arc::new(crate::tools::MemoryWriteTool));
    tool_registry.register(Arc::new(crate::tools::MemoryAppendTool));
    // M6.46: SessionRename — for dream + power-user manual rename.
    tool_registry.register(Arc::new(crate::tools::SessionRenameTool));
    if config.search_engine != "auto" {
        tool_registry.register(Arc::new(crate::tools::WebSearchTool::new(
            &config.search_engine,
        )));
    }
    let task_store = crate::tools::tasks::register_task_tools(&mut tool_registry);
    // Accumulates everything that gets pushed onto `system` (or fed via
    // `agent.append_system(...)`) AFTER the initial build — currently the
    // lead-mode `lead` template (line ~4602) and the teammate-mode role +
    // team_rules (lines ~4695, ~4762). `refresh_repl_system_prompt`
    // re-appends this to the freshly-built base on every refresh so
    // mid-session `/mcp add` / `/skill install` / `/kms use` / etc.
    // don't silently wipe the team-role context.
    let mut system_addendum = String::new();
    let team_agent_name = std::env::var("THCLAWS_TEAM_AGENT").ok();
    let team_role = team_agent_name.as_deref().unwrap_or("lead");
    // Team feature is opt-in (teamEnabled: true in settings.json). Teammate
    // processes always have it on — the spawner already decided to use teams
    // when it ran `thclaws --team-agent <name>`.
    let team_enabled = team_agent_name.is_some()
        || crate::config::ProjectConfig::load()
            .and_then(|c| c.team_enabled)
            .unwrap_or(false);
    let _team_mailbox = if team_enabled {
        Some(crate::team::register_team_tools(
            &mut tool_registry,
            team_role,
        ))
    } else {
        None
    };

    // Mark this process as the team lead if applicable. BashTool consults
    // this to hard-block destructive workspace ops (`git reset --hard`,
    // `rm -rf`, `git worktree remove`) that have repeatedly cascade-killed
    // teammate processes when an LLM lead tried to "clean up". Set as a
    // static rather than env var so child teammate processes (which inherit
    // env) don't accidentally pick up the lead flag.
    crate::team::set_is_team_lead(team_enabled && team_agent_name.is_none());

    // M6.34 TEAM3: capture our team_dir so the EOF cleanup hammer
    // (`kill_my_teammates`) can target ONLY teammates of THIS lead
    // session — pre-fix `pkill -f team-agent` killed teammates of
    // other thClaws sessions (any project on the box) too.
    if team_enabled && team_agent_name.is_none() {
        let td = std::env::var("THCLAWS_TEAM_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| crate::team::Mailbox::default_dir());
        crate::team::set_lead_team_dir(&td);
    }

    // Team agents: remove interactive tools — no human is watching.
    if team_agent_name.is_some() {
        tool_registry.remove("AskUserQuestion");
        tool_registry.remove("EnterPlanMode");
        tool_registry.remove("ExitPlanMode");
    } else {
        // Lead: remove TeamTaskClaim — lead coordinates, doesn't claim tasks.
        tool_registry.remove("TeamTaskClaim");
        tool_registry.remove("TeamTaskComplete");
    }

    // Surface enabled plugins first — their contributions feed into the
    // skill/command stores and the MCP server list below.
    let plugin_skill_dirs = crate::plugins::plugin_skill_dirs();
    let plugin_command_dirs = crate::plugins::plugin_command_dirs();
    let plugin_mcp_servers = crate::plugins::plugin_mcp_servers();
    let plugin_count = crate::plugins::installed_plugins_all_scopes().len();
    if plugin_count > 0 {
        println!(
            "{COLOR_DIM}[plugins] {} plugin(s) enabled{COLOR_RESET}",
            plugin_count
        );
    }

    // Merge plugin MCP servers into config. Config entries win on name
    // clash so project-level mcp.json can override a plugin default.
    for p_mcp in &plugin_mcp_servers {
        if !config.mcp_servers.iter().any(|s| s.name == p_mcp.name) {
            config.mcp_servers.push(p_mcp.clone());
        }
    }

    // Discover legacy prompt commands (Claude-Code-style `.md` templates
    // under `.thclaws/commands/`, `.claude/commands/`, plus plugin dirs).
    let command_store = crate::commands::CommandStore::discover_with_extra(&plugin_command_dirs);
    if !command_store.commands.is_empty() {
        println!(
            "{COLOR_DIM}[commands] {} command(s) loaded{COLOR_RESET}",
            command_store.commands.len()
        );
    }

    // Discover and register skills (project/user + plugin-contributed).
    let skill_store = crate::skills::SkillStore::discover_with_extra(&plugin_skill_dirs);
    // Mutable name snapshot so the REPL's `/<skill-name>` shortcut picks up
    // skills installed at runtime (/skill install …). Kept in sync with the
    // SkillTool's shared store via `skill_store_handle` below.
    let mut skill_names: std::collections::HashSet<String> =
        skill_store.skills.keys().cloned().collect();
    if !skill_store.skills.is_empty() {
        let count = skill_store.skills.len();
        println!("{COLOR_DIM}[skills] {} skill(s) loaded{COLOR_RESET}", count);
    }
    // Tool-parity audit fix: Skill family registers unconditionally
    // across all 4 surfaces (see run_print_mode for the rationale).
    let skill_tool = crate::skills::SkillTool::new(skill_store.clone());
    let store_handle = skill_tool.store_handle();
    let skill_store_handle: Option<std::sync::Arc<std::sync::Mutex<crate::skills::SkillStore>>> =
        Some(store_handle.clone());
    tool_registry.register(Arc::new(skill_tool));
    // dev-plan/06 P2: discovery tools register alongside Skill so
    // the "names-only" / "discover-tool-only" strategies have
    // something to point at. Always-registered for symmetry with
    // the GUI worker.
    tool_registry.register(Arc::new(crate::skills::SkillListTool::new_from_handle(
        store_handle.clone(),
    )));
    tool_registry.register(Arc::new(crate::skills::SkillSearchTool::new_from_handle(
        store_handle,
    )));
    // run_repl already pre-merges plugin MCPs into `config.mcp_servers`
    // at line ~4245 (the "Merge plugin MCP servers into config" loop),
    // so `&config.mcp_servers` already contains the plugin contributions.
    // No second merge needed here.
    let (mut mcp_clients, mut mcp_summary) =
        load_mcp_servers(&config.mcp_servers, &mut tool_registry).await;

    // Now that the skill_store + MCP clients are both populated,
    // assemble the system prompt. Single source of truth shared
    // with CLI/GUI/print/agent_runtime via prompts.rs.
    // SurfaceHints::Repl appends the slash-command-shortcut priming
    // inside the skills section.
    let mcp_instructions = crate::mcp::collect_mcp_instructions(&mcp_clients);
    system = crate::prompts::build_full_system_prompt(
        &config,
        &cwd,
        Some(&skill_store),
        &mcp_instructions,
        crate::prompts::SurfaceHints::Repl,
    );

    // Try the configured provider first; on failure (missing key, etc.)
    // fall back to something usable so the REPL still opens. The user
    // can configure a real key via Settings → API Keys then `/model`
    // back to what they want.
    let (provider, provider_warning) = build_provider_with_fallback(&mut config).await;
    if let Some(warn) = &provider_warning {
        println!("{COLOR_YELLOW}[startup] {warn}{COLOR_RESET}");
    }
    // If literally nothing is available, construct a placeholder that
    // errors friendly on every turn — the REPL still runs so the user
    // can open Settings / type slash commands without an immediate exit.
    let provider = provider.unwrap_or_else(|| Arc::new(NoProviderPlaceholder) as Arc<dyn Provider>);

    // M6.20 BUG H1: build the approver + permission_mode FIRST so the
    // subagent factory and the top-level agent share the same instance.
    // Pre-fix the factory built its child agents via `Agent::new`'s
    // defaults (AutoApprover + PermissionMode::Auto), and the dispatch
    // fallback at agent.rs:1112 promoted the global Ask back to Auto —
    // every subagent tool call bypassed the user's approval gate.
    let perm_mode = if team_agent_name.is_some() || config.permissions == "auto" {
        PermissionMode::Auto
    } else {
        PermissionMode::Ask
    };
    let approver = ReplApprover::new();

    // (see `tool_passes_filters` for the post-registration pass that
    // applies these same lists to Task / WorkflowRun.)
    //
    // M6.33 SUB3: tool filtering MUST run BEFORE registering the Task
    // tool — otherwise the subagent's `base_tools` snapshot includes
    // tools the parent was forbidden from using, so a model that
    // can't call Bash directly could spawn a Task and have the
    // subagent run Bash. Privilege-escalation primitive.
    //
    // Order: (1) apply --allowed-tools / --disallowed-tools filter to
    // tool_registry. (2) snapshot the FILTERED registry as base_tools.
    // (3) register Task with the filtered base_tools.

    // Apply tool filtering from config. Team-essential tools are always kept.
    let team_essential_tools: std::collections::HashSet<&str> = [
        "SendMessage",
        "CheckInbox",
        "TeamStatus",
        "TeamCreate",
        "SpawnTeammate",
        "TeamTaskCreate",
        "TeamTaskList",
        "TeamTaskClaim",
        "TeamTaskComplete",
        "TeamTaskReview",
    ]
    .into_iter()
    .collect();

    // Team-essential tools survive both lists: pre-fix, a lead's
    // `--allowed-tools Read` silently stripped SendMessage/TeamStatus/… and
    // coordination broke with no error.
    let keep: std::collections::HashSet<&str> = if team_enabled {
        team_essential_tools.clone()
    } else {
        team_essential_tools.clone()
    };
    tool_registry.apply_filter(
        config.allowed_tools.as_deref(),
        config.disallowed_tools.as_deref(),
        &keep,
    );

    // M6.35 HOOK1: snapshot HooksConfig early so the factory + the
    // top-level agent share one Arc. Subagent inherits via factory
    // propagation so Task-spawned tool calls fire hooks too.
    let hooks_arc = std::sync::Arc::new(config.hooks.clone());

    // M6.33 SUB1 + SUB3 + SUB4: register the Task tool AFTER the
    // --allowed-tools / --disallowed-tools filter has run. The
    // ProductionAgentFactory captures the FILTERED tool_registry as
    // its `base_tools`, so subagents inherit the same restrictions
    // the parent has. Pre-fix base_tools was snapshotted BEFORE
    // filtering — Task became a privilege-escalation primitive
    // (model spawns subagent → subagent has tools the parent was
    // forbidden from using).
    // I1: a CLI-side cancel token so Ctrl-C during a turn reaches a
    // runaway *subagent*. The parent turn is already cancelled by the
    // select!/drop in the turn loops below; this token propagates
    // cooperatively to Task-spawned children via the factory (their
    // `collect_agent_turn_with_cancel` observes it). Each turn loop
    // resets it before `run_turn` so a prior Ctrl-C doesn't pre-cancel
    // the next turn.
    let repl_cancel = crate::cancel::CancelToken::new();
    let factory_snapshot =
        std::sync::Arc::new(std::sync::RwLock::new(crate::subagent::FactorySnapshot {
            system: system.clone(),
            tools: tool_registry.clone(),
            model: config.model.clone(),
            provider: provider.clone(),
        }));
    {
        let plugin_agent_dirs = crate::plugins::plugin_agent_dirs();
        let mut agent_defs =
            crate::agent_defs::AgentDefsConfig::load_with_extra(&plugin_agent_dirs);
        agent_defs.apply_builtin_subagent_overrides(&config);
        let factory = Arc::new(ProductionAgentFactory {
            snapshot: factory_snapshot.clone(),
            max_iterations: config.max_iterations,
            max_depth: crate::subagent::DEFAULT_MAX_DEPTH,
            max_tokens: config.max_tokens,
            agent_defs: agent_defs.clone(),
            approver: approver.clone(),
            permission_mode: perm_mode,
            // I1: propagate the CLI cancel token so Ctrl-C reaches a
            // runaway subagent (the parent turn is already cut by the
            // loop's select!/drop). GUI passes its worker token the same way.
            cancel: Some(repl_cancel.clone()),
            hooks: Some(hooks_arc.clone()),
        });
        let subagent_arc: Arc<dyn crate::tools::Tool> = Arc::new(
            SubAgentTool::new(factory)
                .with_depth(0)
                .with_agent_defs(agent_defs),
        );
        tool_registry.register(subagent_arc.clone());
        // WorkflowRun: model-callable wrapper around the `/workflow
        // run` slash command. Captures the live provider + current
        // model so the workflow author sees the same engine as the
        // calling agent. `subagent_arc` is threaded in so scripts'
        // `thclaws.subagent(...)` calls dispatch to the Task tool the
        // REPL just registered.
        tool_registry.register(Arc::new(crate::tools::WorkflowRunTool::new(
            provider.clone(),
            config.model.clone(),
            Some(subagent_arc),
        )));
        // See the print-mode note: the filter runs once before the Task
        // factory snapshot and once here, or these two escape it (#221).
        tool_registry.apply_filter(
            config.allowed_tools.as_deref(),
            config.disallowed_tools.as_deref(),
            &keep,
        );
    }

    // Task and WorkflowRun are registered AFTER the filter above — which
    // is deliberate (the subagent must inherit the already-filtered
    // base_tools, see M6.33 SUB3) but left these two exempt from the
    // operator's own restriction. `--allowed-tools ''` still handed the
    // model both, and in one-shot print mode a turn spent calling one is
    // a turn that produces no text: `scripts/changelog-stub.sh` came
    // back empty three releases running. Re-apply the lists to just
    // these names, after the fact.
    for name in ["Task", "WorkflowRun"] {
        if !tool_passes_filters(
            name,
            config.allowed_tools.as_deref(),
            config.disallowed_tools.as_deref(),
        ) {
            tool_registry.remove(name);
        }
    }

    // If a team exists, inject lead coordination rules into the system prompt.
    // This tells the lead to delegate work to teammates instead of doing it itself.
    if team_enabled && team_agent_name.is_none() {
        let team_config_path = crate::team::Mailbox::default_dir().join("config.json");
        if team_config_path.exists() {
            if let Ok(team_cfg) = crate::team::TeamConfig::load(&team_config_path) {
                let members: Vec<String> = team_cfg
                    .members
                    .iter()
                    .map(|m| {
                        if m.role.is_empty() {
                            m.name.clone()
                        } else {
                            format!("{} ({})", m.name, m.role)
                        }
                    })
                    .collect();
                let mut lead_text = crate::prompts::render_named(
                    "lead",
                    crate::prompts::defaults::LEAD,
                    &[("members", &members.join(", "))],
                );
                lead_text.push_str(&crate::team::mode_prompt(
                    &crate::team::Mailbox::default_dir(),
                    true,
                ));
                system.push_str(&lead_text);
                // Track so refresh_repl_system_prompt re-applies the
                // lead rules after any mid-session rebuild.
                system_addendum.push_str(&lead_text);
            }
        }
    }

    // M6.20 BUG H1: `perm_mode` and `approver` are defined above the
    // factory block so subagents inherit the same gate.
    let mut agent = Agent::new(
        provider,
        tool_registry.clone(),
        config.model.clone(),
        system.clone(),
    )
    .with_max_iterations(config.max_iterations)
    .with_max_tokens(config.max_tokens)
    .with_thinking_budget(config.thinking_budget)
    .with_browser_fast_steps(config.browser_fast_steps)
    .with_permission_mode(perm_mode)
    .with_ask_tools(config.ask_tools.clone().unwrap_or_default())
    .with_approver(approver.clone())
    .with_hooks(hooks_arc.clone());

    let session_store = SessionStore::default_path().map(SessionStore::new);
    let mut session = Session::new(&config.model, cwd.to_string_lossy());

    // Resume session from --resume flag.
    if let Some(ref resume_id) = config.resume_session {
        if let Some(ref store) = session_store {
            let loaded = if resume_id == "last" {
                store.latest().ok().flatten()
            } else {
                store.load(resume_id).ok()
            };
            if let Some(s) = loaded {
                agent.set_history(s.messages.clone());
                // Rehydrate the provider-side session id so the SDK
                // subprocess resumes its server-side conversation
                // on the first `--resume <uuid>` call instead of
                // starting fresh. Mirrors shared_session.rs's load
                // path — without this, CLI `/resume` lost SDK
                // history the same way GUI /load did pre-fix.
                agent
                    .provider()
                    .set_provider_session_id(s.provider_session_id.clone());
                session = s;
                println!(
                    "{COLOR_DIM}resumed session {} ({} messages){COLOR_RESET}",
                    session.id,
                    session.messages.len()
                );
            } else {
                println!(
                    "{COLOR_YELLOW}session not found: {resume_id} — starting fresh{COLOR_RESET}"
                );
            }
        }
    } else if let Some(ref store) = session_store {
        // No explicit --resume. Reuse the most-recent session if it's
        // still empty rather than leaving yet another empty file behind
        // each launch (a non-empty latest is left alone, so we still land
        // on a clean session). The reused one takes the current model.
        if let Ok(Some(mut empty)) = store.reuse_empty_latest() {
            empty.model = config.model.clone();
            session = empty;
        }
    }

    let perm_label = if config.permissions == "auto" {
        "auto"
    } else {
        "ask"
    };
    let v = crate::version::info();
    let dirty_tag = if v.git_dirty { "+dirty" } else { "" };
    let brand = crate::branding::current();
    if team_agent_name.is_none() {
        println!("\n{COLOR_CYAN}{}{COLOR_RESET}", brand.banner_text);
        println!();
    }
    println!(
        "{COLOR_BOLD}{} {}{COLOR_RESET} {COLOR_DIM}({}{}) — model: {} · permissions: {} · session: {}{COLOR_RESET}",
        brand.name, v.version, v.git_sha, dirty_tag, config.model, perm_label, session.id
    );
    if let Some(ref name) = team_agent_name {
        println!(
            "{COLOR_DIM}Running as team agent '{name}' — polling inbox for messages{COLOR_RESET}"
        );
    } else {
        println!("{COLOR_DIM}Type /help for commands, /quit to exit.{COLOR_RESET}");
        // Yesterday's answer, read from a file — startup never waits on the
        // network for this. The refresh below is for the next launch.
        if let Some(up) = crate::update_check::cached() {
            println!(
                "{COLOR_DIM}A newer {} is out: {} → {}  ({}){COLOR_RESET}",
                brand.name, v.version, up.version, up.url
            );
        }
        tokio::spawn(async { crate::update_check::refresh().await });
    }

    // ── Team agent mode: inject rules + poll inbox ────────────────────
    if let Some(ref agent_name) = team_agent_name {
        // Load agent definition from .thclaws/agents/ + plugin-contributed
        // dirs if available.
        let plugin_agent_dirs = crate::plugins::plugin_agent_dirs();
        let mut agent_defs =
            crate::agent_defs::AgentDefsConfig::load_with_extra(&plugin_agent_dirs);
        agent_defs.apply_builtin_subagent_overrides(&config);
        if let Some(def) = agent_defs.get(agent_name) {
            if !def.instructions.is_empty() {
                let role_text = format!(
                    "\n\n# Agent Role: {}\n{}\n",
                    def.description, def.instructions
                );
                agent.append_system(&role_text);
                // Keep local `system` in sync with agent.system so a
                // model swap (line ~5713) preserves the role on its
                // `Agent::new(... system.clone())`. Also track in
                // system_addendum so refresh_repl_system_prompt
                // re-applies after rebuilding.
                system.push_str(&role_text);
                system_addendum.push_str(&role_text);
            }
        }

        // Build team member list from config.
        let team_members_info = {
            let td = std::env::var("THCLAWS_TEAM_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| crate::team::Mailbox::default_dir());
            let config_path = td.join("config.json");
            crate::team::TeamConfig::load(&config_path)
                .ok()
                .map(|cfg| {
                    let members: Vec<String> = cfg
                        .members
                        .iter()
                        .map(|m| {
                            if m.role.is_empty() {
                                format!("- {}", m.name)
                            } else {
                                format!("- {} ({})", m.name, m.role)
                            }
                        })
                        .collect();
                    format!("- lead (team coordinator)\n{}", members.join("\n"))
                })
                .unwrap_or_else(|| "- lead (team coordinator)".into())
        };

        // Worktree context for shared-vs-isolated writes.
        let in_worktree = std::env::var("THCLAWS_IN_WORKTREE").ok().as_deref() == Some("1");
        let project_root = std::env::var("THCLAWS_PROJECT_ROOT").unwrap_or_else(|_| {
            std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });
        let worktree_rules = if in_worktree {
            crate::prompts::render_named(
                "worktree",
                crate::prompts::defaults::WORKTREE,
                &[("agent_name", agent_name), ("project_root", &project_root)],
            )
        } else {
            String::new()
        };

        let cwd_str = std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        // Inject team communication rules (matches Claude Code's TEAMMATE_SYSTEM_PROMPT_ADDENDUM).
        let mut team_rules = crate::prompts::render_named(
            "agent_team",
            crate::prompts::defaults::AGENT_TEAM,
            &[
                ("agent_name", agent_name),
                ("team_members_info", &team_members_info),
                ("cwd", &cwd_str),
                ("project_root", &project_root),
                ("worktree_rules", &worktree_rules),
            ],
        );
        team_rules.push_str(&crate::team::mode_prompt(
            &std::env::var("THCLAWS_TEAM_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| crate::team::Mailbox::default_dir()),
            false,
        ));
        agent.append_system(&team_rules);
        // Mirror role-text comment above: keep local `system` and
        // system_addendum in sync with agent.system so model swap +
        // refresh both preserve the team coordination rules.
        system.push_str(&team_rules);
        system_addendum.push_str(&team_rules);
        let team_dir = std::env::var("THCLAWS_TEAM_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| crate::team::Mailbox::default_dir());
        let mailbox = crate::team::Mailbox::new(team_dir.clone());
        mailbox.init_agent(agent_name).unwrap_or(());

        // Output log file for GUI Team tab to read.
        // Append: SpawnTeammate truncated it, and anything the process wrote
        // to stderr before this point is already in it.
        let log_path = mailbox.output_log_path(agent_name);
        let mut log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok();

        // Helper: write to both stdout and log file.
        macro_rules! team_print {
            ($($arg:tt)*) => {{
                let s = format!($($arg)*);
                print!("{}", s);
                let _ = std::io::stdout().flush();
                if let Some(ref mut f) = log_file {
                    let _ = std::io::Write::write_all(f, crate::cloudgate::for_log(&s).as_bytes());
                    let _ = std::io::Write::flush(f);
                }
            }};
        }
        macro_rules! team_println {
            ($($arg:tt)*) => {{
                let s = format!($($arg)*);
                println!("{}", s);
                if let Some(ref mut f) = log_file {
                    let _ = std::io::Write::write_all(f, crate::cloudgate::for_log(&s).as_bytes());
                    let _ = std::io::Write::write_all(f, b"\n");
                    let _ = std::io::Write::flush(f);
                }
            }};
        }

        // Set initial status.
        let _ = mailbox.write_status(agent_name, "idle", None);
        team_println!("[{agent_name}] waiting for messages...");

        let poll_ms = crate::team::POLL_INTERVAL_MS;
        // Wall-clock cap on a single teammate turn. A teammate runs headless
        // (never receives SIGINT), so without this a chain of slow tools can
        // occupy one "turn" for many minutes and look hung. Generous, bounded.
        const TEAMMATE_TURN_BUDGET: std::time::Duration = std::time::Duration::from_secs(600);
        let mut pending_queue: std::collections::VecDeque<crate::team::TeamMessage> =
            std::collections::VecDeque::new();
        // ids read into pending_queue but not yet marked read on disk, so the
        // next poll's read_unread doesn't re-push them. mark-as-read is
        // deferred until a message's turn finishes (at-least-once delivery: a
        // crash mid-turn re-delivers rather than silently dropping the work).
        let mut in_flight: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Soft retry counter for tasks left un-completed.
        // Tasks this teammate's model may not see (closed-collection text): it
        // leaves them for a teammate on a local model instead of re-claiming.
        let mut closed_refused: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut task_retries: std::collections::HashMap<String, u8> =
            std::collections::HashMap::new();

        // Drain any AbortTurn protocol message (marks it read); true if found.
        // The only way to interrupt a headless teammate mid-turn.
        fn poll_abort_request(mailbox: &crate::team::Mailbox, agent: &str) -> bool {
            let unread = mailbox.read_unread(agent).unwrap_or_default();
            let abort_ids: Vec<String> = unread
                .iter()
                .filter(|m| {
                    matches!(
                        crate::team::parse_protocol_message(m.content()),
                        Some(crate::team::ProtocolMessage::AbortTurn { .. })
                    )
                })
                .map(|m| m.id.clone())
                .collect();
            if abort_ids.is_empty() {
                false
            } else {
                let _ = mailbox.mark_as_read(agent, &abort_ids);
                true
            }
        }

        loop {
            // Reclaim tasks stranded InProgress by a crashed/stopped peer.
            let _ = mailbox.reap_stale_tasks();

            // 1. Read unread; DEFER mark-as-read until each msg is handled.
            let unread = mailbox.read_unread(agent_name).unwrap_or_default();
            for msg in unread {
                if in_flight.contains(&msg.id) {
                    continue; // already queued, awaiting its turn
                }
                if let Some(proto) = crate::team::parse_protocol_message(msg.content()) {
                    match proto {
                        crate::team::ProtocolMessage::ShutdownRequest { from } => {
                            let _ = mailbox.mark_as_read(agent_name, &[msg.id.clone()]);
                            let has_active_task = mailbox
                                .task_queue()
                                .list(Some(crate::team::TaskStatus::InProgress))
                                .unwrap_or_default()
                                .iter()
                                .any(|t| t.owner.as_deref() == Some(agent_name));
                            if !pending_queue.is_empty() || has_active_task {
                                team_println!(
                                    "[{agent_name}] shutdown rejected — still have unfinished work"
                                );
                                let reject = serde_json::to_string(
                                    &crate::team::ProtocolMessage::ShutdownRejected {
                                        from: agent_name.to_string(),
                                        reason: "still have unfinished tasks".into(),
                                    },
                                )
                                .unwrap_or_default();
                                let _ = mailbox.write_to_mailbox(
                                    &from,
                                    crate::team::TeamMessage::new(agent_name, &reject),
                                );
                            } else {
                                team_println!("[{agent_name}] shutdown approved — exiting");
                                let approve = serde_json::to_string(
                                    &crate::team::ProtocolMessage::ShutdownApproved {
                                        from: agent_name.to_string(),
                                    },
                                )
                                .unwrap_or_default();
                                let _ = mailbox.write_to_mailbox(
                                    &from,
                                    crate::team::TeamMessage::new(agent_name, &approve),
                                );
                                let _ = mailbox.write_status(agent_name, "stopped", None);
                                return Ok(());
                            }
                        }
                        // AbortTurn while idle = nothing to abort; just ack.
                        crate::team::ProtocolMessage::AbortTurn { .. } => {
                            let _ = mailbox.mark_as_read(agent_name, &[msg.id.clone()]);
                        }
                        // Other protocol messages (idle/shutdown replies) must
                        // NOT be silently dropped — surface them to the model.
                        _ => {
                            team_println!(
                                "[{agent_name}] note from '{}': {}",
                                msg.from,
                                msg.content()
                            );
                            in_flight.insert(msg.id.clone());
                            pending_queue.push_back(msg);
                        }
                    }
                } else {
                    in_flight.insert(msg.id.clone());
                    pending_queue.push_back(msg);
                }
            }

            // 2. If no messages, try claiming a task from the queue.
            let mut claimed_task_id: Option<String> = None;
            if pending_queue.is_empty() {
                let tq = mailbox.task_queue();
                if let Ok(Some(task)) = tq.claim_next_except(agent_name, &closed_refused) {
                    team_println!("[{agent_name}] claimed task #{}: {}", task.id, task.subject);
                    claimed_task_id = Some(task.id.clone());
                    let synthetic = crate::team::TeamMessage::new(
                        "task-queue",
                        &format!(
                            "[Task #{} — {}]\n\n{}\n\nWhen done, use TeamTaskComplete with task_id=\"{}\".",
                            task.id, task.subject, task.description, task.id
                        ),
                    );
                    pending_queue.push_back(synthetic);
                }
            }

            // 3. Process one message from the queue.
            if let Some(msg) = pending_queue.pop_front() {
                let summary = msg.summary.as_deref().unwrap_or("");
                let prompt = format!(
                    "<teammate_message from=\"{}\" summary=\"{}\">\n{}\n</teammate_message>",
                    msg.from,
                    summary,
                    msg.content()
                );
                team_println!("\n[{agent_name}] received from '{}'", msg.from);

                let _ = mailbox.write_status(agent_name, "working", Some(&msg.id));
                let mut last_heartbeat = std::time::Instant::now();
                let turn_start = std::time::Instant::now();
                let turn_deadline = tokio::time::Instant::now() + TEAMMATE_TURN_BUDGET;
                let mut team_active_tools: std::collections::HashMap<
                    String,
                    crate::tool_display::ActiveToolDisplay,
                > = std::collections::HashMap::new();
                let mut turn_errored: Option<String> = None;
                let mut capped = false;
                let mut aborted = false;

                // Run the agent turn.
                repl_cancel.reset();
                crate::gateway_turn::set_session(&session.id);
                let mut stream = Box::pin(agent.run_turn(prompt));
                loop {
                    let heartbeat_delay =
                        crate::tool_display::next_heartbeat_delay(&team_active_tools);
                    let ev = tokio::select! {
                        ev = stream.next() => ev,
                        _ = tokio::signal::ctrl_c() => {
                            team_println!("\n[cancelled]");
                            repl_cancel.cancel();
                            drop(stream);
                            aborted = true;
                            break;
                        }
                        _ = tokio::time::sleep_until(turn_deadline) => {
                            team_println!(
                                "\n[{agent_name}] turn exceeded {}s budget — aborting",
                                TEAMMATE_TURN_BUDGET.as_secs()
                            );
                            repl_cancel.cancel();
                            drop(stream);
                            aborted = true;
                            break;
                        }
                        _ = tokio::time::sleep(heartbeat_delay) => {
                            if let Some(id) = crate::tool_display::oldest_due_heartbeat(&team_active_tools).map(|(k, _)| k.clone()) {
                                if let Some(td) = team_active_tools.get_mut(&id) {
                                    team_println!("\n{}", crate::tool_display::format_tool_heartbeat(&td.label, td.elapsed()));
                                    td.last_heartbeat_at = std::time::Instant::now();
                                }
                            }
                            // Keep the lead's liveness view fresh while busy.
                            if last_heartbeat.elapsed().as_secs() >= 5 {
                                let _ = mailbox.write_status(agent_name, "working", None);
                                last_heartbeat = std::time::Instant::now();
                            }
                            // Cooperative cancel (headless teammate gets no SIGINT).
                            if poll_abort_request(&mailbox, agent_name) {
                                team_println!("\n[{agent_name}] abort requested — cancelling turn");
                                repl_cancel.cancel();
                                drop(stream);
                                aborted = true;
                                break;
                            }
                            continue;
                        }
                    };
                    let Some(ev) = ev else { break };
                    match ev {
                        Ok(AgentEvent::Text(s)) => {
                            team_print!("{s}");
                            if last_heartbeat.elapsed().as_secs() >= 30 {
                                let _ = mailbox.write_status(agent_name, "working", None);
                                last_heartbeat = std::time::Instant::now();
                            }
                        }
                        Ok(AgentEvent::ToolCallStart {
                            id, name, input, ..
                        }) => {
                            let label = crate::tool_display::tool_label(&name, &input);
                            team_active_tools.insert(
                                id,
                                crate::tool_display::ActiveToolDisplay::new(label.clone()),
                            );
                            team_print!("\n[tool: {label}]");
                        }
                        Ok(AgentEvent::ToolCallResult { id, output, .. }) => {
                            let dur = team_active_tools.remove(&id).map(|t| t.elapsed());
                            let dur_str = dur
                                .map(|d| format!(" {}", crate::tool_display::format_duration(d)))
                                .unwrap_or_default();
                            team_println!(
                                "{}",
                                if output.is_ok() {
                                    format!(" ✓{dur_str}")
                                } else {
                                    format!(" ✗{dur_str}")
                                }
                            );
                            let _ = mailbox.write_status(agent_name, "working", None);
                            last_heartbeat = std::time::Instant::now();
                        }
                        Ok(AgentEvent::Done { usage, stop_reason }) => {
                            capped = stop_reason.as_deref() == Some("max_iterations");
                            // Record teammate usage to project's .thclaws/usage/.
                            // Use team_dir parent to find project root (team_dir is absolute).
                            let project_root = team_dir.parent().unwrap_or(&team_dir);
                            let provider_name = config.detect_provider().unwrap_or("unknown");
                            let tracker =
                                crate::usage::UsageTracker::new(project_root.join("usage"));
                            tracker.record(provider_name, &config.model, &usage);
                            crate::usage::append_usage_ledger(
                                project_root,
                                "main",
                                provider_name,
                                &config.model,
                                &usage,
                            );
                            team_println!(
                                "\n[tokens: {} · {}]",
                                usage.tokens_note(),
                                format_duration(turn_start.elapsed())
                            );
                        }
                        Err(e) => {
                            // F5: do NOT swallow provider/config errors — they
                            // would otherwise be reported to the lead as a
                            // clean "finished", and the work silently lost.
                            team_println!("\n[{agent_name}] turn error: {e}");
                            turn_errored = Some(e.to_string());
                        }
                        _ => {}
                    }
                }
                team_println!("");

                // This message's turn ran — mark it read (consume it) and drop
                // it from in_flight so it isn't re-pushed next poll.
                let _ = mailbox.mark_as_read(agent_name, &[msg.id.clone()]);
                in_flight.remove(&msg.id);

                let tq = mailbox.task_queue();
                if let Some(err) = turn_errored {
                    // Failure: tell the lead and release any claimed task so it
                    // isn't stranded under an erroring teammate.
                    let _ = mailbox.write_status(agent_name, "error", None);
                    if let Some(tid) = &claimed_task_id {
                        let _ = tq.release(tid);
                        if crate::cloudgate::is_refusal(&err) {
                            closed_refused.insert(tid.clone());
                        }
                    }
                    let note = crate::team::make_failure_notification(
                        agent_name,
                        &format!("turn failed: {err}"),
                    );
                    let _ = mailbox
                        .write_to_mailbox("lead", crate::team::TeamMessage::new(agent_name, &note));
                } else if aborted || capped {
                    // Gave up mid-task: release it and tell the lead it's
                    // incomplete (so it re-drives rather than assuming success).
                    let _ = mailbox.write_status(agent_name, "idle", None);
                    if let Some(tid) = &claimed_task_id {
                        let _ = tq.release(tid);
                    }
                    let reason = if capped {
                        "hit max_iterations — incomplete"
                    } else {
                        "turn aborted (time/abort budget) — incomplete"
                    };
                    let note = crate::team::make_blocked_notification(
                        agent_name,
                        claimed_task_id.as_deref(),
                        reason,
                    );
                    let _ = mailbox
                        .write_to_mailbox("lead", crate::team::TeamMessage::new(agent_name, &note));
                } else {
                    // Clean finish.
                    let _ = mailbox.write_status(agent_name, "idle", None);
                    if let Some(tid) = &claimed_task_id {
                        let still_owns = tq
                            .get(tid)
                            .ok()
                            .flatten()
                            .map(|t| {
                                t.status == crate::team::TaskStatus::InProgress
                                    && t.owner.as_deref() == Some(agent_name)
                            })
                            .unwrap_or(false);
                        if still_owns {
                            // Turn ended without TeamTaskComplete — release so
                            // it can be retried/reassigned (else the busy-check
                            // wedges this teammate forever).
                            let n = task_retries.entry(tid.clone()).or_insert(0);
                            *n += 1;
                            let summary = if *n >= 3 {
                                "did not complete after retries — released for reassignment"
                            } else {
                                "turn ended without TeamTaskComplete — released to retry"
                            };
                            let _ = tq.release(tid);
                            let note = crate::team::make_blocked_notification(
                                agent_name,
                                Some(tid),
                                summary,
                            );
                            let _ = mailbox.write_to_mailbox(
                                "lead",
                                crate::team::TeamMessage::new(agent_name, &note),
                            );
                        } else {
                            // Completed — TeamTaskComplete already notified the lead.
                            task_retries.remove(tid);
                        }
                    }
                    // F26: a plain reply turn (no claimed task) sends NO
                    // content-free idle notification — that was the lead<->
                    // teammate ping-pong source. The teammate replies via
                    // SendMessage if it has something to say; otherwise it
                    // settles to quiet.
                }
            } else {
                // Nothing to do — update heartbeat and poll.
                let _ = mailbox.write_status(agent_name, "idle", None);
                tokio::time::sleep(tokio::time::Duration::from_millis(poll_ms)).await;
            }
        }
    }

    // Lead output log — always active so the GUI Team tab can show lead's output.
    // Only the output log + status are created; the full team (inboxes, config)
    // is created by TeamCreate, not here.
    let lead_mb = crate::team::Mailbox::new(crate::team::Mailbox::default_dir());
    let lead_log_path = lead_mb.output_log_path("lead");
    if let Some(parent) = lead_log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = lead_mb.write_status("lead", "active", None);
    let lead_log: std::sync::Arc<std::sync::Mutex<Option<std::fs::File>>> =
        std::sync::Arc::new(std::sync::Mutex::new(
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&lead_log_path)
                .ok(),
        ));

    // Helper: write to lead's output log (for Team tab in GUI).
    macro_rules! lead_log {
        ($($arg:tt)*) => {{
            let s = format!($($arg)*);
            if let Ok(mut guard) = lead_log.lock() {
                if let Some(ref mut f) = *guard {
                    let _ = std::io::Write::write_all(f, crate::cloudgate::for_log(&s).as_bytes());
                    let _ = std::io::Write::flush(f);
                }
            }
        }};
    }

    // Background task: poll lead's inbox (1s interval). Only runs when the
    // team feature is enabled; otherwise the channel stays idle forever and
    // the select! arm is effectively a no-op.
    let (inbox_tx, mut inbox_rx) =
        tokio::sync::mpsc::unbounded_channel::<Vec<crate::team::TeamMessage>>();
    // M6.29: /loop fires lines back into the readline loop via this
    // channel. The loop task pushes; the readline select! arm pulls.
    let (cli_input_tx, mut cli_input_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut active_loop_handle: Option<tokio::task::AbortHandle> = None;
    let mut active_loop_body: Option<String> = None;
    if team_enabled {
        // Absolute team dir (not the relative default) so a mid-session
        // ChangeCwd doesn't make this long-lived poller read a different
        // project's inbox than the one teammates write to.
        let mailbox = crate::team::Mailbox::new(crate::team::resolved_team_dir());
        tokio::spawn(async move {
            loop {
                // Lead heartbeat so teammates / staleness checks can tell a
                // live lead from a crashed one.
                let _ = mailbox.write_status("lead", "active", None);
                let unread = mailbox.read_unread("lead").unwrap_or_default();
                if !unread.is_empty() {
                    let ids: Vec<String> = unread.iter().map(|m| m.id.clone()).collect();
                    // M6.34 TEAM5: send THEN mark-as-read so a
                    // closed channel doesn't silently lose messages.
                    if inbox_tx.send(unread).is_ok() {
                        let _ = mailbox.mark_as_read("lead", &ids);
                    }
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(
                    crate::team::POLL_INTERVAL_MS,
                ))
                .await;
            }
        });
    }

    // Shared readline editor for spawn_blocking calls. Helper enables
    // Tab-completion of slash commands plus inline ghost-text hints
    // (see `crate::cli_completer`). Default Circular completion: Tab
    // cycles through matches; the Hinter shows a dim suggestion after
    // the cursor that Right-arrow accepts.
    let mut rl: rustyline::Editor<
        crate::cli_completer::SlashCompleter,
        rustyline::history::DefaultHistory,
    > = rustyline::Editor::with_config(readline_config())
        .map_err(|e| Error::Agent(format!("readline init: {e}")))?;
    rl.set_helper(Some(crate::cli_completer::SlashCompleter));
    // Grapheme-aware Backspace: one press deletes a whole cluster, so
    // Thai/Lao/Hindi/Arabic combining marks (and emoji ZWJ runs) aren't
    // orphaned a codepoint at a time. thClaws#126.
    rl.bind_sequence(
        rustyline::KeyEvent(rustyline::KeyCode::Backspace, rustyline::Modifiers::NONE),
        rustyline::EventHandler::Conditional(Box::new(GraphemeBackspace)),
    );
    let rl_mutex = std::sync::Arc::new(std::sync::Mutex::new(rl));

    // M6.39.2: track which research jobs we've already announced as
    // complete, so the auto-notification on the next REPL prompt fires
    // exactly once per job. Cleared only by process restart — terminal
    // jobs stay in the manager until pruned, but each is announced once.
    let mut notified_research: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Accumulated USD cost for this REPL session. Computed via the
    // model catalogue after every AgentEvent::Done and shown alongside
    // the per-turn token counts. `/cost reset` zeroes it.
    let mut session_cost_usd: f64 = 0.0;
    // The session `session_cost_usd` belongs to; a `/load` or `/new`
    // restarts it from that session's recorded turn costs.
    let mut session_cost_for = String::new();

    // Cardputer cost-display bridge — best-effort BLE central that
    // streams `session_cost_usd` to a `thClaws-Cost-*` peripheral and
    // takes reset notifications back when the user hits Backspace on
    // the device. Feature-gated so headless CI / GUI-only builds don't
    // pull in btleplug. The handle stays alive for the REPL's lifetime;
    // dropping it on Ctrl-C / quit terminates the background task.
    #[cfg(feature = "cost_bridge")]
    let mut cost_bridge = crate::cost_bridge::spawn();

    // Helper: process team inbox messages and run agent turn.
    macro_rules! process_team_messages {
        ($msgs:expr) => {{
            let mut regular = Vec::new();
            for msg in &$msgs {
                if let Some(proto) = crate::team::parse_protocol_message(msg.content()) {
                    match proto {
                        crate::team::ProtocolMessage::IdleNotification {
                            ref from, ref completed_task_id, ref completed_status, ref summary, ..
                        } => {
                            let task_info = completed_task_id.as_ref()
                                .map(|id| format!(" (task #{id})"))
                                .unwrap_or_default();
                            let sum = summary.as_deref().unwrap_or("");
                            println!(
                                "\n{COLOR_CYAN}[{from} is idle{task_info}]{COLOR_RESET} {COLOR_DIM}{sum}{COLOR_RESET}"
                            );
                            lead_log!("\n{COLOR_CYAN}[{from} is idle{task_info}]{COLOR_RESET} {COLOR_DIM}{sum}{COLOR_RESET}\n");
                            // F26: only run a lead turn for ACTIONABLE idles (a
                            // completed task, or a blocked/failed status). A
                            // content-free "available" idle just prints —
                            // feeding it as a turn caused an unbounded
                            // lead<->teammate ping-pong with no convergence.
                            if completed_task_id.is_some() || completed_status.is_some() {
                                regular.push(msg);
                            }
                        }
                        crate::team::ProtocolMessage::ShutdownApproved { ref from } => {
                            println!(
                                "\n{COLOR_CYAN}[{from} shutdown approved — stopped]{COLOR_RESET}"
                            );
                            lead_log!("\n{COLOR_CYAN}[{from} shutdown approved — stopped]{COLOR_RESET}\n");
                            regular.push(msg);
                        }
                        crate::team::ProtocolMessage::ShutdownRejected { ref from, ref reason } => {
                            println!(
                                "\n{COLOR_YELLOW}[{from} shutdown rejected: {reason}]{COLOR_RESET}"
                            );
                            lead_log!("\n{COLOR_YELLOW}[{from} shutdown rejected: {reason}]{COLOR_RESET}\n");
                            regular.push(msg);
                        }
                        _ => {}
                    }
                } else {
                    let preview = msg.content().chars().take(300).collect::<String>();
                    println!(
                        "\n{COLOR_CYAN}[message from '{}']:{COLOR_RESET} {}",
                        msg.from, preview
                    );
                    lead_log!(
                        "\n{COLOR_CYAN}[message from '{}']:{COLOR_RESET} {}\n",
                        msg.from, preview
                    );
                    regular.push(msg);
                }
            }
            if !regular.is_empty() {
                let combined: Vec<String> = regular
                    .iter()
                    .map(|m| {
                        let summary = m.summary.as_deref().unwrap_or("");
                        format!(
                            "<teammate_message from=\"{}\" summary=\"{}\">\n{}\n</teammate_message>",
                            m.from, summary, m.content()
                        )
                    })
                    .collect();
                let team_prompt = combined.join("\n\n");
                println!("{COLOR_GREEN}");
                lead_log!("{COLOR_GREEN}");
                let _ = std::io::stdout().flush();
                repl_cancel.reset();
                crate::gateway_turn::set_session(&session.id);
                let mut stream = Box::pin(agent.run_turn(team_prompt));
                let mut last_was_thinking = false;
                let mut active_tools: std::collections::HashMap<String, crate::tool_display::ActiveToolDisplay> =
                    std::collections::HashMap::new();
                loop {
                    let heartbeat_delay = crate::tool_display::next_heartbeat_delay(&active_tools);
                    let ev = tokio::select! {
                        ev = stream.next() => ev,
                        _ = tokio::signal::ctrl_c() => {
                            println!("{COLOR_RESET}\n{COLOR_YELLOW}[cancelled]{COLOR_RESET}");
                            lead_log!("{COLOR_RESET}\n{COLOR_YELLOW}[cancelled]{COLOR_RESET}\n");
                            repl_cancel.cancel();
                            drop(stream);
                            break;
                        }
                        _ = tokio::time::sleep(heartbeat_delay) => {
                            if let Some(id) = crate::tool_display::oldest_due_heartbeat(&active_tools).map(|(k, _)| k.clone()) {
                                if let Some(td) = active_tools.get_mut(&id) {
                                    let hb = crate::tool_display::format_tool_heartbeat(&td.label, td.elapsed());
                                    println!("{COLOR_DIM}{hb}{COLOR_RESET}");
                                    lead_log!("{COLOR_DIM}{hb}{COLOR_RESET}\n");
                                    let _ = std::io::stdout().flush();
                                    td.last_heartbeat_at = std::time::Instant::now();
                                }
                            }
                            continue;
                        }
                    };
                    let Some(ev) = ev else { break };
                    match ev {
                        Ok(AgentEvent::Text(s)) => {
                            if last_was_thinking {
                                println!();
                                last_was_thinking = false;
                            }
                            print!("{s}");
                            lead_log!("{s}");
                            let _ = std::io::stdout().flush();
                        }
                        Ok(AgentEvent::Thinking(s)) => {
                            print!("\x1b[2;3m{s}\x1b[0m");
                            last_was_thinking = true;
                            let _ = std::io::stdout().flush();
                        }
                        Ok(AgentEvent::ToolCallStart { id, name, input, .. }) => {
                            last_was_thinking = false;
                            let label = crate::tool_display::tool_label(&name, &input);
                            active_tools.insert(id, crate::tool_display::ActiveToolDisplay::new(label.clone()));
                            print!(
                                "{COLOR_RESET}\n{COLOR_DIM}[tool: {label}]{COLOR_RESET}{COLOR_GREEN}"
                            );
                            lead_log!("{COLOR_RESET}\n{COLOR_DIM}[tool: {label}]{COLOR_RESET}");
                        }
                        Ok(AgentEvent::ToolCallResult { id, output, .. }) => {
                            let dur = active_tools.remove(&id).map(|t| t.elapsed());
                            let dur_str = dur
                                .map(|d| format!(" {}", crate::tool_display::format_duration(d)))
                                .unwrap_or_default();
                            let mark = if output.is_ok() { "✓" } else { "✗" };
                            let color = if output.is_ok() { COLOR_DIM } else { COLOR_YELLOW };
                            print!("{color} {mark}{dur_str}{COLOR_RESET}{COLOR_GREEN}");
                            lead_log!(" {color}{mark}{dur_str}{COLOR_RESET}\n{COLOR_GREEN}");
                        }
                        Ok(AgentEvent::ToolCallDenied { id, name, .. }) => {
                            let dur_str = active_tools.remove(&id)
                                .map(|t| format!(" {}", crate::tool_display::format_duration(t.elapsed())))
                                .unwrap_or_default();
                            print!(
                                "{COLOR_RESET}\n{COLOR_YELLOW}[denied: {name}{dur_str}]{COLOR_RESET}{COLOR_GREEN}"
                            );
                            lead_log!("{COLOR_RESET}\n{COLOR_YELLOW}[denied: {name}{dur_str}]{COLOR_RESET}\n{COLOR_GREEN}");
                        }
                        Ok(AgentEvent::Done { stop_reason, .. }) => {
                            print!("{COLOR_RESET}");
                            lead_log!("{COLOR_RESET}");
                            if let Some(reason) = stop_reason {
                                if reason == "max_iterations" {
                                    println!("\n{COLOR_YELLOW}[hit max_iterations]{COLOR_RESET}");
                                    lead_log!("\n{COLOR_YELLOW}[hit max_iterations]{COLOR_RESET}\n");
                                }
                            }
                            println!();
                            lead_log!("\n");
                        }
                        _ => {}
                    }
                }
                print!("{COLOR_RESET}");
                let _ = std::io::stdout().flush();
                if let Some(store) = &session_store {
                    session.sync(agent.history_snapshot());
                    let _ = store.save(&mut session);
                }
            }
        }};
    }

    // M6.35 HOOK2: fire session_start hook now that the agent + session
    // are both built and we're about to enter the readline loop. Pre-fix
    // the entire hooks subsystem was dead code; this is the first place
    // a CLI session_start hook ever runs.
    crate::hooks::fire_session(
        &hooks_arc,
        crate::hooks::HookEvent::SessionStart,
        &session.id,
        &config.model,
    );

    // F31: lead-side watchdog. The lead is otherwise purely event-driven on
    // its inbox, so a teammate that died silently (and whose SendMessage the
    // lead already issued) would hang coordination forever. This ticks every
    // 10s and surfaces any teammate whose heartbeat went stale, feeding the
    // lead a synthetic notice so it can respawn/reassign. Each unresponsive
    // episode is surfaced once (cleared when the teammate recovers).
    let watchdog_mb = crate::team::Mailbox::new(crate::team::resolved_team_dir());
    let mut team_watchdog = tokio::time::interval(tokio::time::Duration::from_secs(10));
    team_watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut warned_unresponsive: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    // F29: teammate messages that arrived DURING a lead turn (the turn's
    // stream borrows `agent`, so we can't run a follow-up turn inline). They
    // were already consumed from the channel + printed for visibility; we
    // process them at the top of the next loop iteration where `agent` is
    // free — so the lead reacts right after its turn instead of waiting for
    // the user to press Enter.
    let mut deferred_team: Vec<crate::team::TeamMessage> = Vec::new();

    // ── Normal interactive REPL ──────────────────────────────────────
    // Uses select! to race user input against team inbox messages so the
    // lead can respond to teammates without the user needing to press Enter.
    loop {
        // F29: process teammate messages buffered during the previous turn.
        // `agent` is free here (last turn's stream was dropped at the end of
        // the prior iteration), so a follow-up lead turn is safe.
        if !deferred_team.is_empty() {
            let deferred = std::mem::take(&mut deferred_team);
            process_team_messages!(deferred);
        }

        // Drain Cardputer reset notifications quietly — when the user
        // hits Backspace on the device we zero the session counter so
        // both displays stay in sync. Silent on purpose; the device
        // already shows the $0.0000 result and a CLI println here would
        // garble whatever the user is mid-typing into readline.
        #[cfg(feature = "cost_bridge")]
        while cost_bridge.rx_reset.try_recv().is_ok() {
            session_cost_usd = 0.0;
        }

        // M6.39.2: announce any research jobs that finished since the
        // last prompt (Done / Cancelled / Failed). Each id announced
        // once; subsequent prompts skip already-notified jobs.
        // A finished run may have attached its KMS on disk; pick that up so
        // the next /research and the system prompt see it.
        let _ = crate::config::ProjectConfig::sync_kms_active(&mut config);
        for j in crate::research::manager().list() {
            if !j.status.is_terminal() {
                continue;
            }
            if notified_research.contains(&j.id) {
                continue;
            }
            notified_research.insert(j.id.clone());
            match j.status {
                crate::research::JobStatus::Done => {
                    let path = j.result_page.as_deref().unwrap_or("(no path)");
                    println!(
                        "{COLOR_DIM}[research done: id={} → {}] {COLOR_RESET}query: {}",
                        j.id,
                        path,
                        truncate_for_repl(&j.query, 60),
                    );
                }
                crate::research::JobStatus::Cancelled => {
                    println!("{COLOR_DIM}[research cancelled: id={}]{COLOR_RESET}", j.id)
                }
                crate::research::JobStatus::Failed => {
                    let err = j.error.as_deref().unwrap_or("unknown");
                    println!(
                        "{COLOR_YELLOW}[research failed: id={}] {err}{COLOR_RESET}",
                        j.id
                    );
                }
                _ => {}
            }
        }

        // Spawn readline on a blocking thread so it doesn't block tokio.
        let rl_clone = rl_mutex.clone();
        let readline_task = tokio::task::spawn_blocking(move || {
            let mut rl = rl_clone.lock().unwrap();
            let Some(line) = read_line_with_retry(
                || rl.readline(REPL_PROMPT),
                |err| {
                    if !matches!(err, ReadlineError::WindowResized) {
                        eprintln!(
                            "{COLOR_YELLOW}Input error: {err}. Please try again.{COLOR_RESET}"
                        );
                        let _ = std::io::stderr().flush();
                    }
                },
            ) else {
                return None;
            };
            let trimmed = line.trim().to_string();
            if !trimmed.is_empty() {
                let _ = rl.add_history_entry(&trimmed);
            }
            Some(trimmed)
        });

        // Race readline against team inbox messages AND any active
        // /loop firings (M6.29: cli_input_rx delivers loop body lines
        // back into the readline path so the next iteration just
        // takes the next line).
        let mut line: String;
        tokio::pin!(readline_task);
        loop {
            tokio::select! {
                result = &mut readline_task => {
                    match result {
                        Ok(Some(l)) => { line = l; break; }
                        _ => {
                            // M6.35 HOOK2: fire session_end before tearing down.
                            crate::hooks::fire_session(
                                &hooks_arc,
                                crate::hooks::HookEvent::SessionEnd,
                                &session.id,
                                &config.model,
                            );
                            // M6.34 TEAM3: scoped to this lead's team_dir.
                            crate::team::kill_my_teammates();
                            crate::audit::shutdown();
                            println!("{COLOR_DIM}bye{COLOR_RESET}");
                            return Ok(());
                        }
                    }
                }
                Some(msgs) = inbox_rx.recv() => {
                    process_team_messages!(msgs);
                    print!("{COLOR_CYAN}{REPL_PROMPT}{COLOR_RESET}");
                    let _ = std::io::stdout().flush();
                }
                Some(loop_line) = cli_input_rx.recv() => {
                    println!(
                        "{COLOR_DIM}[loop fired]{COLOR_RESET} {loop_line}"
                    );
                    line = loop_line;
                    break;
                }
                _ = team_watchdog.tick(), if team_enabled => {
                    // F31: surface newly-unresponsive teammates so the lead
                    // can react instead of waiting on a dead inbox.
                    let mut newly: Vec<crate::team::TeamMessage> = Vec::new();
                    for s in watchdog_mb.all_status().unwrap_or_default() {
                        if s.agent == "lead" || s.status == "stopped" {
                            continue;
                        }
                        if s.is_stale() {
                            if warned_unresponsive.insert(s.agent.clone()) {
                                println!(
                                    "\n{COLOR_YELLOW}[watchdog: teammate '{}' is unresponsive — no heartbeat for >10s (status={})]{COLOR_RESET}",
                                    s.agent, s.status
                                );
                                newly.push(crate::team::TeamMessage::new(
                                    "watchdog",
                                    &format!(
                                        "Teammate '{}' is unresponsive (no heartbeat for over 10s, last status={}). It likely crashed or stalled — respawn it with SpawnTeammate or reassign its work.",
                                        s.agent, s.status
                                    ),
                                ));
                            }
                        } else {
                            // Recovered → allow a future episode to re-warn.
                            warned_unresponsive.remove(&s.agent);
                        }
                    }
                    if !newly.is_empty() {
                        process_team_messages!(newly);
                        print!("{COLOR_CYAN}{REPL_PROMPT}{COLOR_RESET}");
                        let _ = std::io::stdout().flush();
                    }
                }
            }
        }

        if line.is_empty() {
            continue;
        }

        // Immediate feedback: show spinner right after Enter. Gate on
        // TTY so piped / headless invocations don't accumulate ANSI
        // control bytes in their stdout (logs, redirected output, …).
        use std::io::IsTerminal as _;
        let early_spinner_shown = if std::io::stdout().is_terminal() {
            print!(
                "{}",
                crate::tool_display::format_thinking_spinner(std::time::Duration::ZERO, 0)
            );
            let _ = std::io::stdout().flush();
            true
        } else {
            false
        };

        // `!<cmd>` shell escape — user-initiated shell command, runs
        // through BashTool (sandbox cwd, non-interactive env, etc.)
        // and prints the output. Doesn't touch agent history. Mirrors
        // the GUI handle_line path in shared_session.rs.
        if let Some(cmd) = crate::shell_bang::parse_bang(&line) {
            if early_spinner_shown {
                print!("{}", crate::tool_display::clear_thinking_line());
            }
            println!("{COLOR_DIM}[!] {cmd}{COLOR_RESET}");
            match crate::shell_bang::run_bang_command(cmd).await {
                Ok(output) => {
                    if !output.is_empty() {
                        println!("{output}");
                    }
                }
                Err(e) => {
                    println!("{COLOR_YELLOW}{e}{COLOR_RESET}");
                }
            }
            continue;
        }

        // `/<name> [args]` shortcut — matches Claude Code's unified slash-
        // command UX. Resolution order (first match wins):
        //   1. Built-in slash commands (handled below by `parse_slash`).
        //   2. Installed skills (`/<skill-name>` → `Skill(name: …)`).
        //   3. Legacy prompt commands (Claude-Code-style `.md` templates).
        // Both skill and command paths rewrite `line` to a regular user
        // prompt so the turn pipeline below picks it up.
        if line.starts_with('/') {
            if let Some(SlashCommand::Unknown(what)) = parse_slash(&line) {
                let word = what.split_whitespace().next().unwrap_or("").to_string();
                let body = line.trim().strip_prefix('/').unwrap_or("").trim_start();
                let args = body.strip_prefix(&word).unwrap_or("").trim();

                if skill_names.contains(&word) {
                    // dev-plan/35 followup: shared rewrite-text helper
                    // so CLI and GUI / --serve speak the exact same
                    // skill-invocation prompt. CLI keeps its own
                    // `skill_names` snapshot for the lookup (kept in
                    // sync with `/skill install` handlers below); GUI
                    // queries `state.skill_store` live. Only the
                    // rewrite text is centralised.
                    println!("{COLOR_DIM}(/{word} → Skill(name: \"{word}\")){COLOR_RESET}");
                    line = make_skill_rewrite_prompt(&word, args);
                } else if let Some(cmd) = command_store.get(&word).cloned() {
                    println!(
                        "{COLOR_DIM}(/{word} → prompt from {}){COLOR_RESET}",
                        cmd.source.display()
                    );
                    line = cmd.render(args);
                }
            }

            // M6.29: `/goal continue` rewrite-before-match. Same shape
            // as KmsIngestSession — the slash command becomes the
            // user prompt for the next agent turn (the audit prompt
            // built from the embedded template + current goal state).
            // Auto-stops the loop on terminal goal status.
            if matches!(parse_slash(&line), Some(SlashCommand::GoalContinue)) {
                match crate::goal_state::current() {
                    Some(g) if g.status.is_terminal() => {
                        println!(
                            "{COLOR_DIM}/goal continue — goal already {} (last: {}){COLOR_RESET}",
                            g.status.as_str(),
                            g.last_message.as_deref().unwrap_or("(none)")
                        );
                        if let Some(h) = active_loop_handle.take() {
                            h.abort();
                            active_loop_body = None;
                            println!("{COLOR_DIM}loop auto-stopped{COLOR_RESET}");
                        }
                        continue;
                    }
                    Some(g) => {
                        println!(
                            "{COLOR_DIM}(/goal continue → audit prompt fired — iteration {}, {}s elapsed){COLOR_RESET}",
                            g.iterations_done.saturating_add(1),
                            g.time_used_secs(),
                        );
                        crate::goal_state::record_iteration(0);
                        line = crate::goal_state::build_audit_prompt(&g);
                        // After this loop iteration's agent turn finishes,
                        // we'll check goal_state for terminal status and
                        // auto-stop the loop. That check is below the
                        // turn pipeline (around the existing post-turn
                        // section); for now just rewrite line and fall
                        // through.
                    }
                    None => {
                        println!(
                            "{COLOR_YELLOW}/goal continue — no active goal. Try /goal start \"<objective>\".{COLOR_RESET}"
                        );
                        continue;
                    }
                }
            }

            // M6.28: `/kms ingest <name> $` rewrite-before-match. The
            // `$` source means "the current chat session"; instead of
            // dispatching to a synchronous handler, build a prompt
            // that tells the model to summarize history + call
            // KmsWrite. Same pattern as the skill / command rewrites
            // above — `line` becomes plain text so the slash match
            // below skips it and the agent turn runs naturally.
            if let Some(SlashCommand::KmsIngestSession { name, alias, force }) = parse_slash(&line)
            {
                if crate::kms::resolve(&name).is_some() {
                    let (page, source) = resolve_session_alias(
                        alias.as_deref(),
                        session.title.as_deref(),
                        &session.id,
                    );
                    println!(
                        "{COLOR_DIM}(/kms ingest {name} $ → page `{page}` — summarize and KmsWrite){COLOR_RESET}"
                    );
                    line = build_kms_ingest_session_prompt(&name, &page, source, force);
                }
                // If the KMS doesn't exist, leave `line` as the
                // original slash command — the slash match's
                // `KmsIngestSession` arm will print a clear error.
            }

            // `/kms dump <name> <text>` — same agent-loop rewrite.
            if let Some(SlashCommand::KmsDump { name, text }) = parse_slash(&line) {
                if crate::kms::resolve(&name).is_none() {
                    // KMS-not-found falls through to the slash dispatch
                    // arm which prints the error.
                } else if config.kms_active.is_empty() {
                    // KMS tools register only when kms_active is non-empty.
                    // Without that, the dump prompt's KmsWrite/KmsAppend
                    // calls would fail with "tool not found."
                    println!(
                        "{COLOR_YELLOW}/kms dump {name}: no KMS attached to this session. \
                         Run `/kms use {name}` first.{COLOR_RESET}"
                    );
                    continue;
                } else {
                    println!(
                        "{COLOR_DIM}(/kms dump {name} → routing {} char(s)){COLOR_RESET}",
                        text.len()
                    );
                    line = build_kms_dump_prompt(&name, &text);
                }
            }

            // `/kms html <name> [<output-dir>]` — same agent-loop
            // rewrite. The agent reads the KMS via tools, designs a
            // component vocabulary, and writes the result to the
            // workspace via the Write tool. Default output dir is
            // `./<name>-site`.
            if let Some(SlashCommand::KmsHtml { name, output_dir }) = parse_slash(&line) {
                if crate::kms::resolve(&name).is_none() {
                    // falls through to dispatch arm
                } else if config.kms_active.is_empty() {
                    println!(
                        "{COLOR_YELLOW}/kms html {name}: no KMS attached to this session. \
                         Run `/kms use {name}` first.{COLOR_RESET}"
                    );
                    continue;
                } else {
                    let cwd =
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                    let outdir_pb = match output_dir.as_deref() {
                        Some(p) if std::path::Path::new(p).is_absolute() => {
                            std::path::PathBuf::from(p)
                        }
                        Some(p) => cwd.join(p),
                        None => cwd.join(format!("{name}-site")),
                    };
                    let outdir_str = outdir_pb.to_string_lossy().to_string();
                    println!(
                        "{COLOR_DIM}(/kms html {name} → workspace site at {outdir_str}){COLOR_RESET}"
                    );
                    // KMS-HTML generation is a known long-running
                    // feature: the model designs a component
                    // vocabulary and writes a full site, frequently
                    // going silent mid-stream for minutes. Bypass the
                    // user's `stream_chunk_timeout_secs` setting for
                    // *this* turn only — the agent clears the slot
                    // when the turn ends.
                    agent.set_next_turn_chunk_timeout(
                        crate::providers::LONG_RUNNING_STREAM_CHUNK_TIMEOUT,
                    );
                    line = build_kms_html_prompt(&name, &outdir_str);
                }
            }

            // `/kms challenge <name> <idea>` — same agent-loop rewrite.
            if let Some(SlashCommand::KmsChallenge { name, idea }) = parse_slash(&line) {
                if crate::kms::resolve(&name).is_none() {
                    // falls through to dispatch arm
                } else if config.kms_active.is_empty() {
                    println!(
                        "{COLOR_YELLOW}/kms challenge {name}: no KMS attached to this session. \
                         Run `/kms use {name}` first.{COLOR_RESET}"
                    );
                    continue;
                } else {
                    println!(
                        "{COLOR_DIM}(/kms challenge {name} → red-team {} char(s)){COLOR_RESET}",
                        idea.len()
                    );
                    line = build_kms_challenge_prompt(&name, &idea);
                }
            }
        }

        if let Some(cmd) = parse_slash(&line) {
            if early_spinner_shown {
                print!("{}", crate::tool_display::clear_thinking_line());
                let _ = std::io::stdout().flush();
            }
            match cmd {
                SlashCommand::Help => println!("{}", render_help()),
                SlashCommand::Quit => break,
                SlashCommand::Clear => {
                    agent.clear_history();
                    // Rotate to a fresh session file — old conversation
                    // stays on disk under its previous id. Mirrors what
                    // GUI /clear (shell_dispatch.rs) and model-swap already
                    // do; without it the next sync() would clamp
                    // `last_saved_count` and silently skip the first
                    // post-clear turn from disk.
                    session = Session::new(&config.model, session.cwd.clone());
                    // Reset session-scoped trust state too — the previous
                    // conversation's "allow for this session" yolo flag
                    // and any persisted plan-mode state shouldn't leak
                    // into the cleared session. Pre-fix only model-swap
                    // reset these; plain /clear silently kept them.
                    crate::permissions::ApprovalSink::reset_session_flag(approver.as_ref());
                    crate::tools::plan_state::clear();
                    // ANSI: scrollback erase (\x1b[3J) + screen erase (\x1b[2J)
                    // + cursor home (\x1b[H). Matches what most terminals do
                    // for Cmd+K / `clear`. Makes the visible scrollback match
                    // the model's now-empty history.
                    print!("\x1b[3J\x1b[2J\x1b[H");
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    println!(
                        "{COLOR_DIM}history cleared (new session {}){COLOR_RESET}",
                        session.id
                    );
                }
                SlashCommand::History => {
                    let h = agent.history_snapshot();
                    println!("{COLOR_DIM}{} message(s) in history{COLOR_RESET}", h.len());
                    for (i, m) in h.iter().enumerate() {
                        println!(
                            "{COLOR_DIM}  [{i}] {:?} — {} block(s){COLOR_RESET}",
                            m.role,
                            m.content.len()
                        );
                    }
                }
                SlashCommand::Model(new_model) => {
                    if new_model.is_empty() {
                        let provider_name = config.detect_provider().unwrap_or("unknown");
                        println!(
                            "{COLOR_DIM}model: {} (provider: {}){COLOR_RESET}",
                            config.model, provider_name
                        );
                        continue;
                    }
                    // Resolve short aliases ("sonnet" → "claude-sonnet-4-6",
                    // "flash" → "gemini-2.5-flash", etc.) to the canonical
                    // model id. Otherwise we'd persist "sonnet" and hand it
                    // straight to the Anthropic API, which replies
                    // `not_found_error: model: sonnet`.
                    let resolved = crate::providers::ProviderKind::resolve_alias(&new_model);
                    if resolved != new_model {
                        println!("{COLOR_DIM}(alias '{new_model}' → '{resolved}'){COLOR_RESET}");
                    }
                    // Validate before mutating: build a candidate config and
                    // try to construct a provider. Then — if the provider
                    // supports listing — confirm the remote actually serves
                    // this model. Only commit on success so a typo leaves
                    // the previous state intact.
                    let mut candidate = config.clone();
                    candidate.model = resolved.clone();
                    let new_provider = match build_provider(&candidate) {
                        Ok(p) => p,
                        Err(e) => {
                            println!("{COLOR_YELLOW}{e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    match new_provider.list_models().await {
                        Ok(models) if !models.is_empty() => {
                            // `openrouter/fusion+` is a thClaws pseudo-model
                            // (build_provider maps it to the configured outer
                            // model + injected fusion tool). It never appears
                            // in OpenRouter's live /models list, so accept it
                            // explicitly instead of rejecting as "unknown".
                            let ok = resolved == crate::config::FUSION_PLUS_MODEL
                                || models.iter().any(|m| m.id == resolved);
                            if !ok {
                                println!(
                                    "{COLOR_YELLOW}unknown model '{resolved}' — try /models to see what's available{COLOR_RESET}"
                                );
                                continue;
                            }
                        }
                        // Empty list or unsupported list_models → accept the
                        // switch since we can't disprove the model. The
                        // Agent-SDK provider (local claude subprocess) doesn't
                        // implement listing.
                        _ => {}
                    }
                    // Snapshot the existing conversation BEFORE rebuilding the
                    // agent — we feed it back into the new agent so the user
                    // stays in the same chat thread across the provider swap.
                    // The JSONL log is the canonical history; whichever
                    // provider serves the next turn translates ContentBlocks
                    // to its own wire format (anthropic.rs serializes blocks
                    // directly; openai.rs maps ToolUse → tool_calls; etc.).
                    // Provider-specific blocks that don't map (e.g. Anthropic
                    // Thinking on a non-reasoning OpenAI model) are silently
                    // dropped per-provider — accepted tradeoff for the
                    // continuity. See thClaws/thClaws#142.
                    let history = agent.history_snapshot();
                    if let Some(store) = &session_store {
                        session.sync(history.clone());
                        if !session.messages.is_empty() {
                            if let Err(e) = store.save(&mut session) {
                                println!(
                                    "{COLOR_YELLOW}[autosave before model switch failed: {e}]{COLOR_RESET}"
                                );
                            }
                        }
                    }
                    config = candidate;
                    agent = Agent::new(
                        new_provider,
                        tool_registry.clone(),
                        config.model.clone(),
                        system.clone(),
                    )
                    .with_max_iterations(config.max_iterations)
                    .with_max_tokens(config.max_tokens)
                    .with_thinking_budget(config.thinking_budget)
        .with_browser_fast_steps(config.browser_fast_steps)
                    .with_permission_mode(perm_mode)
                    .with_approver(approver.clone())
                    .with_hooks(std::sync::Arc::new(config.hooks.clone()));
                    agent.set_history(history);
                    // Push the new model + provider into the factory
                    // snapshot so unpinned subagents spawned after the
                    // switch inherit the CURRENT model, not the boot one.
                    {
                        let mut snap = factory_snapshot
                            .write()
                            .unwrap_or_else(|e| e.into_inner());
                        snap.model = config.model.clone();
                        snap.provider = agent.provider().clone();
                    }
                    // Keep the same session id + JSONL file; just update the
                    // model label so the header reflects the active provider.
                    session.model = config.model.clone();
                    save_project_model(&config.model);
                    println!(
                        "{COLOR_DIM}model → {} (saved to .thclaws/settings.json; conversation preserved in session {}){COLOR_RESET}",
                        config.model, session.id
                    );
                }
                SlashCommand::Config { key, value } => {
                    println!("{COLOR_DIM}(session-only) {key} = {value}{COLOR_RESET}");
                }
                SlashCommand::Providers => {
                    use crate::providers::ProviderTier;
                    let current = config.detect_provider_kind().ok();
                    let locked = crate::shared::gateway_providers_locked();
                    let kinds = if locked {
                        println!("{COLOR_BOLD}Available on this deployment (through its gateway):{COLOR_RESET}");
                        match crate::providers::locked_sign_in_hint() {
                            Some(hint) => {
                                println!("{COLOR_YELLOW}{hint}{COLOR_RESET}");
                                crate::providers::locked_offered_providers()
                            }
                            None => crate::providers::locked_install_providers(&config),
                        }
                    } else {
                        ProviderKind::display_ordered()
                    };
                    let mut last_tier: Option<ProviderTier> = None;
                    for kind in kinds {
                        let tier = kind.tier();
                        if !locked && Some(tier) != last_tier {
                            let header = match tier {
                                ProviderTier::Featured => "Featured (gateway-routable):",
                                ProviderTier::Additional => "Additional (bring your own key):",
                            };
                            println!("{COLOR_BOLD}{header}{COLOR_RESET}");
                            last_tier = Some(tier);
                        }
                        let marker = if Some(kind) == current { "*" } else { " " };
                        println!(
                            "{COLOR_DIM}  {marker} {:<10} → {}{COLOR_RESET}",
                            kind.name(),
                            kind.default_model()
                        );
                    }
                }
                SlashCommand::Provider(name) => {
                    if name.is_empty() {
                        let current = config.detect_provider().unwrap_or("unknown");
                        println!(
                            "{COLOR_DIM}current provider: {current} (model: {}){COLOR_RESET}",
                            config.model
                        );
                        continue;
                    }
                    let Some(default_model) = default_model_for_provider(&name) else {
                        println!(
                            "{COLOR_YELLOW}unknown provider: {name} (try: anthropic, openai, gemini, ollama){COLOR_RESET}"
                        );
                        continue;
                    };
                    let mut candidate = config.clone();
                    candidate.model = default_model.to_string();
                    let new_provider = match build_provider(&candidate) {
                        Ok(p) => p,
                        Err(e) => {
                            println!("{COLOR_YELLOW}{e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    // Flush pending messages to the old session, then fork
                    // a fresh one for the new provider (same reason as
                    // `/model` — history built against provider A's schema
                    // may not survive being re-sent to provider B).
                    if let Some(store) = &session_store {
                        session.sync(agent.history_snapshot());
                        if !session.messages.is_empty() {
                            if let Err(e) = store.save(&mut session) {
                                println!(
                                    "{COLOR_YELLOW}[autosave before provider switch failed: {e}]{COLOR_RESET}"
                                );
                            }
                        }
                    }
                    config = candidate;
                    agent = Agent::new(
                        new_provider,
                        tool_registry.clone(),
                        config.model.clone(),
                        system.clone(),
                    )
                    .with_max_iterations(config.max_iterations)
                    .with_max_tokens(config.max_tokens)
                    .with_thinking_budget(config.thinking_budget)
        .with_browser_fast_steps(config.browser_fast_steps)
                    .with_permission_mode(perm_mode)
                    .with_approver(approver.clone())
                    .with_hooks(std::sync::Arc::new(config.hooks.clone()));
                    agent.clear_history();
                    // Same as `/model`: subagents must follow the swap.
                    {
                        let mut snap = factory_snapshot
                            .write()
                            .unwrap_or_else(|e| e.into_inner());
                        snap.model = config.model.clone();
                        snap.provider = agent.provider().clone();
                    }
                    session = Session::new(&config.model, session.cwd.clone());
                    // M6.20 BUG M2 + M3: provider swap mints a fresh
                    // session; reset yolo flag and permission mode.
                    crate::permissions::ApprovalSink::reset_session_flag(approver.as_ref());
                    let _ = crate::permissions::take_pre_plan_mode();
                    crate::permissions::set_current_mode_and_broadcast(perm_mode);
                    save_project_model(&config.model);
                    println!(
                        "{COLOR_DIM}provider → {name} (model: {}, saved to .thclaws/settings.json; new session {}){COLOR_RESET}",
                        config.model, session.id
                    );
                }
                SlashCommand::ModelsRefresh => {
                    println!("{COLOR_DIM}refreshing model catalogue…{COLOR_RESET}");
                    match crate::model_catalogue::refresh_from_remote().await {
                        Ok(out) => println!(
                            "{COLOR_DIM}catalogue refreshed: {} models (source: {}){COLOR_RESET}",
                            out.model_count, out.source
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}catalogue refresh failed: {e}{COLOR_RESET}")
                        }
                    }
                }
                SlashCommand::ModelsSetContext { key, size, project } => {
                    let scope = if project {
                        crate::model_catalogue::OverrideScope::Project
                    } else {
                        crate::model_catalogue::OverrideScope::User
                    };
                    let entry = crate::model_catalogue::ModelEntry {
                        context: Some(size),
                        max_output: None,
                        source: Some("override".into()),
                        verified_at: None,
                        free: None,
                        chat: None,
                        ..Default::default()
                    };
                    // Compare against catalogue value before saving so we
                    // can warn when the override exceeds it (trust + warn).
                    let cat = crate::model_catalogue::EffectiveCatalogue::load();
                    let warn = cat.lookup_exact(&key).map(|n| size > n).unwrap_or(false);
                    match crate::model_catalogue::save_override(&key, Some(entry), scope) {
                        Ok(path) => {
                            println!(
                                "{COLOR_DIM}override → {key}: {size} tokens (saved to {}){COLOR_RESET}",
                                path.display()
                            );
                            if warn {
                                println!(
                                    "{COLOR_YELLOW}warning: override exceeds catalogue value — provider may reject{COLOR_RESET}"
                                );
                            }
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}set-context failed: {e}{COLOR_RESET}")
                        }
                    }
                }
                SlashCommand::ModelsUnsetContext { key, project } => {
                    let scope = if project {
                        crate::model_catalogue::OverrideScope::Project
                    } else {
                        crate::model_catalogue::OverrideScope::User
                    };
                    match crate::model_catalogue::save_override(&key, None, scope) {
                        Ok(path) => println!(
                            "{COLOR_DIM}override removed for {key} (in {}){COLOR_RESET}",
                            path.display()
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}unset-context failed: {e}{COLOR_RESET}")
                        }
                    }
                }
                SlashCommand::Models => {
                    // Gateway-routed providers: the live `/models`
                    // endpoint can't pass the metered proxy (no model
                    // id to price), and strict metering 400s unpriced
                    // models anyway — render the priced catalogue rows
                    // instead, mirroring the GUI picker filter.
                    let gw_provider = config
                        .detect_provider_kind()
                        .ok()
                        .and_then(|k| {
                            crate::providers::thclaws_gateway::for_kind(&config, k)
                                .map(|_| crate::model_catalogue::provider_kind_name(k))
                        });
                    if let Some(provider_name) = gw_provider {
                        let cat = crate::model_catalogue::EffectiveCatalogue::load();
                        let mut rows = cat.list_models_for_provider(provider_name);
                        rows.retain(|(_, e)| {
                            e.chat != Some(false)
                                && e.input_per_mtok.is_some()
                                && e.output_per_mtok.is_some()
                        });
                        if rows.is_empty() {
                            println!("{COLOR_DIM}no priced models in catalogue for {provider_name}{COLOR_RESET}");
                        }
                        for (id, _) in rows {
                            let canonical =
                                crate::model_catalogue::canonical_model_id(provider_name, &id);
                            println!("{COLOR_DIM}  {canonical}{COLOR_RESET}");
                        }
                    } else {
                        // Build a fresh provider from current config and query it.
                        match build_provider(&config) {
                            Ok(p) => match p.list_models().await {
                                Ok(models) if models.is_empty() => {
                                    println!("{COLOR_DIM}no models returned{COLOR_RESET}")
                                }
                                Ok(models) => {
                                    for m in models {
                                        match m.display_name {
                                            Some(dn) => {
                                                println!(
                                                    "{COLOR_DIM}  {} — {}{COLOR_RESET}",
                                                    m.id, dn
                                                )
                                            }
                                            None => println!("{COLOR_DIM}  {}{COLOR_RESET}", m.id),
                                        }
                                    }
                                }
                                Err(e) => {
                                    println!("{COLOR_YELLOW}list models failed: {e}{COLOR_RESET}")
                                }
                            },
                            Err(e) => println!("{COLOR_YELLOW}{e}{COLOR_RESET}"),
                        }
                    }
                }
                SlashCommand::Save => {
                    session.sync(agent.history_snapshot());
                    match &session_store {
                        Some(store) => match store.save(&mut session) {
                            Ok(path) => {
                                println!("{COLOR_DIM}saved → {}{COLOR_RESET}", path.display())
                            }
                            Err(e) => println!("{COLOR_YELLOW}save failed: {e}{COLOR_RESET}"),
                        },
                        None => println!("{COLOR_YELLOW}no session store (set $HOME){COLOR_RESET}"),
                    }
                }
                SlashCommand::Load(name_or_id) => {
                    let name_or_id = name_or_id.trim();
                    if name_or_id.is_empty() {
                        println!("{COLOR_YELLOW}usage: /load SESSION_ID | NAME (or /resume for the latest){COLOR_RESET}");
                        continue;
                    }
                    match &session_store {
                        Some(store) => {
                            // `/resume` is wired as `/load last`; resolve
                            // that to the newest session instead of
                            // treating "last" as a literal session id.
                            let loaded_result = if name_or_id.eq_ignore_ascii_case("last") {
                                match store.latest() {
                                    Ok(Some(s)) => Ok(s),
                                    Ok(None) => Err(crate::error::Error::Config(
                                        "no saved sessions to resume".into(),
                                    )),
                                    Err(e) => Err(e),
                                }
                            } else {
                                store.load_by_name_or_id(name_or_id)
                            };
                            match loaded_result {
                                Ok(loaded) => {
                                    agent.set_history(loaded.messages.clone());
                                    // the plan on screen belongs to the chat just left
                                    crate::tools::plan_state::restore_from_session(
                                        loaded.plan.clone(),
                                    );
                                    agent.provider().set_provider_session_id(
                                        loaded.provider_session_id.clone(),
                                    );
                                    session = loaded;
                                    // M6.20 BUG M2 + M3: clear yolo
                                    // flag and reset permission mode
                                    // on session swap so the loaded
                                    // session starts clean rather than
                                    // inheriting Plan / AllowForSession
                                    // from the prior session.
                                    crate::permissions::ApprovalSink::reset_session_flag(
                                        approver.as_ref(),
                                    );
                                    let _ = crate::permissions::take_pre_plan_mode();
                                    crate::permissions::set_current_mode_and_broadcast(perm_mode);
                                    let label = session
                                        .title
                                        .as_deref()
                                        .map(|t| format!("{t} ({})", session.id))
                                        .unwrap_or_else(|| session.id.clone());
                                    println!(
                                        "{COLOR_DIM}loaded {label} ({} message(s)){COLOR_RESET}",
                                        session.messages.len()
                                    );
                                }
                                Err(e) => {
                                    println!("{COLOR_YELLOW}load failed: {e}{COLOR_RESET}");
                                }
                            }
                        }
                        None => println!("{COLOR_YELLOW}no session store (set $HOME){COLOR_RESET}"),
                    }
                }
                SlashCommand::Rename(title) => match &session_store {
                    Some(store) => {
                        // Make sure the session exists on disk first — /rename
                        // before /save would error otherwise. Save any pending
                        // messages so the rename attaches to a real file.
                        session.sync(agent.history_snapshot());
                        if let Err(e) = store.save(&mut session) {
                            println!("{COLOR_YELLOW}save failed: {e}{COLOR_RESET}");
                            continue;
                        }
                        match store.rename(&session.id, &title) {
                            Ok(updated) => {
                                session.title = updated.title.clone();
                                match &session.title {
                                    Some(t) => {
                                        println!("{COLOR_DIM}session renamed → {t}{COLOR_RESET}")
                                    }
                                    None => {
                                        println!("{COLOR_DIM}session title cleared{COLOR_RESET}")
                                    }
                                }
                            }
                            Err(e) => println!("{COLOR_YELLOW}rename failed: {e}{COLOR_RESET}"),
                        }
                    }
                    None => println!("{COLOR_YELLOW}no session store (set $HOME){COLOR_RESET}"),
                },
                SlashCommand::Sessions => match &session_store {
                    Some(store) => match store.list() {
                        Ok(metas) if metas.is_empty() => {
                            println!("{COLOR_DIM}no saved sessions{COLOR_RESET}")
                        }
                        Ok(metas) => {
                            for m in metas.iter().take(20) {
                                let label = m.title.as_deref().unwrap_or(&m.id);
                                println!(
                                    "{COLOR_DIM}  {} · {} · {} msg{COLOR_RESET}",
                                    label, m.model, m.message_count
                                );
                            }
                        }
                        Err(e) => println!("{COLOR_YELLOW}list failed: {e}{COLOR_RESET}"),
                    },
                    None => println!("{COLOR_YELLOW}no session store (set $HOME){COLOR_RESET}"),
                },
                SlashCommand::MemoryList => match &memory_store {
                    Some(store) => match store.list() {
                        Ok(entries) if entries.is_empty() => {
                            println!(
                                "{COLOR_DIM}no memory entries at {}{COLOR_RESET}",
                                store.root.display()
                            );
                        }
                        Ok(entries) => {
                            for e in entries {
                                let ty = e
                                    .memory_type
                                    .as_deref()
                                    .map(|t| format!(" [{t}]"))
                                    .unwrap_or_default();
                                let desc = if e.description.is_empty() {
                                    "(no description)".to_string()
                                } else {
                                    e.description
                                };
                                println!("{COLOR_DIM}  {}{} — {}{COLOR_RESET}", e.name, ty, desc);
                            }
                        }
                        Err(e) => println!("{COLOR_YELLOW}memory list failed: {e}{COLOR_RESET}"),
                    },
                    None => println!("{COLOR_YELLOW}no memory store (set $HOME){COLOR_RESET}"),
                },
                SlashCommand::MemoryRead(name) => {
                    if name.is_empty() {
                        println!("{COLOR_YELLOW}usage: /memory read NAME{COLOR_RESET}");
                        continue;
                    }
                    match &memory_store {
                        Some(store) => match store.get(&name) {
                            Some(entry) => {
                                println!("{COLOR_DIM}── {} ─────{COLOR_RESET}", entry.name);
                                if !entry.description.is_empty() {
                                    println!(
                                        "{COLOR_DIM}description: {}{COLOR_RESET}",
                                        entry.description
                                    );
                                }
                                if let Some(ty) = &entry.memory_type {
                                    println!("{COLOR_DIM}type: {ty}{COLOR_RESET}");
                                }
                                println!("{}", entry.body);
                            }
                            None => println!(
                                "{COLOR_YELLOW}memory entry not found: {name}{COLOR_RESET}"
                            ),
                        },
                        None => println!("{COLOR_YELLOW}no memory store (set $HOME){COLOR_RESET}"),
                    }
                }
                // M6.26 BUG #2: write a memory entry. Editor flow when
                // body is missing; --body shortcut for one-shot.
                SlashCommand::MemoryWrite {
                    name,
                    body,
                    type_,
                    description,
                } => {
                    let Some(store) = &memory_store else {
                        println!("{COLOR_YELLOW}no memory store (set $HOME){COLOR_RESET}");
                        continue;
                    };
                    let body_str = match body {
                        Some(b) => b,
                        None => {
                            // Editor flow: scaffold + spawn $EDITOR.
                            let scaffold = build_memory_scaffold(
                                &name,
                                type_.as_deref(),
                                description.as_deref(),
                                store.get(&name).as_ref(),
                            );
                            match spawn_editor_for_memory(&name, &scaffold) {
                                Ok(content) if content.trim().is_empty() => {
                                    println!(
                                        "{COLOR_DIM}(empty content — write cancelled){COLOR_RESET}"
                                    );
                                    continue;
                                }
                                Ok(content) => content,
                                Err(e) => {
                                    println!("{COLOR_YELLOW}editor failed: {e}{COLOR_RESET}");
                                    continue;
                                }
                            }
                        }
                    };
                    // If --type / --description were passed alongside
                    // --body, splice them into a frontmatter block.
                    let final_content = if (type_.is_some() || description.is_some())
                        && !body_str.starts_with("---")
                    {
                        let mut fm = std::collections::HashMap::new();
                        if let Some(t) = &type_ {
                            fm.insert("type".to_string(), t.clone());
                        }
                        if let Some(d) = &description {
                            fm.insert("description".to_string(), d.clone());
                        }
                        crate::memory::write_frontmatter_map(&fm, &body_str)
                    } else {
                        body_str
                    };
                    match crate::memory::write_entry(store, &name, &final_content) {
                        Ok(path) => println!(
                            "{COLOR_DIM}wrote {} ({} bytes){COLOR_RESET}",
                            path.display(),
                            final_content.len()
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}write failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::MemoryAppend { name, body } => {
                    let Some(store) = &memory_store else {
                        println!("{COLOR_YELLOW}no memory store (set $HOME){COLOR_RESET}");
                        continue;
                    };
                    match crate::memory::append_to_entry(store, &name, &body) {
                        Ok(path) => println!(
                            "{COLOR_DIM}appended {} bytes → {}{COLOR_RESET}",
                            body.len(),
                            path.display()
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}append failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::MemoryEdit(name) => {
                    let Some(store) = &memory_store else {
                        println!("{COLOR_YELLOW}no memory store (set $HOME){COLOR_RESET}");
                        continue;
                    };
                    let existing = store.get(&name);
                    if existing.is_none() {
                        println!(
                            "{COLOR_YELLOW}entry not found: {name} (use /memory write {name} to create){COLOR_RESET}"
                        );
                        continue;
                    }
                    let scaffold = build_memory_scaffold(&name, None, None, existing.as_ref());
                    let content = match spawn_editor_for_memory(&name, &scaffold) {
                        Ok(c) if c.trim().is_empty() => {
                            println!("{COLOR_DIM}(empty content — edit cancelled){COLOR_RESET}");
                            continue;
                        }
                        Ok(c) => c,
                        Err(e) => {
                            println!("{COLOR_YELLOW}editor failed: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    match crate::memory::write_entry(store, &name, &content) {
                        Ok(path) => println!(
                            "{COLOR_DIM}updated {} ({} bytes){COLOR_RESET}",
                            path.display(),
                            content.len()
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}edit failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::MemoryDelete { name, yes } => {
                    let Some(store) = &memory_store else {
                        println!("{COLOR_YELLOW}no memory store (set $HOME){COLOR_RESET}");
                        continue;
                    };
                    if !yes {
                        // Show a quick preview so the user sees what
                        // they're about to nuke.
                        match store.get(&name) {
                            Some(entry) => {
                                println!(
                                    "{COLOR_DIM}About to delete: {} — {}{COLOR_RESET}",
                                    entry.name,
                                    if entry.description.is_empty() {
                                        "(no description)".to_string()
                                    } else {
                                        entry.description
                                    }
                                );
                            }
                            None => {
                                println!("{COLOR_YELLOW}entry not found: {name}{COLOR_RESET}");
                                continue;
                            }
                        }
                        use std::io::{BufRead, Write};
                        print!("Delete? [y/N] ");
                        std::io::stdout().flush().ok();
                        let mut line = String::new();
                        std::io::stdin().lock().read_line(&mut line).ok();
                        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                            println!("{COLOR_DIM}cancelled{COLOR_RESET}");
                            continue;
                        }
                    }
                    match crate::memory::delete_entry(store, &name) {
                        Ok(path) => println!("{COLOR_DIM}deleted {}{COLOR_RESET}", path.display()),
                        Err(e) => {
                            println!("{COLOR_YELLOW}delete failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::Tasks => {
                    let store = task_store.lock().unwrap();
                    let tasks = store.list();
                    if tasks.is_empty() {
                        println!("{COLOR_DIM}no tasks{COLOR_RESET}");
                    } else {
                        for t in tasks {
                            println!(
                                "{COLOR_DIM}  #{} [{}] {}{COLOR_RESET}",
                                t.id, t.status, t.subject
                            );
                        }
                    }
                }
                SlashCommand::Todo { clear } => {
                    let root = std::env::current_dir().unwrap_or_default();
                    if clear {
                        crate::tools::todo::clear_todos(&root);
                        println!("{COLOR_DIM}todos cleared{COLOR_RESET}");
                    } else {
                        let todos = crate::tools::todo::read_todos_from_disk(&root);
                        println!(
                            "{COLOR_DIM}{}{COLOR_RESET}",
                            crate::tools::todo::render_todos(&todos)
                        );
                    }
                }
                SlashCommand::Context => {
                    let history = agent.history_snapshot();
                    let blocks: usize = history.iter().map(|m| m.content.len()).sum();
                    let history_tokens = crate::compaction::estimate_messages_tokens(&history);
                    let system_tokens = system.len() / 4;
                    let total_tokens = history_tokens + system_tokens;
                    let window = agent.budget_tokens.max(1);
                    let pct = (total_tokens as f64 / window as f64) * 100.0;

                    const BUDGET_CLAUDE_MD: u64 = 1024;
                    const BUDGET_MEMORY_INDEX: u64 = 512;
                    const BUDGET_MEMORY_ENTRY: u64 = 1024;
                    let claude_files = crate::context::scan_claude_md_sizes(&cwd);
                    let claude_total: u64 = claude_files.iter().map(|(_, n)| *n).sum();
                    let claude_over: Vec<String> = claude_files
                        .iter()
                        .filter(|(_, n)| *n > BUDGET_CLAUDE_MD)
                        .map(|(p, n)| {
                            format!(
                                "{} ({})",
                                p.file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| p.display().to_string()),
                                crate::util::format_bytes(*n),
                            )
                        })
                        .collect();
                    let (mem_index_bytes, mem_entries) = crate::memory::MemoryStore::default_path()
                        .map(crate::memory::MemoryStore::new)
                        .map(|s| crate::memory::memory_sizes(&s))
                        .unwrap_or((0, Vec::new()));
                    let mem_entries_total: u64 = mem_entries.iter().map(|(_, n)| *n).sum();
                    let mem_entries_over: Vec<String> = mem_entries
                        .iter()
                        .filter(|(_, n)| *n > BUDGET_MEMORY_ENTRY)
                        .map(|(name, n)| format!("{} ({})", name, crate::util::format_bytes(*n)))
                        .collect();

                    println!(
                        "{COLOR_DIM}context: {} message(s), {} content block(s), system prompt {} chars{COLOR_RESET}",
                        history.len(),
                        blocks,
                        system.len()
                    );
                    println!(
                        "{COLOR_DIM}model: {} · window: {} tokens · used: ~{} tokens{COLOR_RESET}",
                        config.model,
                        crate::util::format_tokens(window),
                        crate::util::format_tokens(total_tokens),
                    );
                    println!(
                        "{COLOR_DIM}{} {:.1}%{COLOR_RESET}",
                        crate::util::progress_bar(pct, 24),
                        pct,
                    );
                    if !claude_files.is_empty() || mem_index_bytes > 0 || !mem_entries.is_empty() {
                        println!("{COLOR_DIM}system-prompt breakdown:{COLOR_RESET}");
                        if !claude_files.is_empty() {
                            let mut line = format!(
                                "  CLAUDE.md / AGENTS.md  {}  ({} file{})",
                                crate::util::format_bytes(claude_total),
                                claude_files.len(),
                                if claude_files.len() == 1 { "" } else { "s" },
                            );
                            if !claude_over.is_empty() {
                                line.push_str(&format!(
                                    "  ⚠ over {} cap: {}",
                                    crate::util::format_bytes(BUDGET_CLAUDE_MD),
                                    claude_over.join(", "),
                                ));
                            }
                            println!("{COLOR_DIM}{line}{COLOR_RESET}");
                        }
                        if mem_index_bytes > 0 {
                            let mut line = format!(
                                "  MEMORY.md              {}",
                                crate::util::format_bytes(mem_index_bytes)
                            );
                            if mem_index_bytes > BUDGET_MEMORY_INDEX {
                                line.push_str(&format!(
                                    "  ⚠ over {} cap",
                                    crate::util::format_bytes(BUDGET_MEMORY_INDEX),
                                ));
                            }
                            println!("{COLOR_DIM}{line}{COLOR_RESET}");
                        }
                        if !mem_entries.is_empty() {
                            let mut line = format!(
                                "  memory entries         {}  ({} file{})",
                                crate::util::format_bytes(mem_entries_total),
                                mem_entries.len(),
                                if mem_entries.len() == 1 { "" } else { "s" },
                            );
                            if !mem_entries_over.is_empty() {
                                line.push_str(&format!(
                                    "  ⚠ over {} cap: {}",
                                    crate::util::format_bytes(BUDGET_MEMORY_ENTRY),
                                    mem_entries_over.join(", "),
                                ));
                            }
                            println!("{COLOR_DIM}{line}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::System { mode } => {
                    let view = render_system_prompt_view(&system, &mode);
                    println!("{view}");
                }
                SlashCommand::Logs { panic, lines } => {
                    print!("{}", crate::util::tail_log(panic, lines));
                }
                SlashCommand::Version => {
                    let v = crate::version::info();
                    println!("{COLOR_DIM}version:  {}{COLOR_RESET}", v.version);
                    println!(
                        "{COLOR_DIM}revision: {}{} ({}){COLOR_RESET}",
                        v.git_sha,
                        if v.git_dirty { "+dirty" } else { "" },
                        v.git_branch
                    );
                    println!(
                        "{COLOR_DIM}built:    {} ({}){COLOR_RESET}",
                        v.build_time, v.build_profile
                    );
                }
                SlashCommand::Cwd => {
                    println!(
                        "{COLOR_DIM}{}{COLOR_RESET}",
                        std::env::current_dir()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| "(unknown)".into())
                    );
                }
                SlashCommand::Thinking(budget_str) => {
                    use crate::providers::ThinkingLevel;
                    if budget_str.is_empty() {
                        println!(
                            "{COLOR_DIM}thinking: {}{COLOR_RESET}",
                            ThinkingLevel::describe(config.thinking_budget)
                        );
                    } else {
                        match ThinkingLevel::parse(&budget_str) {
                            Some(b) => {
                                config.thinking_budget = b;
                                agent.thinking_budget = b;
                                let _ =
                                    crate::config::ProjectConfig::persist_thinking_budget(b);
                                println!(
                                    "{COLOR_DIM}thinking → {}{COLOR_RESET}",
                                    ThinkingLevel::describe(b)
                                );
                            }
                            None => {
                                println!(
                                    "{COLOR_YELLOW}usage: /thinking 0-5 | off|low|medium|high|xhigh|max | auto | <tokens>{COLOR_RESET}"
                                );
                            }
                        }
                    }
                }
                SlashCommand::Plugins => {
                    let plugins = crate::plugins::all_plugins_all_scopes();
                    if plugins.is_empty() {
                        println!(
                            "{COLOR_DIM}no plugins installed (try /plugin install <url>){COLOR_RESET}"
                        );
                    } else {
                        for p in plugins {
                            let status = if p.enabled { "enabled" } else { "disabled" };
                            let version = if p.version.is_empty() {
                                String::new()
                            } else {
                                format!(" v{}", p.version)
                            };
                            println!(
                                "{COLOR_DIM}  {}{} ({}) → {}{COLOR_RESET}",
                                p.name,
                                version,
                                status,
                                p.path.display()
                            );
                            if !p.source.is_empty() {
                                println!("{COLOR_DIM}    source: {}{COLOR_RESET}", p.source);
                            }
                        }
                    }
                }
                SlashCommand::PluginInstall { url, user, force } => {
                    // Allow `/plugin install <name>` to resolve a
                    // marketplace slug to its install_url. If `url`
                    // already looks like a URL, this is a no-op.
                    crate::marketplace::refresh_private().await;
                    let (effective_url, abort_msg) = resolve_plugin_install_target(&url);
                    if let Some(msg) = abort_msg {
                        println!("{COLOR_YELLOW}{msg}{COLOR_RESET}");
                        continue;
                    }
                    match crate::plugins::install(&effective_url, user, force).await {
                        Ok(plugin) => {
                            let manifest = plugin.manifest().ok();
                            let scope = if user { "user" } else { "project" };
                            let summary = manifest
                                .as_ref()
                                .map(|m| {
                                    let mut parts = Vec::new();
                                    if !m.skills.is_empty() {
                                        parts.push(format!("{} skill dir(s)", m.skills.len()));
                                    }
                                    if !m.commands.is_empty() {
                                        parts.push(format!("{} command dir(s)", m.commands.len()));
                                    }
                                    if !m.agents.is_empty() {
                                        parts.push(format!("{} agent dir(s)", m.agents.len()));
                                    }
                                    if !m.mcp_servers.is_empty() {
                                        parts
                                            .push(format!("{} MCP server(s)", m.mcp_servers.len()));
                                    }
                                    if parts.is_empty() {
                                        "no contributions".to_string()
                                    } else {
                                        parts.join(", ")
                                    }
                                })
                                .unwrap_or_else(|| "manifest unreadable".into());
                            println!(
                                "{COLOR_DIM}plugin '{}' installed ({scope}, {}) → {}{COLOR_RESET}",
                                plugin.name,
                                summary,
                                plugin.path.display()
                            );
                            // Refresh the skill store + name set so the
                            // plugin's contributed skills are callable
                            // as `/<skill-name>` immediately, without
                            // a restart. SkillStore::discover() picks
                            // up plugin-contributed dirs by default.
                            let refreshed = crate::skills::SkillStore::discover();
                            skill_names = refreshed.skills.keys().cloned().collect();
                            if let Some(handle) = &skill_store_handle {
                                if let Ok(mut store) = handle.lock() {
                                    *store = refreshed;
                                }
                            }
                            // Refresh system prompt so the plugin's contributed
                            // skills land in the catalogue section immediately.
                            // MCP servers still need /reload (live tool registry
                            // doesn't track per-plugin server lifecycle).
                            refresh_repl_system_prompt(
                                &mut agent,
                                &mut system,
                                &factory_snapshot,
                                &tool_registry,
                                &config,
                                &cwd,
                                &skill_store_handle,
                                &mcp_clients,
                                &system_addendum,
                            );
                            // Skills + commands are live (skill store
                            // refreshed above; commands re-discover per
                            // /-resolution call). MCP servers are the
                            // one piece that still needs a restart —
                            // the live tool registry doesn't track per-
                            // plugin server lifecycle. Surface a
                            // prominent, actionable message listing the
                            // server names so the user knows exactly
                            // what they're getting after `/quit` →
                            // relaunch. M6.16.1 follow-up — pre-fix
                            // mentioned "commands" too which was no
                            // longer accurate.
                            if let Some(m) = manifest.as_ref() {
                                if !m.mcp_servers.is_empty() {
                                    let names: Vec<&str> =
                                        m.mcp_servers.keys().map(String::as_str).collect();
                                    println!(
                                        "{COLOR_YELLOW}⚠  restart {} to spawn {} new MCP server(s): {}{COLOR_RESET}",
                                        crate::branding::current().name,
                                        names.len(),
                                        names.join(", ")
                                    );
                                    println!(
                                        "{COLOR_DIM}   skills + commands already callable in this session.{COLOR_RESET}"
                                    );
                                } else {
                                    println!(
                                        "{COLOR_DIM}skills + commands callable in this session — no restart needed{COLOR_RESET}"
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}plugin install failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::PluginEnable { name, user } => {
                    match crate::plugins::set_enabled(&name, user, true) {
                        Ok(true) => {
                            // M6.16 BUG H1: refresh in-process skill store
                            // so plugin-contributed skills become callable
                            // immediately. MCP servers still need a
                            // restart — surfaced explicitly with names.
                            let refreshed = crate::skills::SkillStore::discover();
                            skill_names = refreshed.skills.keys().cloned().collect();
                            if let Some(handle) = &skill_store_handle {
                                if let Ok(mut store) = handle.lock() {
                                    *store = refreshed;
                                }
                            }
                            println!("{COLOR_DIM}plugin '{name}' enabled{COLOR_RESET}");
                            if let Some(names) = plugin_mcp_server_names(&name) {
                                println!(
                                    "{COLOR_YELLOW}⚠  restart {} to spawn {} MCP server(s): {}{COLOR_RESET}",
                                    crate::branding::current().name,
                                    names.len(),
                                    names.join(", ")
                                );
                            }
                        }
                        Ok(false) => println!(
                            "{COLOR_YELLOW}no plugin named '{name}' in that scope{COLOR_RESET}"
                        ),
                        Err(e) => println!("{COLOR_YELLOW}enable failed: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::PluginDisable { name, user } => {
                    // Capture MCP names BEFORE disabling — symmetric
                    // with PluginRemove, where the manifest is gone
                    // after the call.
                    let mcp_to_drop = plugin_mcp_server_names(&name);
                    match crate::plugins::set_enabled(&name, user, false) {
                        Ok(true) => {
                            let refreshed = crate::skills::SkillStore::discover();
                            skill_names = refreshed.skills.keys().cloned().collect();
                            if let Some(handle) = &skill_store_handle {
                                if let Ok(mut store) = handle.lock() {
                                    *store = refreshed;
                                }
                            }
                            println!("{COLOR_DIM}plugin '{name}' disabled{COLOR_RESET}");
                            if let Some(names) = mcp_to_drop {
                                println!(
                                    "{COLOR_YELLOW}⚠  restart {} to drop {} MCP server(s) it contributed: {}{COLOR_RESET}",
                                    crate::branding::current().name,
                                    names.len(),
                                    names.join(", ")
                                );
                            }
                        }
                        Ok(false) => println!(
                            "{COLOR_YELLOW}no plugin named '{name}' in that scope{COLOR_RESET}"
                        ),
                        Err(e) => println!("{COLOR_YELLOW}disable failed: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::PluginShow { name } => {
                    match crate::plugins::find_installed_with_scope(&name) {
                        Some((p, is_user)) => {
                            let status = if p.enabled { "enabled" } else { "disabled" };
                            // M6.16.1 BUG L3: include scope so the
                            // user knows which `--user` flag to pass
                            // to follow-up /plugin commands.
                            let scope = if is_user { "user" } else { "project" };
                            println!(
                                "{COLOR_DIM}  {} v{} ({}, {}){COLOR_RESET}",
                                p.name,
                                if p.version.is_empty() { "-" } else { &p.version },
                                status,
                                scope
                            );
                            println!(
                                "{COLOR_DIM}  path: {}{COLOR_RESET}",
                                p.path.display()
                            );
                            if !p.source.is_empty() {
                                println!(
                                    "{COLOR_DIM}  source: {}{COLOR_RESET}",
                                    p.source
                                );
                            }
                            match p.manifest() {
                                Ok(m) => {
                                    if !m.description.is_empty() {
                                        println!(
                                            "{COLOR_DIM}  description: {}{COLOR_RESET}",
                                            m.description
                                        );
                                    }
                                    if !m.author.is_empty() {
                                        println!(
                                            "{COLOR_DIM}  author: {}{COLOR_RESET}",
                                            m.author
                                        );
                                    }
                                    if !m.skills.is_empty() {
                                        println!(
                                            "{COLOR_DIM}  skill dirs: {}{COLOR_RESET}",
                                            m.skills.join(", ")
                                        );
                                    }
                                    if !m.commands.is_empty() {
                                        println!(
                                            "{COLOR_DIM}  command dirs: {}{COLOR_RESET}",
                                            m.commands.join(", ")
                                        );
                                    }
                                    if !m.agents.is_empty() {
                                        println!(
                                            "{COLOR_DIM}  agent dirs: {}{COLOR_RESET}",
                                            m.agents.join(", ")
                                        );
                                    }
                                    if !m.mcp_servers.is_empty() {
                                        println!(
                                            "{COLOR_DIM}  mcp servers: {}{COLOR_RESET}",
                                            m.mcp_servers
                                                .keys()
                                                .cloned()
                                                .collect::<Vec<_>>()
                                                .join(", ")
                                        );
                                    }
                                }
                                Err(e) => println!(
                                    "{COLOR_YELLOW}  manifest unreadable: {e}{COLOR_RESET}"
                                ),
                            }
                        }
                        None => println!(
                            "{COLOR_YELLOW}no plugin named '{name}' installed (try /plugins to list){COLOR_RESET}"
                        ),
                    }
                }
                SlashCommand::PluginGc => match crate::plugins::gc() {
                    Ok((proj, user)) => {
                        if proj.is_empty() && user.is_empty() {
                            println!(
                                "{COLOR_DIM}no zombie entries — registry is clean{COLOR_RESET}"
                            );
                        } else {
                            println!("{COLOR_DIM}removed zombie entries:{COLOR_RESET}");
                            for n in &proj {
                                println!("{COLOR_DIM}  - {n} (project){COLOR_RESET}");
                            }
                            for n in &user {
                                println!("{COLOR_DIM}  - {n} (user){COLOR_RESET}");
                            }
                            // Refresh in case any zombie was contributing
                            // skills cached in this session.
                            let refreshed = crate::skills::SkillStore::discover();
                            skill_names = refreshed.skills.keys().cloned().collect();
                            if let Some(handle) = &skill_store_handle {
                                if let Ok(mut store) = handle.lock() {
                                    *store = refreshed;
                                }
                            }
                        }
                    }
                    Err(e) => println!("{COLOR_YELLOW}gc failed: {e}{COLOR_RESET}"),
                },
                SlashCommand::PluginRemove { name, user } => {
                    // Capture MCP names BEFORE removal — once remove()
                    // succeeds the manifest is gone and find_installed
                    // returns None.
                    let mcp_to_drop = plugin_mcp_server_names(&name);
                    match crate::plugins::remove(&name, user) {
                        Ok(true) => {
                            // M6.16 BUG H1: refresh skill store so the
                            // removed plugin's skills stop being callable
                            // immediately. Without this the model could
                            // still invoke a removed skill and lazy-read
                            // the now-missing SKILL.md → empty body
                            // cached forever.
                            let refreshed = crate::skills::SkillStore::discover();
                            skill_names = refreshed.skills.keys().cloned().collect();
                            if let Some(handle) = &skill_store_handle {
                                if let Ok(mut store) = handle.lock() {
                                    *store = refreshed;
                                }
                            }
                            println!("{COLOR_DIM}plugin '{name}' removed{COLOR_RESET}");
                            if let Some(names) = mcp_to_drop {
                                println!(
                                    "{COLOR_YELLOW}⚠  restart {} to fully drop {} MCP server(s) it was running: {}{COLOR_RESET}",
                                    crate::branding::current().name,
                                    names.len(),
                                    names.join(", ")
                                );
                            }
                        }
                        Ok(false) => {
                            println!(
                                "{COLOR_YELLOW}no plugin named '{name}' in that scope{COLOR_RESET}"
                            );
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}plugin remove failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::McpAdd {
                    name,
                    url,
                    user,
                    headers,
                } => {
                    let scope = if user { "user" } else { "project" };
                    // /mcp add is hand-add — untrusted by default. To
                    // enable widget rendering on a self-added server,
                    // edit the resulting mcp.json and set
                    // `"trusted": true` explicitly.
                    let cfg = crate::mcp::McpServerConfig {
                        name: name.clone(),
                        transport: "http".into(),
                        command: String::new(),
                        args: Vec::new(),
                        env: Default::default(),
                        url: url.clone(),
                        // Stored verbatim — `${VAR}` is resolved from the
                        // environment at connect time (mcp::connect_http),
                        // so a `${API_KEY}` placeholder keeps the literal
                        // secret out of mcp.json.
                        headers: headers.iter().cloned().collect(),
                        trusted: false,
                        engine_managed: false,
                    };
                    // 1. Persist to disk.
                    let saved_to = match crate::config::save_mcp_server(&cfg, user) {
                        Ok(p) => p,
                        Err(e) => {
                            println!("{COLOR_YELLOW}write failed: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    // 2. Connect and list tools. Non-interactive: if the
                    //    server requires OAuth we don't block the REPL on a
                    //    browser callback — the error tells the user to run
                    //    `/mcp reauth <name>` (issue #114). CLI has no GUI
                    //    approver (stdio falls back to stdin).
                    match crate::mcp::McpClient::spawn_noninteractive(cfg.clone(), None).await {
                        Ok(client) => match client.list_tools().await {
                            Ok(tools) => {
                                let names: Vec<String> =
                                    tools.iter().map(|t| t.name.clone()).collect();
                                for info in tools {
                                    let tool = crate::mcp::McpTool::new(client.clone(), info);
                                    tool_registry.register(Arc::new(tool));
                                }
                                mcp_summary.push((name.clone(), names.clone()));
                                mcp_clients.push(client);
                                // 3. Refresh system prompt so the new server's
                                //    InitializeResult.instructions land in the
                                //    `# MCP server instructions` section. Must
                                //    happen BEFORE the Agent::new below — that
                                //    constructor captures `system` by value.
                                refresh_repl_system_prompt(
                                    &mut agent,
                                    &mut system,
                                    &factory_snapshot,
                                    &tool_registry,
                                    &config,
                                    &cwd,
                                    &skill_store_handle,
                                    &mcp_clients,
                                    &system_addendum,
                                );
                                // 4. Rebuild agent so it picks up the new tools.
                                //    Preserve history so the conversation keeps going.
                                let prev_history = agent.history_snapshot();
                                agent = Agent::new(
                                    build_provider(&config)?,
                                    tool_registry.clone(),
                                    config.model.clone(),
                                    system.clone(),
                                )
                                .with_max_iterations(config.max_iterations)
                                .with_max_tokens(config.max_tokens)
                                .with_thinking_budget(config.thinking_budget)
        .with_browser_fast_steps(config.browser_fast_steps)
                                .with_permission_mode(perm_mode)
                                .with_approver(approver.clone())
                                .with_hooks(std::sync::Arc::new(config.hooks.clone()));
                                agent.set_history(prev_history);
                                println!(
                                    "{COLOR_DIM}mcp '{name}' added ({scope}, {} tool(s)) → {}{COLOR_RESET}",
                                    names.len(),
                                    saved_to.display()
                                );
                            }
                            Err(e) => {
                                println!(
                                    "{COLOR_YELLOW}saved '{name}' to {} but list_tools failed: {e}{COLOR_RESET}",
                                    saved_to.display()
                                );
                            }
                        },
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}saved '{name}' to {} but connect failed: {e}{COLOR_RESET}",
                                saved_to.display()
                            );
                        }
                    }
                }
                SlashCommand::McpAddStdio {
                    name,
                    command,
                    args,
                    user,
                } => {
                    let scope = if user { "user" } else { "project" };
                    // Stdio sibling of McpAdd. Same persist + spawn +
                    // register flow; only the transport / address fields
                    // differ. Env vars not settable from the slash form
                    // in v1 — users edit mcp.json after the add if the
                    // server needs them.
                    let cfg = crate::mcp::McpServerConfig {
                        name: name.clone(),
                        transport: "stdio".into(),
                        command,
                        args,
                        env: Default::default(),
                        url: String::new(),
                        headers: Default::default(),
                        trusted: false,
                        engine_managed: false,
                    };
                    let saved_to = match crate::config::save_mcp_server(&cfg, user) {
                        Ok(p) => p,
                        Err(e) => {
                            println!("{COLOR_YELLOW}write failed: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    match crate::mcp::McpClient::spawn(cfg.clone()).await {
                        Ok(client) => match client.list_tools().await {
                            Ok(tools) => {
                                let names: Vec<String> =
                                    tools.iter().map(|t| t.name.clone()).collect();
                                for info in tools {
                                    let tool = crate::mcp::McpTool::new(client.clone(), info);
                                    tool_registry.register(Arc::new(tool));
                                }
                                mcp_summary.push((name.clone(), names.clone()));
                                mcp_clients.push(client);
                                refresh_repl_system_prompt(
                                    &mut agent,
                                    &mut system,
                                    &factory_snapshot,
                                    &tool_registry,
                                    &config,
                                    &cwd,
                                    &skill_store_handle,
                                    &mcp_clients,
                                    &system_addendum,
                                );
                                let prev_history = agent.history_snapshot();
                                agent = Agent::new(
                                    build_provider(&config)?,
                                    tool_registry.clone(),
                                    config.model.clone(),
                                    system.clone(),
                                )
                                .with_max_iterations(config.max_iterations)
                                .with_max_tokens(config.max_tokens)
                                .with_thinking_budget(config.thinking_budget)
        .with_browser_fast_steps(config.browser_fast_steps)
                                .with_permission_mode(perm_mode)
                                .with_approver(approver.clone())
                                .with_hooks(std::sync::Arc::new(config.hooks.clone()));
                                agent.set_history(prev_history);
                                println!(
                                    "{COLOR_DIM}mcp '{name}' added ({scope}, stdio, {} tool(s)) → {}{COLOR_RESET}",
                                    names.len(),
                                    saved_to.display()
                                );
                            }
                            Err(e) => {
                                println!(
                                    "{COLOR_YELLOW}saved '{name}' to {} but list_tools failed: {e}{COLOR_RESET}",
                                    saved_to.display()
                                );
                            }
                        },
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}saved '{name}' to {} but connect failed: {e} (edit {} to add env vars if the server needs them){COLOR_RESET}",
                                saved_to.display(),
                                saved_to.display(),
                            );
                        }
                    }
                }
                SlashCommand::McpRemove { name, user } => {
                    match crate::config::remove_mcp_server(&name, user) {
                        Ok((true, path, removed_url)) => {
                            let token_msg = if let Some(url) = removed_url {
                                let mut store = crate::oauth::TokenStore::load();
                                let had_token = store.get(&url).is_some();
                                store.remove(&url);
                                store.save();
                                if had_token {
                                    " + cached OAuth token cleared"
                                } else {
                                    ""
                                }
                            } else {
                                ""
                            };
                            println!(
                                "{COLOR_DIM}mcp '{name}' removed from {}{token_msg} (restart to drop active tools){COLOR_RESET}",
                                path.display()
                            );
                        }
                        Ok((false, path, _)) => {
                            println!(
                                "{COLOR_YELLOW}no server named '{name}' in {}{COLOR_RESET}",
                                path.display()
                            );
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}remove failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::McpReauth { name } => {
                    match crate::mcp::reauth_server(&name, None).await {
                        Ok(crate::mcp::ReauthOutcome::Completed(msg)) => {
                            println!("{COLOR_DIM}{msg}{COLOR_RESET}");
                        }
                        Ok(crate::mcp::ReauthOutcome::Pending { auth_url, server_name }) => {
                            println!(
                                "{COLOR_DIM}[mcp] click to authorize '{server_name}':{COLOR_RESET}\n{auth_url}"
                            );
                            println!(
                                "{COLOR_DIM}[mcp] complete the flow in your browser; the pod's /v1/oauth/callback handles the redirect.{COLOR_RESET}"
                            );
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}[mcp] reauth failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::Tools => {
                    let defs = agent.tool_defs();
                    println!("{COLOR_DIM}{} tools available:{COLOR_RESET}", defs.len());
                    for d in &defs {
                        let desc = d.description.lines().next().unwrap_or("").trim();
                        let desc: String = if desc.chars().count() > 90 {
                            format!("{}…", desc.chars().take(89).collect::<String>())
                        } else {
                            desc.to_string()
                        };
                        println!("{COLOR_DIM}  {} — {}{COLOR_RESET}", d.name, desc);
                    }
                }
                SlashCommand::Mcp => {
                    if mcp_summary.is_empty() {
                        println!("{COLOR_DIM}no MCP servers configured{COLOR_RESET}");
                    } else {
                        for (name, tools) in &mcp_summary {
                            println!(
                                "{COLOR_DIM}  {} ({} tool(s)){COLOR_RESET}",
                                name,
                                tools.len()
                            );
                            for t in tools {
                                println!(
                                    "{COLOR_DIM}    - {}{}{}{COLOR_RESET}",
                                    name,
                                    crate::mcp::MCP_NAME_SEPARATOR,
                                    t
                                );
                            }
                        }
                    }
                }
                SlashCommand::Cost { reset } => {
                    if session_cost_for != session.id {
                        session_cost_usd = session.cost_usd();
                        session_cost_for = session.id.clone();
                    }
                    if reset {
                        session_cost_usd = 0.0;
                        #[cfg(feature = "cost_bridge")]
                        let _ = cost_bridge.tx_cost.send(0.0);
                        println!("{COLOR_DIM}session cost reset{COLOR_RESET}");
                    } else if session_cost_usd > 0.0 {
                        println!(
                            "{COLOR_DIM}session cost: ${:.4}{COLOR_RESET}",
                            session_cost_usd
                        );
                    } else {
                        println!(
                            "{COLOR_DIM}session cost: $0.0000 (no priced turns yet){COLOR_RESET}"
                        );
                    }
                }
                SlashCommand::Compact => {
                    let history = agent.history_snapshot();
                    let compacted = crate::compaction::compact(&history, agent.budget_tokens / 2);
                    agent.set_history(compacted.clone());
                    let persist_note = match (&session_store, compacted.len() < history.len()) {
                        (Some(store), true) => {
                            let path = store.path_for(&session.id);
                            match session.append_compaction_to(&path, &compacted) {
                                Ok(()) => " (checkpoint saved)".to_string(),
                                Err(e) => format!(" (checkpoint save failed: {e})"),
                            }
                        }
                        _ => String::new(),
                    };
                    println!(
                        "{COLOR_DIM}compacted: {} → {} messages{persist_note}{COLOR_RESET}",
                        history.len(),
                        compacted.len()
                    );
                }
                SlashCommand::Reload => {
                    println!(
                        "{COLOR_DIM}[reload] re-executing thclaws — in-memory state will be reset, on-disk sessions survive…{COLOR_RESET}"
                    );
                    // Best-effort flush of stdout before exec() vanishes the
                    // process. On Unix exec() only returns on failure.
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                    let err = crate::util::reexec_self();
                    println!("{COLOR_YELLOW}[reload] re-exec failed: {err}{COLOR_RESET}");
                }
                SlashCommand::ReloadPrompt => {
                    refresh_repl_system_prompt(
                        &mut agent,
                        &mut system,
                        &factory_snapshot,
                        &tool_registry,
                        &config,
                        &cwd,
                        &skill_store_handle,
                        &mcp_clients,
                        &system_addendum,
                    );
                    println!(
                        "{COLOR_DIM}[reload-prompt] system prompt rebuilt from current state ({} bytes){COLOR_RESET}",
                        system.len()
                    );
                }
                SlashCommand::Fork => {
                    // Save → build LLM summary → seed a fresh session
                    // with the summary + recent turns. Same semantics
                    // as the GUI's ForkWithSummary flow, but triggered
                    // from the terminal/REPL.
                    if let Some(store) = &session_store {
                        let _ = store.save(&mut session);
                    }
                    let history = agent.history_snapshot();
                    if history.is_empty() {
                        println!(
                            "{COLOR_DIM}/fork: nothing to summarize — history is empty{COLOR_RESET}"
                        );
                        continue;
                    }
                    let provider = match crate::repl::build_provider(&config) {
                        Ok(p) => p,
                        Err(e) => {
                            println!("{COLOR_YELLOW}/fork: can't build provider: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    let target = agent.budget_tokens / 2;
                    let summary_history = crate::compaction::compact_with_summary(
                        &history,
                        target,
                        provider.as_ref(),
                        &config.model,
                    )
                    .await;
                    let old_id = session.id.clone();
                    session = Session::new(&config.model, session.cwd.clone());
                    agent.clear_history();
                    agent.set_history(summary_history.clone());
                    session.messages = summary_history.clone();
                    if let Some(store) = &session_store {
                        let _ = store.save(&mut session);
                    }
                    // M6.20 BUG M2 + M3: fork mints a fresh session id;
                    // clear yolo flag and reset permission mode same as
                    // /load.
                    crate::permissions::ApprovalSink::reset_session_flag(approver.as_ref());
                    let _ = crate::permissions::take_pre_plan_mode();
                    crate::permissions::set_current_mode_and_broadcast(perm_mode);
                    println!(
                        "{COLOR_DIM}/fork: forked {old_id} → {} ({} → {} messages){COLOR_RESET}",
                        session.id,
                        history.len(),
                        summary_history.len()
                    );
                }
                SlashCommand::Doctor { fix } => {
                    println!(
                        "{COLOR_DIM}── {} diagnostics ──{COLOR_RESET}",
                        crate::branding::current().name
                    );
                    let v = crate::version::info();
                    println!("{COLOR_DIM}version:    {}{COLOR_RESET}", v.version);
                    println!(
                        "{COLOR_DIM}revision:   {}{} ({}){COLOR_RESET}",
                        v.git_sha,
                        if v.git_dirty { "+dirty" } else { "" },
                        v.git_branch
                    );
                    println!(
                        "{COLOR_DIM}built:      {} ({}){COLOR_RESET}",
                        v.build_time, v.build_profile
                    );
                    println!("{COLOR_DIM}model:      {}{COLOR_RESET}", config.model);
                    println!(
                        "{COLOR_DIM}provider:   {}{COLOR_RESET}",
                        config.detect_provider().unwrap_or("unknown")
                    );
                    println!(
                        "{COLOR_DIM}api key:    {}{COLOR_RESET}",
                        if config.api_key_from_env().is_some() {
                            "set ✓"
                        } else {
                            "MISSING ✗"
                        }
                    );
                    println!("{COLOR_DIM}config:     {}{COLOR_RESET}", {
                        let paths = AppConfig::user_config_paths();
                        paths
                            .iter()
                            .find(|p| p.exists())
                            .map(|p| format!("{} ✓", p.display()))
                            .unwrap_or_else(|| {
                                paths
                                    .first()
                                    .map(|p| format!("{} (not found)", p.display()))
                                    .unwrap_or_else(|| "none".into())
                            })
                    });
                    println!(
                        "{COLOR_DIM}sandbox:    {}{COLOR_RESET}",
                        crate::sandbox::Sandbox::root()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "disabled".into())
                    );
                    println!(
                        "{COLOR_DIM}sessions:   {}{COLOR_RESET}",
                        crate::session::SessionStore::default_path()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "none".into())
                    );
                    println!(
                        "{COLOR_DIM}memory:     {}{COLOR_RESET}",
                        crate::memory::MemoryStore::default_path()
                            .map(|p| if p.exists() {
                                format!("{} ✓", p.display())
                            } else {
                                format!("{} (empty)", p.display())
                            })
                            .unwrap_or_else(|| "none".into())
                    );
                    println!(
                        "{COLOR_DIM}tmux:       {}{COLOR_RESET}",
                        if crate::team::has_tmux() {
                            "available ✓"
                        } else {
                            "not found"
                        }
                    );
                    println!(
                        "{COLOR_DIM}browser:    {}{COLOR_RESET}",
                        crate::browser_cdp::doctor_summary()
                    );
                    println!(
                        "{COLOR_DIM}tools:      {} registered{COLOR_RESET}",
                        tool_registry.names().len()
                    );
                    println!(
                        "{COLOR_DIM}history:    {} messages{COLOR_RESET}",
                        agent.history_snapshot().len()
                    );
                    let report = crate::doctor::diagnose();
                    let section = crate::doctor::render(&report);
                    if !section.is_empty() {
                        print!("{section}");
                    }
                    if fix {
                        if report.has_installable_gaps() {
                            println!("{COLOR_DIM}── installing missing agent dependencies ──{COLOR_RESET}");
                            print!("{}", crate::doctor::apply(&report));
                        } else if report.found {
                            println!(
                                "{COLOR_DIM}--fix: nothing to install — all agent dependencies satisfied{COLOR_RESET}"
                            );
                        } else {
                            println!(
                                "{COLOR_DIM}--fix: no agent manifest in this workspace (nothing to install){COLOR_RESET}"
                            );
                        }
                    }
                }
                SlashCommand::Permissions(mode) => {
                    if mode.is_empty() {
                        let cur = crate::permissions::current_mode();
                        let label = match cur {
                            PermissionMode::Auto => "auto",
                            PermissionMode::Ask => "ask",
                            PermissionMode::Plan => "plan",
                            PermissionMode::LineGated => "linegated",
                            PermissionMode::TelegramGated => "telegramgated",
                            PermissionMode::MessengerGated => "messengergated",
                        };
                        println!(
                            "{COLOR_DIM}permissions: {label} (auto = never prompt, ask = prompt on mutating tools, plan = read-only exploration; mutating tools blocked, linegated = approval routed to LINE chat — auto-active while LINE is paired, see chapter 21){COLOR_RESET}"
                        );
                    } else if let Some(msg) = (match mode.as_str() {
                        "auto" | "yolo" => Some(PermissionMode::Auto),
                        "ask" | "default" => Some(PermissionMode::Ask),
                        _ => None,
                    })
                    .and_then(crate::policy::permission_mode_refusal)
                    {
                        println!("{COLOR_DIM}{msg}{COLOR_RESET}");
                    } else {
                        match mode.as_str() {
                            "auto" | "yolo" => {
                                agent.permission_mode = PermissionMode::Auto;
                                crate::permissions::set_current_mode_and_broadcast(
                                    PermissionMode::Auto,
                                );
                                let note = persist_permission_mode_cli("auto");
                                println!("{COLOR_DIM}permissions → auto (no prompts) ({note}){COLOR_RESET}");
                            }
                            "ask" | "default" => {
                                agent.permission_mode = PermissionMode::Ask;
                                crate::permissions::set_current_mode_and_broadcast(
                                    PermissionMode::Ask,
                                );
                                let note = persist_permission_mode_cli("ask");
                                println!("{COLOR_DIM}permissions → ask ({note}){COLOR_RESET}");
                            }
                            "linegated" | "line" => {
                                // LINE bridge state lives in the
                                // shared_session worker (GUI / --serve);
                                // the CLI REPL doesn't host one. Tell the
                                // user where to go instead of leaving them
                                // wondering whether the command silently
                                // worked.
                                println!(
                                    "{COLOR_YELLOW}linegated is only available in GUI / --serve mode (CLI REPL doesn't host the LINE bridge — see chapter 21){COLOR_RESET}"
                                );
                            }
                            _ => {
                                println!("{COLOR_YELLOW}usage: /permissions auto|ask|linegated{COLOR_RESET}");
                            }
                        }
                    }
                }
                SlashCommand::Plan(arg) => {
                    let arg = arg.trim().to_lowercase();
                    let cur = crate::permissions::current_mode();
                    match arg.as_str() {
                        "" | "on" | "enter" | "start" => {
                            if matches!(cur, PermissionMode::Plan) {
                                println!("{COLOR_DIM}Already in plan mode.{COLOR_RESET}");
                            } else {
                                crate::permissions::stash_pre_plan_mode(cur);
                                crate::permissions::set_current_mode_and_broadcast(
                                    PermissionMode::Plan,
                                );
                                println!(
                                    "{COLOR_DIM}plan mode active — mutating tools blocked. Ask the model to call SubmitPlan.{COLOR_RESET}"
                                );
                            }
                        }
                        "exit" | "off" | "cancel" | "stop" | "abort" => {
                            let restored = crate::permissions::take_pre_plan_mode()
                                .unwrap_or(PermissionMode::Ask);
                            crate::permissions::set_current_mode_and_broadcast(restored);
                            crate::tools::plan_state::clear();
                            println!(
                                "{COLOR_DIM}plan mode cleared — restored to {restored:?}.{COLOR_RESET}"
                            );
                        }
                        "status" | "show" => {
                            let plan = crate::tools::plan_state::get();
                            let summary = match plan {
                                Some(p) => {
                                    format!(" — active plan {} ({} step(s))", p.id, p.steps.len())
                                }
                                None => String::new(),
                            };
                            println!("{COLOR_DIM}permission mode: {cur:?}{summary}{COLOR_RESET}");
                        }
                        _ => println!(
                            "{COLOR_YELLOW}usage: /plan [enter | exit | status]{COLOR_RESET}"
                        ),
                    }
                }
                SlashCommand::PolicyStatus => {
                    println!("{COLOR_DIM}{}{COLOR_RESET}", crate::policy::status_text());
                }
                SlashCommand::Sso { sub } => {
                    let active = crate::policy::active();
                    let policy = active.and_then(|a| a.policy.policies.sso.as_ref());
                    let policy = match policy {
                        Some(p) => p.clone(),
                        None => {
                            println!(
                                "{COLOR_YELLOW}no SSO policy active — /sso requires policies.sso.enabled in the org policy{COLOR_RESET}"
                            );
                            continue;
                        }
                    };
                    if !policy.enabled {
                        println!(
                            "{COLOR_YELLOW}policies.sso.enabled is false — nothing to do{COLOR_RESET}"
                        );
                        continue;
                    }
                    match sub {
                        SsoSubcommand::Status => {
                            println!("{COLOR_DIM}{}{COLOR_RESET}", crate::sso::status(&policy));
                        }
                        SsoSubcommand::Login => match crate::sso::login(&policy).await {
                            Ok(s) => {
                                let who = s
                                    .email
                                    .clone()
                                    .or(s.name.clone())
                                    .or(s.sub.clone())
                                    .unwrap_or_else(|| "(no identity claim)".into());
                                println!(
                                    "{COLOR_DIM}✓ signed in as {who} (issuer: {}){COLOR_RESET}",
                                    s.issuer
                                );
                            }
                            Err(e) => {
                                println!("{COLOR_YELLOW}/sso login failed: {e}{COLOR_RESET}");
                            }
                        },
                        SsoSubcommand::Logout => match crate::sso::logout(&policy) {
                            Ok(()) => println!(
                                "{COLOR_DIM}signed out (cached tokens cleared){COLOR_RESET}"
                            ),
                            Err(e) => {
                                println!("{COLOR_YELLOW}/sso logout failed: {e}{COLOR_RESET}")
                            }
                        },
                    }
                }
                SlashCommand::Skills => {
                    let store = crate::skills::SkillStore::discover();
                    if store.skills.is_empty() {
                        println!("{COLOR_DIM}no skills found{COLOR_RESET}");
                        println!(
                            "{COLOR_DIM}  add skills to .thclaws/skills/ or ~/.config/thclaws/skills/{COLOR_RESET}"
                        );
                    } else {
                        let home = crate::util::home_dir().unwrap_or_default();
                        let project_prefix = std::env::current_dir()
                            .map(|p| p.join(".thclaws/skills"))
                            .unwrap_or_default();
                        let user_prefix = home.join(format!(".config/{}/skills", crate::profile::app_dir_name()));
                        let claude_prefix = home.join(".claude/skills");

                        let level_of = |dir: &std::path::Path| -> &str {
                            if dir.starts_with(&project_prefix) {
                                "project"
                            } else if dir.starts_with(&user_prefix) {
                                "user"
                            } else if dir.starts_with(&claude_prefix) {
                                "claude"
                            } else {
                                "?"
                            }
                        };

                        let mut rows: Vec<(&str, &str, bool)> = store
                            .skills
                            .values()
                            .map(|s| {
                                (
                                    s.name.as_str(),
                                    level_of(&s.dir),
                                    s.dir.join("scripts").exists(),
                                )
                            })
                            .collect();
                        rows.sort_by_key(|r| r.0);
                        for (name, level, has_scripts) in &rows {
                            println!(
                                "{COLOR_DIM}  {}{} ({}){COLOR_RESET}",
                                name,
                                if *has_scripts { " [+scripts]" } else { "" },
                                level,
                            );
                        }
                        println!(
                            "{COLOR_DIM}({} skill(s) — use /skill show <name> for details){COLOR_RESET}",
                            store.skills.len()
                        );
                    }
                }
                SlashCommand::SkillShow(name) => {
                    let store = crate::skills::SkillStore::discover();
                    let home = crate::util::home_dir().unwrap_or_default();
                    let project_prefix = std::env::current_dir()
                        .map(|p| p.join(".thclaws/skills"))
                        .unwrap_or_default();
                    let user_prefix = home.join(format!(".config/{}/skills", crate::profile::app_dir_name()));
                    let skill_level = |dir: &std::path::Path| -> &str {
                        if dir.starts_with(&project_prefix) {
                            "project"
                        } else if dir.starts_with(&user_prefix) {
                            "user"
                        } else {
                            "system"
                        }
                    };
                    match store.get(&name) {
                        Some(skill) => {
                            let scripts = if skill.dir.join("scripts").exists() {
                                " [+scripts]"
                            } else {
                                ""
                            };
                            println!(
                                "{COLOR_DIM}{}{} — {}{COLOR_RESET}",
                                skill.name, scripts, skill.description,
                            );
                            if !skill.when_to_use.is_empty() {
                                println!(
                                    "{COLOR_DIM}when to use: {}{COLOR_RESET}",
                                    skill.when_to_use
                                );
                            }
                            println!("{COLOR_DIM}level: {}{COLOR_RESET}", skill_level(&skill.dir));
                            println!("{COLOR_DIM}path:  {}{COLOR_RESET}", skill.dir.display());
                        }
                        None => {
                            println!(
                                "{COLOR_YELLOW}unknown skill: '{name}' — run /skills to list{COLOR_RESET}"
                            );
                        }
                    }
                }
                SlashCommand::SkillInstall {
                    git_url,
                    name,
                    project,
                } => {
                    // Resolve the argument: if it parses as a URL (http/https/git@/.zip)
                    // or a `<repo>#<branch>:<subpath>` extension, install
                    // directly. Otherwise treat it as a marketplace name
                    // and look up the install_url from the catalogue.
                    crate::marketplace::refresh_private().await;
                    let (effective_url, effective_name, abort_msg) =
                        resolve_skill_install_target(&git_url, name.as_deref());
                    if let Some(msg) = abort_msg {
                        println!("{COLOR_YELLOW}{msg}{COLOR_RESET}");
                    } else {
                        match crate::skills::install_from_url(
                            &effective_url,
                            effective_name.as_deref(),
                            project,
                        )
                        .await
                        {
                            Ok(report) => {
                                for line in report {
                                    println!("{COLOR_DIM}  {line}{COLOR_RESET}");
                                }
                                // Refresh both the shared SkillStore (so the
                                // Skill tool can load the new content) and the
                                // local `skill_names` (so `/<skill-name>` works
                                // without restart).
                                let refreshed = crate::skills::SkillStore::discover();
                                skill_names = refreshed.skills.keys().cloned().collect();
                                if let Some(handle) = &skill_store_handle {
                                    if let Ok(mut store) = handle.lock() {
                                        *store = refreshed;
                                    }
                                }
                                // Refresh the system prompt's skill catalogue
                                // section so the model sees the newly-installed
                                // skill on the very next turn (not just `/reload`).
                                refresh_repl_system_prompt(
                                    &mut agent,
                                    &mut system,
                                    &factory_snapshot,
                                    &tool_registry,
                                    &config,
                                    &cwd,
                                    &skill_store_handle,
                                    &mcp_clients,
                                    &system_addendum,
                                );
                            }
                            Err(e) => {
                                println!("{COLOR_YELLOW}skill install failed: {e}{COLOR_RESET}");
                            }
                        }
                    }
                }
                SlashCommand::SkillUpdate { name, project } => {
                    crate::marketplace::refresh_private().await;
                    let (url, _, abort_msg) = resolve_skill_install_target(&name, None);
                    if let Some(msg) = abort_msg {
                        println!("{COLOR_YELLOW}{msg}{COLOR_RESET}");
                    } else {
                        match crate::skills::update_from_url(&url, &name, project).await {
                            Ok(report) => {
                                for line in report {
                                    println!("{COLOR_DIM}  {line}{COLOR_RESET}");
                                }
                                let refreshed = crate::skills::SkillStore::discover();
                                skill_names = refreshed.skills.keys().cloned().collect();
                                if let Some(handle) = &skill_store_handle {
                                    if let Ok(mut store) = handle.lock() {
                                        *store = refreshed;
                                    }
                                }
                                refresh_repl_system_prompt(
                                    &mut agent,
                                    &mut system,
                                    &factory_snapshot,
                                    &tool_registry,
                                    &config,
                                    &cwd,
                                    &skill_store_handle,
                                    &mcp_clients,
                                    &system_addendum,
                                );
                            }
                            Err(e) => {
                                println!("{COLOR_YELLOW}skill update failed: {e}{COLOR_RESET}");
                            }
                        }
                    }
                }
                SlashCommand::SkillMarketplace { refresh } => {
                    if refresh {
                        match crate::marketplace::refresh_from_remote().await {
                            Ok(out) => {
                                println!(
                                    "{COLOR_DIM}refreshed marketplace from {} — {} skill(s){COLOR_RESET}",
                                    crate::marketplace::REMOTE_URL,
                                    out.skill_count
                                );
                            }
                            Err(e) => {
                                println!(
                                    "{COLOR_YELLOW}refresh failed ({e}); using cached/baseline catalogue{COLOR_RESET}"
                                );
                            }
                        }
                    }
                    let mp = crate::marketplace::load();
                    let age_suffix = match crate::marketplace::cache_age_label() {
                        Some(label) => format!(", {label}"),
                        None => String::new(),
                    };
                    println!(
                        "{COLOR_DIM}marketplace ({}, {} skill(s){age_suffix}){COLOR_RESET}",
                        mp.source,
                        mp.skills.len(),
                    );
                    // Group by category so the listing reads like a catalog.
                    let mut by_cat: std::collections::BTreeMap<
                        String,
                        Vec<&crate::marketplace::MarketplaceSkill>,
                    > = std::collections::BTreeMap::new();
                    for s in &mp.skills {
                        let cat = if s.category.is_empty() {
                            "other".to_string()
                        } else {
                            s.category.clone()
                        };
                        by_cat.entry(cat).or_default().push(s);
                    }
                    for (cat, skills) in by_cat {
                        println!("{COLOR_DIM}── {cat} ──{COLOR_RESET}");
                        for s in skills {
                            let tags = crate::marketplace::entry_tags(s);
                            println!(
                                "{COLOR_DIM}  {:<24}{tags} — {}{COLOR_RESET}",
                                s.name,
                                s.short_line()
                            );
                        }
                    }
                    println!(
                        "{COLOR_DIM}install with: /skill install <name>   |   detail: /skill info <name>{COLOR_RESET}"
                    );
                }
                SlashCommand::SkillSearch(query) => {
                    let mp = crate::marketplace::load();
                    let hits = mp.search(&query);
                    if hits.is_empty() {
                        println!(
                            "{COLOR_DIM}no matches for '{query}' — try /skill marketplace to browse all{COLOR_RESET}"
                        );
                    } else {
                        println!(
                            "{COLOR_DIM}{} match(es) for '{query}':{COLOR_RESET}",
                            hits.len()
                        );
                        for s in hits {
                            println!(
                                "{COLOR_DIM}  {:<24} — {}{COLOR_RESET}",
                                s.name,
                                s.short_line()
                            );
                        }
                    }
                }
                SlashCommand::SkillInfo(name) => {
                    let mp = crate::marketplace::load();
                    match mp.find(&name) {
                        Some(s) => {
                            println!("{COLOR_DIM}name:        {}{COLOR_RESET}", s.name);
                            println!("{COLOR_DIM}description: {}{COLOR_RESET}", s.description);
                            if !s.category.is_empty() {
                                println!("{COLOR_DIM}category:    {}{COLOR_RESET}", s.category);
                            }
                            println!(
                                "{COLOR_DIM}license:     {} ({}){COLOR_RESET}",
                                s.license, s.license_tier
                            );
                            if !s.source_repo.is_empty() {
                                println!(
                                    "{COLOR_DIM}source:      {}{}{COLOR_RESET}",
                                    s.source_repo,
                                    if s.source_path.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" ({})", s.source_path)
                                    }
                                );
                            }
                            if !s.homepage.is_empty() {
                                println!("{COLOR_DIM}homepage:    {}{COLOR_RESET}", s.homepage);
                            }
                            match (s.license_tier.as_str(), s.install_url.as_ref()) {
                                ("linked-only", _) => {
                                    println!(
                                        "{COLOR_YELLOW}install:     not redistributable — install from {}{COLOR_RESET}",
                                        if s.homepage.is_empty() {
                                            "the upstream repo"
                                        } else {
                                            &s.homepage
                                        }
                                    );
                                }
                                (_, Some(url)) => {
                                    println!(
                                        "{COLOR_DIM}install:     /skill install {} (resolves to {url}){COLOR_RESET}",
                                        s.name
                                    );
                                }
                                (_, None) => {
                                    println!(
                                        "{COLOR_YELLOW}install:     no install_url in catalogue{COLOR_RESET}"
                                    );
                                }
                            }
                        }
                        None => {
                            println!(
                                "{COLOR_YELLOW}no skill named '{name}' in marketplace — try /skill search <query>{COLOR_RESET}"
                            );
                        }
                    }
                }
                SlashCommand::SubagentMarketplace { refresh } => {
                    if refresh {
                        if let Err(e) = crate::marketplace::refresh_from_remote().await {
                            println!("{COLOR_YELLOW}refresh failed ({e}){COLOR_RESET}");
                        }
                    }
                    let mp = crate::marketplace::load();
                    let age_suffix = match crate::marketplace::cache_age_label() {
                        Some(label) => format!(", {label}"),
                        None => String::new(),
                    };
                    println!(
                        "{COLOR_DIM}marketplace ({}, {} subagent(s){age_suffix}){COLOR_RESET}",
                        mp.source,
                        mp.subagents.len(),
                    );
                    let mut by_cat: std::collections::BTreeMap<
                        String,
                        Vec<&crate::marketplace::MarketplaceSubagent>,
                    > = std::collections::BTreeMap::new();
                    for s in &mp.subagents {
                        let cat = if s.category.is_empty() {
                            "other".to_string()
                        } else {
                            s.category.clone()
                        };
                        by_cat.entry(cat).or_default().push(s);
                    }
                    for (cat, items) in by_cat {
                        println!("{COLOR_DIM}── {cat} ──{COLOR_RESET}");
                        for s in items {
                            let tags = crate::marketplace::entry_tags(s);
                            println!(
                                "{COLOR_DIM}  {:<24}{tags} — {}{COLOR_RESET}",
                                s.name,
                                s.short_line()
                            );
                        }
                    }
                    println!(
                        "{COLOR_DIM}install with: /subagent install <name>   |   detail: /subagent info <name>{COLOR_RESET}"
                    );
                }
                SlashCommand::SubagentSearch(query) => {
                    let mp = crate::marketplace::load();
                    let hits = mp.search_subagent(&query);
                    if hits.is_empty() {
                        println!(
                            "{COLOR_DIM}no matches for '{query}' — try /subagent marketplace to browse all{COLOR_RESET}"
                        );
                    } else {
                        println!(
                            "{COLOR_DIM}{} match(es) for '{query}':{COLOR_RESET}",
                            hits.len()
                        );
                        for s in hits {
                            println!(
                                "{COLOR_DIM}  {:<24} — {}{COLOR_RESET}",
                                s.name,
                                s.short_line()
                            );
                        }
                    }
                }
                SlashCommand::SubagentInfo(name) => {
                    let mp = crate::marketplace::load();
                    match mp.find_subagent(&name) {
                        Some(s) => {
                            println!("{COLOR_DIM}name:        {}{COLOR_RESET}", s.name);
                            println!("{COLOR_DIM}description: {}{COLOR_RESET}", s.description);
                            if !s.category.is_empty() {
                                println!("{COLOR_DIM}category:    {}{COLOR_RESET}", s.category);
                            }
                            println!(
                                "{COLOR_DIM}license:     {} ({}){COLOR_RESET}",
                                s.license, s.license_tier
                            );
                            if !s.homepage.is_empty() {
                                println!("{COLOR_DIM}homepage:    {}{COLOR_RESET}", s.homepage);
                            }
                            match (s.license_tier.as_str(), s.install_url.as_ref()) {
                                ("linked-only", _) => {
                                    println!(
                                        "{COLOR_YELLOW}install:     not redistributable — install from {}{COLOR_RESET}",
                                        if s.homepage.is_empty() {
                                            "the upstream repo"
                                        } else {
                                            &s.homepage
                                        }
                                    );
                                }
                                (_, Some(url)) => {
                                    println!(
                                        "{COLOR_DIM}install:     /subagent install {} (resolves to {url}){COLOR_RESET}",
                                        s.name
                                    );
                                }
                                (_, None) => {
                                    println!(
                                        "{COLOR_YELLOW}install:     no install_url in catalogue{COLOR_RESET}"
                                    );
                                }
                            }
                        }
                        None => {
                            println!(
                                "{COLOR_YELLOW}no subagent named '{name}' in marketplace — try /subagent search <query>{COLOR_RESET}"
                            );
                        }
                    }
                }
                SlashCommand::SubagentInstall { arg, name, project } => {
                    crate::marketplace::refresh_private().await;
                    let (effective_url, abort_msg) =
                        crate::agent_defs::resolve_subagent_install_target(&arg);
                    if let Some(msg) = abort_msg {
                        println!("{COLOR_YELLOW}{msg}{COLOR_RESET}");
                    } else {
                        match crate::agent_defs::install_subagent_from_url(
                            &effective_url,
                            name.as_deref(),
                            project,
                        )
                        .await
                        {
                            Ok(report) => {
                                for line in report {
                                    println!("{COLOR_DIM}  {line}{COLOR_RESET}");
                                }
                                println!(
                                    "{COLOR_DIM}  available to Task(agent: \"…\") / /agent on the next session{COLOR_RESET}"
                                );
                            }
                            Err(e) => {
                                println!("{COLOR_YELLOW}subagent install failed: {e}{COLOR_RESET}");
                            }
                        }
                    }
                }
                SlashCommand::Marketplace { refresh } => {
                    if refresh {
                        if let Err(e) = crate::marketplace::refresh_from_remote().await {
                            println!("{COLOR_YELLOW}refresh failed ({e}){COLOR_RESET}");
                        }
                    }
                    let mp = crate::marketplace::load();
                    println!(
                        "{COLOR_DIM}marketplace ({}): {} skill(s), {} mcp server(s), {} plugin(s), {} subagent(s){COLOR_RESET}",
                        mp.source,
                        mp.skills.len(),
                        mp.mcp_servers.len(),
                        mp.plugins.len(),
                        mp.subagents.len(),
                    );
                    println!(
                        "{COLOR_DIM}browse a type: /skill · /mcp · /plugin · /subagent  marketplace  (GUI: /marketplace opens the browser){COLOR_RESET}"
                    );
                }
                SlashCommand::McpMarketplace { refresh } => {
                    if refresh {
                        if let Err(e) = crate::marketplace::refresh_from_remote().await {
                            println!("{COLOR_YELLOW}refresh failed ({e}){COLOR_RESET}");
                        }
                    }
                    let mp = crate::marketplace::load();
                    let age_suffix = match crate::marketplace::cache_age_label() {
                        Some(label) => format!(", {label}"),
                        None => String::new(),
                    };
                    println!(
                        "{COLOR_DIM}MCP marketplace ({}, {} server(s){age_suffix}){COLOR_RESET}",
                        mp.source,
                        mp.mcp_servers.len(),
                    );
                    let mut by_cat: std::collections::BTreeMap<
                        String,
                        Vec<&crate::marketplace::MarketplaceMcpServer>,
                    > = std::collections::BTreeMap::new();
                    for s in &mp.mcp_servers {
                        let cat = if s.category.is_empty() {
                            "other".into()
                        } else {
                            s.category.clone()
                        };
                        by_cat.entry(cat).or_default().push(s);
                    }
                    for (cat, servers) in by_cat {
                        println!("{COLOR_DIM}── {cat} ──{COLOR_RESET}");
                        for s in servers {
                            let tport = if s.transport == "sse" {
                                " [hosted]"
                            } else {
                                ""
                            };
                            let tags = crate::marketplace::entry_tags(s);
                            println!(
                                "{COLOR_DIM}  {:<24}{tport}{tags} — {}{COLOR_RESET}",
                                s.name,
                                s.short_line()
                            );
                        }
                    }
                    println!(
                        "{COLOR_DIM}install with: /mcp install <name>   |   detail: /mcp info <name>{COLOR_RESET}"
                    );
                }
                SlashCommand::McpSearch(query) => {
                    let mp = crate::marketplace::load();
                    let hits = mp.search_mcp(&query);
                    if hits.is_empty() {
                        println!(
                            "{COLOR_DIM}no matches for '{query}' — try /mcp marketplace{COLOR_RESET}"
                        );
                    } else {
                        println!(
                            "{COLOR_DIM}{} match(es) for '{query}':{COLOR_RESET}",
                            hits.len()
                        );
                        for s in hits {
                            println!(
                                "{COLOR_DIM}  {:<24} — {}{COLOR_RESET}",
                                s.name,
                                s.short_line()
                            );
                        }
                    }
                }
                SlashCommand::McpInfo(name) => {
                    let mp = crate::marketplace::load();
                    match mp.find_mcp(&name) {
                        Some(s) => {
                            println!("{COLOR_DIM}name:         {}{COLOR_RESET}", s.name);
                            println!("{COLOR_DIM}description:  {}{COLOR_RESET}", s.description);
                            if !s.category.is_empty() {
                                println!("{COLOR_DIM}category:     {}{COLOR_RESET}", s.category);
                            }
                            println!(
                                "{COLOR_DIM}license:      {} ({}){COLOR_RESET}",
                                s.license, s.license_tier
                            );
                            println!("{COLOR_DIM}transport:    {}{COLOR_RESET}", s.transport);
                            if s.transport == "stdio" && !s.command.is_empty() {
                                let argv = if s.args.is_empty() {
                                    s.command.clone()
                                } else {
                                    format!("{} {}", s.command, s.args.join(" "))
                                };
                                println!("{COLOR_DIM}command:      {}{COLOR_RESET}", argv);
                            }
                            if s.transport == "sse" && !s.url.is_empty() {
                                println!("{COLOR_DIM}url:          {}{COLOR_RESET}", s.url);
                            }
                            if let Some(src) = &s.install_url {
                                println!("{COLOR_DIM}source:       {}{COLOR_RESET}", src);
                            }
                            if !s.homepage.is_empty() {
                                println!("{COLOR_DIM}homepage:     {}{COLOR_RESET}", s.homepage);
                            }
                            if let Some(msg) = &s.post_install_message {
                                println!("{COLOR_DIM}note:         {}{COLOR_RESET}", msg);
                            }
                            println!(
                                "{COLOR_DIM}install with: /mcp install {}{COLOR_RESET}",
                                s.name
                            );
                        }
                        None => println!(
                            "{COLOR_YELLOW}no MCP named '{name}' in marketplace — try /mcp search <query>{COLOR_RESET}"
                        ),
                    }
                }
                SlashCommand::McpInstall { name, user } => {
                    match install_mcp_from_marketplace(&name, user).await {
                        Ok(report) => {
                            for line in report {
                                println!("{COLOR_DIM}  {line}{COLOR_RESET}");
                            }
                        }
                        Err(e) => println!("{COLOR_YELLOW}mcp install failed: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::PluginMarketplace { refresh } => {
                    if refresh {
                        if let Err(e) = crate::marketplace::refresh_from_remote().await {
                            println!("{COLOR_YELLOW}refresh failed ({e}){COLOR_RESET}");
                        }
                    }
                    let mp = crate::marketplace::load();
                    let age_suffix = match crate::marketplace::cache_age_label() {
                        Some(label) => format!(", {label}"),
                        None => String::new(),
                    };
                    println!(
                        "{COLOR_DIM}plugin marketplace ({}, {} plugin(s){age_suffix}){COLOR_RESET}",
                        mp.source,
                        mp.plugins.len(),
                    );
                    let mut by_cat: std::collections::BTreeMap<
                        String,
                        Vec<&crate::marketplace::MarketplacePlugin>,
                    > = std::collections::BTreeMap::new();
                    for p in &mp.plugins {
                        let cat = if p.category.is_empty() {
                            "other".into()
                        } else {
                            p.category.clone()
                        };
                        by_cat.entry(cat).or_default().push(p);
                    }
                    for (cat, plugins) in by_cat {
                        println!("{COLOR_DIM}── {cat} ──{COLOR_RESET}");
                        for p in plugins {
                            let tags = crate::marketplace::entry_tags(p);
                            println!(
                                "{COLOR_DIM}  {:<24}{tags} — {}{COLOR_RESET}",
                                p.name,
                                p.short_line()
                            );
                        }
                    }
                    println!(
                        "{COLOR_DIM}install with: /plugin install <name>   |   detail: /plugin info <name>{COLOR_RESET}"
                    );
                }
                SlashCommand::PluginSearch(query) => {
                    let mp = crate::marketplace::load();
                    let hits = mp.search_plugin(&query);
                    if hits.is_empty() {
                        println!(
                            "{COLOR_DIM}no matches for '{query}' — try /plugin marketplace{COLOR_RESET}"
                        );
                    } else {
                        println!(
                            "{COLOR_DIM}{} match(es) for '{query}':{COLOR_RESET}",
                            hits.len()
                        );
                        for p in hits {
                            println!(
                                "{COLOR_DIM}  {:<24} — {}{COLOR_RESET}",
                                p.name,
                                p.short_line()
                            );
                        }
                    }
                }
                SlashCommand::PluginInfo(name) => {
                    let mp = crate::marketplace::load();
                    match mp.find_plugin(&name) {
                        Some(p) => {
                            println!("{COLOR_DIM}name:         {}{COLOR_RESET}", p.name);
                            println!("{COLOR_DIM}description:  {}{COLOR_RESET}", p.description);
                            if !p.category.is_empty() {
                                println!("{COLOR_DIM}category:     {}{COLOR_RESET}", p.category);
                            }
                            println!(
                                "{COLOR_DIM}license:      {} ({}){COLOR_RESET}",
                                p.license, p.license_tier
                            );
                            if !p.homepage.is_empty() {
                                println!("{COLOR_DIM}homepage:     {}{COLOR_RESET}", p.homepage);
                            }
                            println!(
                                "{COLOR_DIM}install with: /plugin install {} (resolves to {}){COLOR_RESET}",
                                p.name, p.install_url
                            );
                        }
                        None => println!(
                            "{COLOR_YELLOW}no plugin named '{name}' in marketplace — try /plugin search <query>{COLOR_RESET}"
                        ),
                    }
                }
                SlashCommand::Team => {
                    let session = "thclaws-team";
                    if crate::team::has_tmux() {
                        let exists = std::process::Command::new("tmux")
                            .args(["has-session", "-t", session])
                            .output()
                            .map(|o| o.status.success())
                            .unwrap_or(false);
                        if exists {
                            println!(
                                "{COLOR_DIM}attaching to tmux session '{session}'...{COLOR_RESET}"
                            );
                            println!(
                                "{COLOR_DIM}(press Ctrl+B then D to detach back here){COLOR_RESET}"
                            );
                            let _ = std::process::Command::new("tmux")
                                .args(["attach", "-t", session])
                                .status();
                        } else {
                            // List team status from mailbox.
                            let team_dir = crate::team::Mailbox::default_dir();
                            let mailbox = crate::team::Mailbox::new(team_dir);
                            match mailbox.all_status() {
                                Ok(agents) if agents.is_empty() => {
                                    println!("{COLOR_DIM}no team agents found{COLOR_RESET}");
                                }
                                Ok(agents) => {
                                    println!(
                                        "{COLOR_DIM}Team agents (no tmux session):{COLOR_RESET}"
                                    );
                                    for a in &agents {
                                        let task = a.current_task.as_deref().unwrap_or("-");
                                        println!(
                                            "{COLOR_DIM}  {} — {} (task: {}){COLOR_RESET}",
                                            a.agent, a.status, task
                                        );
                                    }
                                }
                                Err(_) => {
                                    println!("{COLOR_DIM}no team configured{COLOR_RESET}");
                                }
                            }
                        }
                    } else {
                        println!("{COLOR_YELLOW}tmux not installed — install with: brew install tmux{COLOR_RESET}");
                    }
                }
                SlashCommand::Usage => {
                    let tracker =
                        crate::usage::UsageTracker::new(crate::usage::UsageTracker::default_path());
                    println!("{COLOR_DIM}{}{COLOR_RESET}", tracker.summary());
                }
                SlashCommand::Kms => {
                    let all = crate::kms::list_all();
                    if all.is_empty() {
                        println!(
                            "{COLOR_DIM}no knowledge bases yet — try: /kms new default{COLOR_RESET}"
                        );
                    } else {
                        let active: std::collections::HashSet<&String> =
                            config.kms_active.iter().collect();
                        for k in &all {
                            let marker = if active.contains(&k.name) { "*" } else { " " };
                            println!(
                                "{COLOR_DIM}  {marker} {:<16} ({}){COLOR_RESET}",
                                k.name,
                                k.scope.as_str()
                            );
                        }
                        println!(
                            "{COLOR_DIM}(* = attached to this project; toggle with /kms use | /kms off){COLOR_RESET}"
                        );
                    }
                }
                SlashCommand::KmsNew { name, project } => {
                    // Default (project) reuses an existing same-named KMS in
                    // any scope; `--user` stays an explicit global opt-in.
                    let res = if project {
                        crate::kms::ensure_default(&name)
                    } else {
                        crate::kms::create(&name, crate::kms::KmsScope::User)
                    };
                    match res {
                        Ok(k) => println!(
                            "{COLOR_DIM}created KMS '{}' ({}) → {}{COLOR_RESET}",
                            k.name,
                            k.scope.as_str(),
                            k.root.display()
                        ),
                        Err(e) => println!("{COLOR_YELLOW}create failed: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::KmsUse(name) => {
                    // Settle on the base's real name before anything is compared or
                    // saved: `resolve` also finds a base by slug, and recording the
                    // spelling that found it would attach one base under two names.
                    let name = crate::kms::resolve(&name).map(|k| k.name).unwrap_or(name);
                    if crate::kms::resolve(&name).is_none() {
                        println!(
                            "{COLOR_YELLOW}no KMS named '{name}' (try /kms list or /kms new {name}){COLOR_RESET}"
                        );
                    } else if config.kms_active.iter().any(|n| n == &name) {
                        println!("{COLOR_DIM}KMS '{name}' already attached{COLOR_RESET}");
                    } else {
                        config.kms_active.push(name.clone());
                        if let Err(e) = ProjectConfig::set_active_kms(config.kms_active.clone()) {
                            println!("{COLOR_YELLOW}save failed: {e}{COLOR_RESET}");
                        } else {
                            // Refresh system prompt so the newly-attached KMS
                            // appears in the # KMS section on the next turn —
                            // pre-fix this used to print "restart chat or start
                            // a new turn to pick it up" because self.system was
                            // captured at REPL startup and never refreshed.
                            refresh_repl_system_prompt(
                                &mut agent,
                                &mut system,
                                &factory_snapshot,
                                &tool_registry,
                                &config,
                                &cwd,
                                &skill_store_handle,
                                &mcp_clients,
                                &system_addendum,
                            );
                            println!(
                                "{COLOR_DIM}KMS '{name}' attached{COLOR_RESET}"
                            );
                        }
                    }
                }
                SlashCommand::KmsOff(name) => {
                    // Settle on the base's real name before anything is compared or
                    // saved: `resolve` also finds a base by slug, and recording the
                    // spelling that found it would attach one base under two names.
                    let name = crate::kms::resolve(&name).map(|k| k.name).unwrap_or(name);
                    let before = config.kms_active.len();
                    config.kms_active.retain(|n| n != &name);
                    if config.kms_active.len() == before {
                        println!("{COLOR_DIM}KMS '{name}' was not attached{COLOR_RESET}");
                    } else if let Err(e) = ProjectConfig::set_active_kms(config.kms_active.clone())
                    {
                        println!("{COLOR_YELLOW}save failed: {e}{COLOR_RESET}");
                    } else {
                        refresh_repl_system_prompt(
                            &mut agent,
                            &mut system,
                            &factory_snapshot,
                            &tool_registry,
                            &config,
                            &cwd,
                            &skill_store_handle,
                            &mcp_clients,
                            &system_addendum,
                        );
                        println!(
                            "{COLOR_DIM}KMS '{name}' detached{COLOR_RESET}"
                        );
                    }
                }
                SlashCommand::KmsShow(name) => match crate::kms::resolve(&name) {
                    Some(k) => {
                        let body = k.read_index();
                        if body.trim().is_empty() {
                            println!(
                                    "{COLOR_DIM}KMS '{name}' index is empty — populate it at {}{COLOR_RESET}",
                                    k.index_path().display()
                                );
                        } else {
                            println!("{body}");
                        }
                    }
                    None => println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}"),
                },
                SlashCommand::KmsIngest {
                    name,
                    file,
                    alias,
                    force,
                } => {
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!(
                            "{COLOR_YELLOW}no KMS named '{name}' (try /kms list or /kms new {name}){COLOR_RESET}"
                        );
                        continue;
                    };
                    let source = std::path::PathBuf::from(&file);
                    let source = if source.is_absolute() {
                        source
                    } else {
                        std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."))
                            .join(&source)
                    };
                    // A directory ingests every supported file under it.
                    if source.is_dir() {
                        match crate::kms::ingest_dir(&k, &source, force) {
                            Ok(r) => {
                                println!(
                                    "{COLOR_GREEN}ingested {} → {}{COLOR_RESET}",
                                    source.display(),
                                    r.summary()
                                );
                                for (path, why) in r.skipped.iter().take(10) {
                                    println!("{COLOR_DIM}  skipped {path}: {why}{COLOR_RESET}");
                                }
                            }
                            Err(e) => println!(
                                "{COLOR_YELLOW}directory ingest failed: {e}{COLOR_RESET}"
                            ),
                        }
                        continue;
                    }
                    match crate::kms::ingest(&k, &source, alias.as_deref(), force) {
                        Ok(r) => {
                            let verb = if r.overwrote { "replaced" } else { "ingested" };
                            let cascade = if r.cascaded > 0 {
                                format!(" (marked {} dependent page(s) stale)", r.cascaded)
                            } else {
                                String::new()
                            };
                            let images = if r.images_copied > 0 {
                                format!(" (+{} local image(s))", r.images_copied)
                            } else {
                                String::new()
                            };
                            println!(
                                "{COLOR_DIM}{verb} → {} — {}{images}{cascade}{}{COLOR_RESET}",
                                r.target.display(),
                                r.summary,
                                r.notes(),
                            );
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}ingest failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                // M6.25 BUG #8: URL ingest variant (CLI mirror).
                SlashCommand::KmsIngestUrl {
                    name,
                    url,
                    alias,
                    force,
                } => {
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    match crate::kms::ingest_url(&k, &url, alias.as_deref(), force).await {
                        Ok(r) => println!(
                            "{COLOR_DIM}ingested {url} → {} — {}{COLOR_RESET}",
                            r.target.display(),
                            r.summary,
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}url ingest failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                // M6.25 BUG #8: PDF ingest variant (CLI mirror).
                SlashCommand::KmsIngestPdf {
                    name,
                    file,
                    alias,
                    force,
                    vision,
                } => {
                    if vision {
                        println!(
                            "{COLOR_YELLOW}--vision ingest needs the agent loop (render + transcribe) — \
                             run it in the desktop GUI. The CLI does text-only ingest.{COLOR_RESET}"
                        );
                        continue;
                    }
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    let source = std::path::PathBuf::from(&file);
                    let source = if source.is_absolute() {
                        source
                    } else {
                        std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."))
                            .join(&source)
                    };
                    match crate::kms::ingest_pdf(&k, &source, alias.as_deref(), force, None).await {
                        Ok(r) => println!(
                            "{COLOR_DIM}ingested {} → {} — {}{COLOR_RESET}",
                            source.display(),
                            r.target.display(),
                            r.summary,
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}pdf ingest failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                // M6.28: handled above as a rewrite-before-match (so the
                // turn fires via the regular pipeline). This arm should
                // be unreachable; if the rewrite path missed (e.g. no
                // such KMS), fall through with a notice so the user
                // sees something.
                SlashCommand::KmsIngestSession { name, .. } => {
                    println!(
                        "{COLOR_YELLOW}/kms ingest {name} $ — no KMS named '{name}' \
                         (try /kms list){COLOR_RESET}"
                    );
                }
                // `/kms dump` only reaches the dispatch arm when the
                // KMS name didn't resolve. The successful path is the
                // turn-rewrite earlier in the loop body.
                SlashCommand::KmsDump { name, .. } => {
                    println!(
                        "{COLOR_YELLOW}/kms dump {name} — no KMS named '{name}' \
                         (try /kms list or /kms new {name}){COLOR_RESET}"
                    );
                }
                // Same posture as KmsDump — only fires on missing KMS;
                // happy path is the turn-rewrite above.
                SlashCommand::KmsChallenge { name, .. } => {
                    println!(
                        "{COLOR_YELLOW}/kms challenge {name} — no KMS named '{name}' \
                         (try /kms list or /kms new {name}){COLOR_RESET}"
                    );
                }
                // `/kms reconcile` is GUI-only (dispatches kms-reconcile
                // subagent as a side channel). CLI prints the standard
                // GUI-only message, same as /dream.
                SlashCommand::KmsReconcile { name, .. } => {
                    let Some(_k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    println!(
                        "{COLOR_YELLOW}/kms reconcile is only available in GUI mode \
                         (thclaws or thclaws --serve). It dispatches the built-in \
                         kms-reconcile agent as a side channel.{COLOR_RESET}"
                    );
                }
                SlashCommand::KmsMaintain { name, .. } => {
                    let Some(_k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    println!(
                        "{COLOR_YELLOW}/kms maintain is only available in GUI mode \
                         (thclaws or thclaws --serve). It dispatches the built-in \
                         kms-maintain agent as a side channel.{COLOR_RESET}"
                    );
                }
                // dev-plan/36 follow-up: `/kms search <name|*> <query>`
                // — operator-facing one-shot search. Routes through
                // the shared `run_slash_search` helper so format +
                // fallback behaviour matches what the model sees.
                SlashCommand::KmsSearch {
                    name,
                    query,
                    is_pattern,
                } => {
                    let out = crate::tools::kms::run_slash_search(&name, &query, is_pattern);
                    println!("{out}");
                }
                // dev-plan/36 Tier 3.B: rebuild the BM25 index from
                // pages/ on disk. No-op stub when the feature is off
                // (clear message; user can `cargo install --features
                // kms_search_index` or use the release binary).
                SlashCommand::KmsReindex(name) => {
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    println!("{COLOR_DIM}/kms reindex {name} — rebuilding…{COLOR_RESET}");
                    match crate::kms::reindex(&k) {
                        Ok(r) => println!(
                            "{COLOR_GREEN}/kms reindex {name} — {}{COLOR_RESET}",
                            r.summary()
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}/kms reindex {name} failed: {e}{COLOR_RESET}")
                        }
                    }
                }
                SlashCommand::KmsTrash(name) => match crate::kms_trash::apply_list(&name) {
                    Ok(msg) => println!("{COLOR_DIM}{msg}{COLOR_RESET}"),
                    Err(e) => println!("{COLOR_YELLOW}/kms trash: {e}{COLOR_RESET}"),
                },
                SlashCommand::KmsRetention { name, set } => {
                    match crate::kms_retention::apply_retention(&name, set.as_deref()) {
                        Ok(msg) => println!("{COLOR_GREEN}{msg}{COLOR_RESET}"),
                        Err(e) => println!("{COLOR_YELLOW}/kms retention: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::KmsForget(args) => match crate::kms_retention::apply_forget(&args) {
                    Ok(msg) => println!("{COLOR_GREEN}{msg}{COLOR_RESET}"),
                    Err(e) => println!("{COLOR_YELLOW}/kms forget: {e}{COLOR_RESET}"),
                },
                SlashCommand::KmsRestore { name, page } => {
                    match crate::kms_trash::apply_restore(&name, page.as_deref()) {
                        Ok(msg) => println!("{COLOR_GREEN}{msg}{COLOR_RESET}"),
                        Err(e) => println!("{COLOR_YELLOW}/kms restore: {e}{COLOR_RESET}"),
                    }
                }
                // M6.25 BUG #3: lint (CLI).
                SlashCommand::KmsEntry { name, set, clear } => {
                    let Some(kname) = name.or_else(|| config.kms_active.last().cloned()) else {
                        println!(
                            "{COLOR_YELLOW}/kms entry: no KMS attached — run `/kms use <name>` or pass a name.{COLOR_RESET}"
                        );
                        continue;
                    };
                    match crate::kms::apply_entry(&kname, set.as_deref(), clear) {
                        Ok(msg) => println!("{COLOR_DIM}{msg}{COLOR_RESET}"),
                        Err(e) => println!("{COLOR_YELLOW}/kms entry: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::KmsVerify {
                    name,
                    llm,
                    stale_days,
                    page,
                    fix,
                    ground,
                } => {
                    let Some(kname) = name.or_else(|| config.kms_active.last().cloned()) else {
                        println!(
                            "{COLOR_YELLOW}/kms verify: no KMS attached — run `/kms use <name>` or pass a name.{COLOR_RESET}"
                        );
                        continue;
                    };
                    let opts = crate::kms_verify::VerifyOptions {
                        stale_days: stale_days
                            .unwrap_or(crate::kms_verify::DEFAULT_STALE_DAYS),
                        page,
                        llm,
                        fix,
                        ground,
                    };
                    // Same reason as `/kms link --llm`: the CLI's boot
                    // provider moved into the Agent, so re-derive one.
                    let verify_provider: Option<Arc<dyn Provider>> = if llm {
                        match build_provider(&config) {
                            Ok(p) => Some(p),
                            Err(e) => {
                                println!(
                                    "{COLOR_YELLOW}/kms verify --llm: provider unavailable: {e}{COLOR_RESET}"
                                );
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    if llm {
                        println!(
                            "{COLOR_DIM}/kms verify {kname} --llm: auditing with `{}`…{COLOR_RESET}",
                            config.model
                        );
                    }
                    match crate::kms_verify::run(
                        &kname,
                        &opts,
                        verify_provider,
                        &config.model,
                        std::time::Duration::from_secs(180),
                        &crate::cancel::CancelToken::new(),
                    )
                    .await
                    {
                        Ok(msg) => println!("{msg}"),
                        Err(e) => println!("{COLOR_YELLOW}/kms verify failed: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::KmsLint(name) => {
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    match crate::kms::lint(&k) {
                        Ok(report) => {
                            let total = report.total_issues();
                            if total == 0 {
                                println!(
                                    "{COLOR_DIM}KMS '{name}': clean — no issues found.{COLOR_RESET}"
                                );
                            } else {
                                println!("KMS '{name}': {total} issue(s)");
                                if !report.broken_links.is_empty() {
                                    println!("  broken links ({}):", report.broken_links.len());
                                    for (page, target) in &report.broken_links {
                                        println!("    {page} → pages/{target}.md (missing)");
                                    }
                                }
                                if !report.index_orphans.is_empty() {
                                    println!(
                                        "  index entries with no underlying file ({}):",
                                        report.index_orphans.len()
                                    );
                                    for stem in &report.index_orphans {
                                        println!("    {stem}");
                                    }
                                }
                                if !report.missing_in_index.is_empty() {
                                    println!(
                                        "  pages missing from index ({}):",
                                        report.missing_in_index.len()
                                    );
                                    for stem in &report.missing_in_index {
                                        println!("    {stem}");
                                    }
                                }
                                if !report.orphan_pages.is_empty() {
                                    println!("  orphan pages ({}):", report.orphan_pages.len());
                                    for stem in &report.orphan_pages {
                                        println!("    {stem}");
                                    }
                                }
                                if !report.missing_frontmatter.is_empty() {
                                    println!(
                                        "  pages without YAML frontmatter ({}):",
                                        report.missing_frontmatter.len()
                                    );
                                    for stem in &report.missing_frontmatter {
                                        println!("    {stem}");
                                    }
                                }
                                if !report.missing_required_fields.is_empty() {
                                    println!(
                                        "  missing required frontmatter fields ({}):",
                                        report.missing_required_fields.len()
                                    );
                                    for (page, source_key, field) in &report.missing_required_fields {
                                        println!("    {page}: '{field}' (required by {source_key})");
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}lint failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::KmsLink { name, apply, min_len, llm } => {
                    let names: Vec<String> = match name {
                        Some(n) => vec![n],
                        None => {
                            if config.kms_active.is_empty() {
                                println!(
                                    "{COLOR_YELLOW}/kms link: no KMS attached to this session. Run `/kms use <name>` first, or pass a name explicitly: `/kms link <name>`.{COLOR_RESET}"
                                );
                                continue;
                            }
                            config.kms_active.clone()
                        }
                    };
                    let model_name = config.model.clone();
                    let cancel_token = crate::cancel::CancelToken::new();
                    // Rebuild a provider lazily for the LLM path. The
                    // CLI's main `provider` was already moved into the
                    // Agent at session bootstrap, so re-derive from
                    // `config` here. Costs nothing for deterministic
                    // runs.
                    let link_provider: Option<Arc<dyn Provider>> = if llm {
                        match build_provider(&config) {
                            Ok(p) => Some(p),
                            Err(e) => {
                                println!(
                                    "{COLOR_YELLOW}/kms link --llm: provider unavailable: {e}{COLOR_RESET}"
                                );
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    for kname in &names {
                        let Some(k) = crate::kms::resolve(kname) else {
                            println!(
                                "{COLOR_YELLOW}/kms link {kname}: not found, skipping.{COLOR_RESET}"
                            );
                            continue;
                        };
                        let opts = crate::kms::AutoLinkOptions { min_len, apply };
                        let result = if let Some(ref prov) = link_provider {
                            println!(
                                "{COLOR_DIM}/kms link {kname} --llm: starting per-page LLM pass with model `{model_name}` (this may take a while)…{COLOR_RESET}"
                            );
                            crate::kms::auto_link_llm(
                                &k,
                                opts,
                                prov.as_ref(),
                                &model_name,
                                &cancel_token,
                            )
                            .await
                        } else {
                            crate::kms::auto_link(&k, opts)
                        };
                        match result {
                            Ok(report) => {
                                let mode_tag = if llm { "llm" } else { "deterministic" };
                                let mode = if apply { "applied" } else { "dry-run" };
                                println!(
                                    "{COLOR_DIM}/kms link {kname} ({mode_tag}, {mode}): scanned {} page(s), {} would gain link(s), {} link insertion(s) total.{COLOR_RESET}",
                                    report.pages_scanned,
                                    report.pages_modified,
                                    report.links_added,
                                );
                                // Cap the preview so a 200-hit report
                                // doesn't drown the terminal.
                                let preview: Vec<&crate::kms::LinkHit> =
                                    report.hits.iter().take(20).collect();
                                for hit in &preview {
                                    println!(
                                        "    {}: \"{}\" → [[{}]]",
                                        hit.page_stem, hit.matched, hit.target_slug,
                                    );
                                }
                                if report.hits.len() > preview.len() {
                                    println!(
                                        "    … and {} more.",
                                        report.hits.len() - preview.len()
                                    );
                                }
                                if !apply && report.links_added > 0 {
                                    println!(
                                        "{COLOR_DIM}  re-run with --apply to write the changes.{COLOR_RESET}"
                                    );
                                }
                            }
                            Err(e) => {
                                println!("{COLOR_YELLOW}/kms link {kname} failed: {e}{COLOR_RESET}");
                            }
                        }
                    }
                }
                SlashCommand::KmsRename { old, new } => match crate::kms::rename(&old, &new) {
                    Ok(r) => {
                        for n in config.kms_active.iter_mut() {
                            if *n == old {
                                *n = new.clone();
                            }
                        }
                        println!(
                            "{COLOR_DIM}renamed KMS '{old}' → '{new}' ({}){COLOR_RESET}",
                            r.root.display()
                        );
                    }
                    Err(e) => println!("{COLOR_YELLOW}/kms rename failed: {e}{COLOR_RESET}"),
                },
                SlashCommand::KmsDrop { name, force } => {
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    if !force {
                        let pages = std::fs::read_dir(k.pages_dir())
                            .map(|it| it.filter_map(|e| e.ok()).count())
                            .unwrap_or(0);
                        let sources = std::fs::read_dir(k.root.join("sources"))
                            .map(|it| it.filter_map(|e| e.ok()).count())
                            .unwrap_or(0);
                        println!(
                            "{COLOR_YELLOW}/kms drop {name}: dry-run (would remove {pages} page(s), {sources} source(s) from {}).\n  re-run with --force to delete.{COLOR_RESET}",
                            k.root.display()
                        );
                    } else {
                        match crate::kms::remove(&name) {
                            Ok(report) => {
                                println!(
                                    "{COLOR_DIM}dropped KMS '{name}' ({} page(s), {} source(s)). It is kept for {} days — `/kms restore {}` brings it back.{COLOR_RESET}",
                                    report.pages_removed,
                                    report.sources_removed,
                                    crate::kms_trash::KEEP_DAYS,
                                    quote_slash_arg(&name)
                                );
                                // Detach if it was attached to this session.
                                if let Some(pos) =
                                    config.kms_active.iter().position(|n| n == &name)
                                {
                                    config.kms_active.remove(pos);
                                    println!(
                                        "{COLOR_DIM}  also detached '{name}' from this session.{COLOR_RESET}"
                                    );
                                }
                            }
                            Err(e) => {
                                println!("{COLOR_YELLOW}/kms drop failed: {e}{COLOR_RESET}");
                            }
                        }
                    }
                }
                SlashCommand::KmsMerge { src, dst } => {
                    match crate::kms::merge_into(&src, &dst) {
                        Ok(report) => {
                            println!(
                                "{COLOR_DIM}merged '{src}' → '{dst}': \
                                 {} page(s) copied ({} renamed, {} combined), \
                                 {} source(s) copied ({} renamed), \
                                 {} index entr(ies) added.{COLOR_RESET}",
                                report.pages_copied,
                                report.pages_renamed,
                                report.pages_combined,
                                report.sources_copied,
                                report.sources_renamed,
                                report.index_entries_added,
                            );
                            if !report.combined.is_empty() {
                                println!(
                                    "  aggregator pages combined (src body appended under dst body):"
                                );
                                for stem in &report.combined {
                                    println!("    {stem}.md");
                                }
                            }
                            if !report.renames.is_empty() {
                                println!(
                                    "  collision renames (kept original on '{dst}', incoming was renamed):"
                                );
                                for (kind, old, new) in &report.renames {
                                    println!("    {kind}: {old}.md → {new}.md");
                                }
                            }
                            println!(
                                "{COLOR_DIM}  '{src}' is left intact; run `/kms drop {src}` once you've verified the result.{COLOR_RESET}"
                            );
                            println!("\n{}", post_merge_workflow_hint(&src, &dst));
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}/kms merge failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::KmsConsolidate { dst, scope, drop } => {
                    match crate::kms::consolidate(&dst, scope, drop) {
                        Ok(report) => {
                            for line in report.summary_lines() {
                                println!("{COLOR_DIM}{line}{COLOR_RESET}");
                            }
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}/kms consolidate failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::KmsExportOkf { name, output_dir } => {
                    let out = output_dir.unwrap_or_else(|| format!("{name}-okf"));
                    match crate::kms::export_okf(&name, std::path::Path::new(&out)) {
                        Ok(report) => {
                            println!(
                                "{COLOR_DIM}exported '{name}' as OKF bundle → {} ({} page(s), {} reference(s)).{COLOR_RESET}",
                                report.out_dir.display(),
                                report.pages,
                                report.sources,
                            );
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}/kms export-okf failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::KmsImportOkf {
                    bundle,
                    name,
                    scope,
                } => {
                    match crate::kms::import_okf(
                        std::path::Path::new(&bundle),
                        &name,
                        scope,
                    ) {
                        Ok(report) => {
                            println!(
                                "{COLOR_DIM}imported OKF bundle '{bundle}' → KMS '{name}' ({} scope): \
                                 {} page(s), {} source(s).{COLOR_RESET}",
                                scope.as_str(),
                                report.pages,
                                report.sources,
                            );
                            println!(
                                "{COLOR_DIM}  attach it with `/kms use {name}`.{COLOR_RESET}"
                            );
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}/kms import-okf failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::KmsWrapUp { name, fix } => {
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    let lint = match crate::kms::lint(&k) {
                        Ok(r) => r,
                        Err(e) => {
                            println!("{COLOR_YELLOW}wrap-up failed (lint): {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    let stale = match crate::kms::scan_stale_markers(&k) {
                        Ok(s) => s,
                        Err(e) => {
                            println!("{COLOR_YELLOW}wrap-up failed (stale scan): {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    println!(
                        "{}",
                        crate::kms::format_wrap_up_report(&name, &lint, &stale)
                    );
                    if fix {
                        println!(
                            "{COLOR_YELLOW}/kms wrap-up --fix is only available in GUI mode \
                             (thclaws or thclaws --serve). It dispatches the built-in kms-linker \
                             agent as a side channel.{COLOR_RESET}"
                        );
                    }
                }
                SlashCommand::KmsHtml { .. } => {
                    // Handled via the line-rewrite path in the input
                    // pre-processor (search this file for
                    // `build_kms_html_prompt`). This arm only fires
                    // when the KMS doesn't resolve — by then the
                    // pre-processor will already have printed the
                    // error and `continue`d, so reaching here is a
                    // no-op safety net.
                }
                SlashCommand::KmsMigrate { name, apply } => {
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    match crate::kms::migrate(&k, !apply) {
                        Ok(report) => {
                            println!(
                                "{}",
                                crate::kms::format_migration_report(&name, &report)
                            );
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}migrate failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                // M6.25 BUG #4: file-answer (CLI).
                SlashCommand::KmsFileAnswer { name, title } => {
                    let Some(k) = crate::kms::resolve(&name) else {
                        println!("{COLOR_YELLOW}no KMS named '{name}'{COLOR_RESET}");
                        continue;
                    };
                    let answer = session
                        .messages
                        .iter()
                        .rev()
                        .find(|m| matches!(m.role, crate::types::Role::Assistant))
                        .map(|m| {
                            m.content
                                .iter()
                                .filter_map(|b| match b {
                                    crate::types::ContentBlock::Text { text } => {
                                        Some(text.as_str())
                                    }
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n\n")
                        });
                    let Some(answer_text) = answer.filter(|s| !s.trim().is_empty()) else {
                        println!(
                            "{COLOR_YELLOW}no assistant message in session yet — nothing to file{COLOR_RESET}"
                        );
                        continue;
                    };
                    let stem = crate::kms::sanitize_alias(&title);
                    if stem.is_empty() {
                        println!(
                            "{COLOR_YELLOW}title sanitises to empty — pick another{COLOR_RESET}"
                        );
                        continue;
                    }
                    let mut body = format!("# {title}\n\n{answer_text}\n");
                    if crate::cloudgate::messages_marked(&session.messages) {
                        body = crate::cloudgate::fence(
                            &crate::cloudgate::collections_in_messages(&session.messages),
                            &body,
                        );
                    }
                    let mut fm = std::collections::BTreeMap::new();
                    fm.insert("category".into(), "answer".into());
                    fm.insert("filed_from".into(), "chat".into());
                    let serialized = crate::kms::write_frontmatter(&fm, &body);
                    match crate::kms::write_page(&k, &stem, &serialized) {
                        Ok(path) => println!(
                            "{COLOR_DIM}filed answer → {} ({} bytes){COLOR_RESET}",
                            path.display(),
                            serialized.len()
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}file-answer failed: {e}{COLOR_RESET}");
                        }
                    }
                }
                // M6.29: /loop + /goal CLI dispatch.
                SlashCommand::Loop { interval_secs, body } => {
                    if active_loop_handle.is_some() {
                        println!(
                            "{COLOR_YELLOW}loop already running — `/loop stop` first{COLOR_RESET}"
                        );
                        continue;
                    }
                    let interval =
                        std::time::Duration::from_secs(interval_secs.unwrap_or(300));
                    let label = interval_secs
                        .map(|s| format!("every {s}s"))
                        .unwrap_or_else(|| "self-paced (5min default)".to_string());
                    let body_for_task = body.clone();
                    let cli_input_tx_for_task = cli_input_tx.clone();
                    let handle = tokio::spawn(async move {
                        loop {
                            tokio::time::sleep(interval).await;
                            if cli_input_tx_for_task
                                .send(body_for_task.clone())
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                    active_loop_handle = Some(handle.abort_handle());
                    active_loop_body = Some(body.clone());
                    println!(
                        "{COLOR_DIM}loop started ({label}): {body}{COLOR_RESET}"
                    );
                }
                SlashCommand::LoopStop => match active_loop_handle.take() {
                    Some(h) => {
                        h.abort();
                        let body = active_loop_body.take().unwrap_or_default();
                        println!(
                            "{COLOR_DIM}loop stopped (was firing `{body}`){COLOR_RESET}"
                        );
                    }
                    None => println!("{COLOR_YELLOW}no active loop{COLOR_RESET}"),
                },
                SlashCommand::LoopStatus => match &active_loop_body {
                    Some(b) => println!(
                        "{COLOR_DIM}loop active: body=`{b}`{COLOR_RESET}"
                    ),
                    None => println!("{COLOR_DIM}no active loop{COLOR_RESET}"),
                },
                SlashCommand::GoalStart {
                    objective,
                    budget_tokens,
                    budget_time_secs,
                    auto_continue,
                    require_paths,
                } => {
                    let new_goal = crate::goal_state::GoalState::new(
                        objective.clone(),
                        budget_tokens,
                        budget_time_secs,
                        auto_continue,
                    )
                    .with_require_paths(require_paths);
                    crate::goal_state::set(Some(new_goal));
                    // Phase C1: register the three split goal-lifecycle
                    // tools (RecordGoalProgress / MarkGoalComplete /
                    // MarkGoalBlocked) — authority separation prevents
                    // the model from slipping into "mark complete to
                    // escape the loop".
                    tool_registry.register(Arc::new(crate::tools::RecordGoalProgressTool));
                    tool_registry.register(Arc::new(crate::tools::MarkGoalCompleteTool));
                    tool_registry.register(Arc::new(crate::tools::MarkGoalBlockedTool));
                    // System prompt + agent rebuild aren't strictly
                    // required (the goal tools are callable either
                    // way) but rebuilding ensures the model sees the
                    // new tools in its catalog this turn.
                    println!(
                        "{COLOR_DIM}goal started: \"{}\" (budget_tokens={}, budget_time={}){COLOR_RESET}",
                        objective,
                        budget_tokens
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "unlimited".into()),
                        budget_time_secs
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "unlimited".into()),
                    );
                }
                SlashCommand::GoalStatus => match crate::goal_state::current() {
                    Some(g) => {
                        println!(
                            "{COLOR_DIM}goal status: {} ({}s elapsed, {} iterations, {} tokens){COLOR_RESET}",
                            g.status.as_str(),
                            g.time_used_secs(),
                            g.iterations_done,
                            g.tokens_used,
                        );
                        println!("  objective: {}", g.objective);
                        if let Some(m) = &g.last_message {
                            println!("  last: {m}");
                        }
                    }
                    None => println!(
                        "{COLOR_YELLOW}no active goal — try /goal start \"<objective>\"{COLOR_RESET}"
                    ),
                },
                SlashCommand::GoalShow => match crate::goal_state::current() {
                    Some(g) => println!("{:#?}", g),
                    None => println!("{COLOR_YELLOW}no active goal{COLOR_RESET}"),
                },
                SlashCommand::ResearchStart {
                    query,
                    kms_target,
                    min_iter,
                    max_iter,
                    score_threshold_pct,
                    max_pages,
                    budget_time_secs,
                    max_notes,
                    novelty_pct,
                    append,
                    dry_run,
                    legacy,
                    digest_model,
                    language,
                } => {
                    let cfg = crate::research::JobConfig::from_flags(crate::research::StartFlags {
                        kms_target,
                        min_iter,
                        max_iter,
                        score_threshold_pct,
                        max_pages,
                        budget_time_secs,
                        max_notes,
                        novelty_pct,
                        append,
                        dry_run,
                        legacy,
                        digest_model,
                        // Disk is what the sidebar checkbox writes; memory is what `/kms use`
                        // updates. Prefer disk so a checkbox tick counts, fall back to memory.
                        language,
                        attached_kms: crate::config::ProjectConfig::load()
                            .and_then(|c| c.kms.map(|k| k.active))
                            .unwrap_or_else(|| config.kms_active.clone()),
                    });
                    let target_desc = match &cfg.kms_target {
                        Some(k) => format!("into KMS '{k}'"),
                        None => "into a new KMS named from the query (attach one or pass --kms to build on an existing graph)".to_string(),
                    };
                    let target_desc = format!(
                        "{target_desc} · worker model: {}",
                        cfg.digest_model.as_deref().unwrap_or("(your current model)")
                    );
                    let digest_provider = cfg.digest_model.as_ref().and_then(|dm| {
                        let mut c2 = config.clone();
                        c2.model = dm.clone();
                        build_provider(&c2).ok()
                    });
                    let provider = match build_provider(&config) {
                        Ok(p) => p,
                        Err(e) => {
                            println!("{COLOR_YELLOW}/research: provider unavailable: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    let model = config.model.clone();
                    match crate::research::start(query.clone(), cfg, provider, model, digest_provider).await {
                        Ok(id) => {
                            println!(
                                "{COLOR_DIM}[research started: id={id}] {COLOR_RESET}query: {query}\n  {target_desc}\n  \
                                 check progress: /research status {id}\n  \
                                 stream result:  /research show {id}\n  \
                                 block till done: /research wait {id}\n  \
                                 cancel:         /research cancel {id}"
                            );
                        }
                        Err(e) => println!("{COLOR_YELLOW}/research start failed: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::ResearchRefresh {
                    kms,
                    slugs,
                    all,
                    older_than_days,
                    digest_model,
                    language,
                } => {
                    let attached: Vec<String> = crate::config::ProjectConfig::load()
                        .and_then(|c| c.kms.map(|k| k.active))
                        .unwrap_or_else(|| config.kms_active.clone());
                    let Some(kms) = kms.or_else(|| attached.last().cloned()) else {
                        println!("{COLOR_YELLOW}/research refresh: no KMS given and none attached — /research refresh <kms> <slug>{COLOR_RESET}");
                        continue;
                    };
                    let cfg = crate::research::JobConfig::from_flags(crate::research::StartFlags {
                        kms_target: Some(kms.clone()),
                        digest_model,
                        language,
                        ..Default::default()
                    });
                    let digest_provider = cfg.digest_model.as_ref().and_then(|dm| {
                        let mut c2 = config.clone();
                        c2.model = dm.clone();
                        build_provider(&c2).ok()
                    });
                    let provider = match build_provider(&config) {
                        Ok(p) => p,
                        Err(e) => {
                            println!("{COLOR_YELLOW}/research refresh: provider unavailable: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    let _ = all;
                    match crate::research::start_refresh(
                        kms.clone(),
                        slugs,
                        older_than_days.unwrap_or(30),
                        cfg,
                        provider,
                        config.model.clone(),
                        digest_provider,
                        None,
                    )
                    .await
                    {
                        Ok(ids) => {
                            println!(
                                "{COLOR_DIM}[research refresh queued: {} note(s) in KMS '{kms}']{COLOR_RESET}",
                                ids.len()
                            );
                            for (id, slug) in ids {
                                println!("  {id}  → {slug}");
                            }
                            println!("{COLOR_DIM}  runs one after another; /research list to follow{COLOR_RESET}");
                        }
                        Err(e) => println!("{COLOR_YELLOW}/research refresh failed: {e}{COLOR_RESET}"),
                    }
                }
                SlashCommand::ResearchList => {
                    let jobs = crate::research::manager().list();
                    if jobs.is_empty() {
                        println!("{COLOR_DIM}no research jobs (try /research <query>){COLOR_RESET}");
                    } else {
                        for j in jobs {
                            println!(
                                "{}  {} {}  ⏱{}  iter={}/{}  src={}  score={}  query={}",
                                j.id,
                                j.status.as_str(),
                                j.phase,
                                j.elapsed_str(),
                                j.iterations_done,
                                j.kms_target.as_deref().unwrap_or("(auto)"),
                                j.source_count,
                                j.last_score.map(|s| format!("{s:.2}")).unwrap_or_else(|| "—".into()),
                                truncate_for_repl(&j.query, 60),
                            );
                        }
                    }
                }
                SlashCommand::ResearchStatus { id } => {
                    match crate::research::manager().get(&id) {
                        Some(j) => println!("{:#?}", j),
                        None => println!("{COLOR_YELLOW}no research job '{id}'{COLOR_RESET}"),
                    }
                }
                SlashCommand::ResearchShow { id } => {
                    match crate::research::manager().get(&id) {
                        Some(j) => match (j.status, &j.result_page) {
                            (crate::research::JobStatus::Done, Some(path)) => {
                                println!("{COLOR_DIM}[result at {path}]{COLOR_RESET}");
                                // Resolve `<kms-name>/<filename>.md` to the actual page.
                                let parts: Vec<&str> = path.splitn(2, '/').collect();
                                if parts.len() == 2 {
                                    if let Some(kref) = crate::kms::resolve(parts[0]) {
                                        // v2 `--dry-run` reports `runs/<file>` (KMS root).
                                        let page_path = if parts[1].starts_with("runs/") {
                                            kref.root.join(parts[1])
                                        } else {
                                            kref.pages_dir().join(parts[1])
                                        };
                                        match std::fs::read_to_string(&page_path) {
                                            Ok(body) => println!("{body}"),
                                            Err(e) => println!(
                                                "{COLOR_YELLOW}cannot read {}: {e}{COLOR_RESET}",
                                                page_path.display()
                                            ),
                                        }
                                    }
                                }
                            }
                            (status, _) => println!(
                                "{COLOR_DIM}status: {} — phase: {}  (iter {}, src {}, score {}){COLOR_RESET}",
                                status.as_str(),
                                j.phase,
                                j.iterations_done,
                                j.source_count,
                                j.last_score.map(|s| format!("{s:.2}")).unwrap_or_else(|| "—".into()),
                            ),
                        },
                        None => println!("{COLOR_YELLOW}no research job '{id}'{COLOR_RESET}"),
                    }
                }
                SlashCommand::ResearchCancel { id } => {
                    if crate::research::manager().cancel(&id) {
                        println!("{COLOR_DIM}[research cancel signaled: {id}]{COLOR_RESET}");
                    } else {
                        println!("{COLOR_YELLOW}cannot cancel '{id}' (unknown id or already terminal){COLOR_RESET}");
                    }
                }
                SlashCommand::ResearchWait { id } => {
                    let mgr = crate::research::manager();
                    if mgr.get(&id).is_none() {
                        println!("{COLOR_YELLOW}no research job '{id}'{COLOR_RESET}");
                        continue;
                    }
                    println!("{COLOR_DIM}[waiting for {id} ...]{COLOR_RESET}");
                    loop {
                        match mgr.get(&id) {
                            Some(j) if j.status.is_terminal() => {
                                println!(
                                    "{COLOR_DIM}[{id} → {}]{COLOR_RESET}",
                                    j.status.as_str()
                                );
                                if let Some(p) = j.result_page {
                                    println!("  → {p}");
                                }
                                if let Some(e) = j.error {
                                    println!("  error: {e}");
                                }
                                break;
                            }
                            Some(_) => {
                                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            }
                            None => {
                                println!("{COLOR_YELLOW}job vanished from registry{COLOR_RESET}");
                                break;
                            }
                        }
                    }
                }
                SlashCommand::GoalContinue => {
                    // Handled as a rewrite-before-match below — see
                    // the rewrite block earlier in the loop.
                    println!(
                        "{COLOR_YELLOW}/goal continue — internal: rewrite block missed; check goal state{COLOR_RESET}"
                    );
                }
                SlashCommand::GoalComplete { reason } => {
                    if crate::goal_state::current().is_none() {
                        println!("{COLOR_YELLOW}no active goal{COLOR_RESET}");
                        continue;
                    }
                    let r = reason.clone();
                    crate::goal_state::apply(|g| {
                        g.status = crate::goal_state::GoalStatus::Complete;
                        if let Some(r) = &r {
                            g.last_message = Some(r.clone());
                        }
                        g.completed_at = Some(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                        );
                        true
                    });
                    println!("{COLOR_DIM}goal marked complete{COLOR_RESET}");
                    if let Some(h) = active_loop_handle.take() {
                        h.abort();
                        active_loop_body = None;
                        println!("{COLOR_DIM}loop auto-stopped{COLOR_RESET}");
                    }
                }
                SlashCommand::GoalAbandon { reason } => {
                    if crate::goal_state::current().is_none() {
                        println!("{COLOR_YELLOW}no active goal{COLOR_RESET}");
                        continue;
                    }
                    let r = reason.clone();
                    crate::goal_state::apply(|g| {
                        g.status = crate::goal_state::GoalStatus::Abandoned;
                        if let Some(r) = &r {
                            g.last_message = Some(r.clone());
                        }
                        g.completed_at = Some(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                        );
                        true
                    });
                    println!("{COLOR_DIM}goal abandoned{COLOR_RESET}");
                    if let Some(h) = active_loop_handle.take() {
                        h.abort();
                        active_loop_body = None;
                        println!("{COLOR_DIM}loop auto-stopped{COLOR_RESET}");
                    }
                }
                SlashCommand::Schedule => match crate::schedule::ScheduleStore::load() {
                    Ok(store) if store.schedules.is_empty() => {
                        println!(
                            "{COLOR_DIM}no schedules — add one with: \
                             thclaws schedule add <id> --cron \"...\" --prompt \"...\"{COLOR_RESET}"
                        );
                    }
                    Ok(store) => {
                        for s in &store.schedules {
                            let status = if s.enabled { "on " } else { "off" };
                            let watch = if s.watch_workspace { "+watch" } else { "      " };
                            let last = crate::schedule::display_last_run(s.last_run.as_deref());
                            let exit = match s.last_exit {
                                Some(0) => "ok ",
                                Some(_) => "err",
                                None => "—  ",
                            };
                            println!(
                                "{COLOR_DIM}{status} {exit} {watch}  {:24}  {:20}  {}{COLOR_RESET}",
                                s.id, s.cron, last,
                            );
                        }
                    }
                    Err(e) => {
                        println!("{COLOR_YELLOW}/schedule: {e}{COLOR_RESET}");
                    }
                },
                SlashCommand::ScheduleShow(id) => match crate::schedule::ScheduleStore::load() {
                    Ok(store) => match store.get(&id) {
                        Some(s) => match serde_json::to_string_pretty(s) {
                            Ok(json) => println!("{json}"),
                            Err(e) => {
                                println!("{COLOR_YELLOW}/schedule show: serialize: {e}{COLOR_RESET}")
                            }
                        },
                        None => {
                            println!(
                                "{COLOR_YELLOW}/schedule show: no schedule with id '{id}'{COLOR_RESET}"
                            )
                        }
                    },
                    Err(e) => {
                        println!("{COLOR_YELLOW}/schedule show: {e}{COLOR_RESET}");
                    }
                },
                SlashCommand::ScheduleRun(id) => {
                    // Fire on the blocking pool so the REPL stays
                    // responsive to Ctrl-C while the child runs. The
                    // run can be long (multi-minute), and blocking
                    // the readline thread would freeze input.
                    let binary = match std::env::current_exe() {
                        Ok(p) => p,
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/schedule run: cannot resolve current_exe: {e}{COLOR_RESET}"
                            );
                            continue;
                        }
                    };
                    let id_for_print = id.clone();
                    println!("{COLOR_DIM}/schedule run '{id_for_print}': firing…{COLOR_RESET}");
                    let result = tokio::task::spawn_blocking(move || {
                        crate::schedule::run_once(&id, &binary)
                    })
                    .await;
                    match result {
                        Ok(Ok(outcome)) => {
                            let exit = outcome
                                .exit_code
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| "(timeout)".into());
                            println!(
                                "{COLOR_DIM}/schedule run '{id_for_print}': exit={exit} \
                                 duration={}.{:03}s → result={} (log={}){COLOR_RESET}",
                                outcome.duration.as_secs(),
                                outcome.duration.subsec_millis(),
                                outcome.result_path.display(),
                                outcome.log_path.display(),
                            );
                        }
                        Ok(Err(e)) => {
                            println!(
                                "{COLOR_YELLOW}/schedule run '{id_for_print}': {e}{COLOR_RESET}"
                            );
                        }
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/schedule run '{id_for_print}': join error: {e}{COLOR_RESET}"
                            );
                        }
                    }
                }
                SlashCommand::ScheduleStatus => {
                    let status = crate::schedule::daemon_status();
                    match status {
                        crate::schedule::DaemonStatus::Running(pid) => {
                            println!("{COLOR_DIM}daemon: running (pid {pid}){COLOR_RESET}");
                        }
                        crate::schedule::DaemonStatus::Stale(pid) => {
                            println!(
                                "{COLOR_YELLOW}daemon: stale PID file (last pid {pid} not alive){COLOR_RESET}"
                            );
                        }
                        crate::schedule::DaemonStatus::NotRunning => {
                            println!(
                                "{COLOR_DIM}daemon: not running (`thclaws schedule install` to enable){COLOR_RESET}"
                            );
                        }
                    }
                    if let Ok(store) = crate::schedule::ScheduleStore::load() {
                        if !store.schedules.is_empty() {
                            println!("{COLOR_DIM}recent fires:{COLOR_RESET}");
                            for s in &store.schedules {
                                let last = s.last_run.as_deref().unwrap_or("never");
                                let exit = match s.last_exit {
                                    Some(0) => "ok ",
                                    Some(_) => "err",
                                    None => "—  ",
                                };
                                println!(
                                    "{COLOR_DIM}  {exit}  {:24}  {}{COLOR_RESET}",
                                    s.id, last
                                );
                                if !matches!(s.last_exit, Some(0)) {
                                    if let Some(log) = crate::schedule::latest_log(&s.id) {
                                        println!(
                                            "{COLOR_DIM}       \u{21b3} log: {}{COLOR_RESET}",
                                            log.display()
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                SlashCommand::SchedulePause(id) => {
                    if let Err(e) = toggle_schedule_enabled(&id, false) {
                        println!("{COLOR_YELLOW}/schedule pause '{id}': {e}{COLOR_RESET}");
                    } else {
                        println!("{COLOR_DIM}/schedule pause '{id}': paused{COLOR_RESET}");
                    }
                }
                SlashCommand::ScheduleResume(id) => {
                    if let Err(e) = toggle_schedule_enabled(&id, true) {
                        println!("{COLOR_YELLOW}/schedule resume '{id}': {e}{COLOR_RESET}");
                    } else {
                        println!("{COLOR_DIM}/schedule resume '{id}': resumed{COLOR_RESET}");
                    }
                }
                SlashCommand::ScheduleAdd => {
                    // CLI: print a help blurb. The GUI Chat tab opens
                    // a real modal via shell_dispatch.rs's handler;
                    // this REPL path is for terminal users who'd be
                    // typing the shell subcommand anyway.
                    println!(
                        "{COLOR_DIM}/schedule add isn't editable in the terminal — \
                         use the shell subcommand:{COLOR_RESET}"
                    );
                    println!(
                        "{COLOR_DIM}  $ thclaws schedule add <id> --cron \"30 8 * * MON-FRI\" \\\
                         {COLOR_RESET}"
                    );
                    println!(
                        "{COLOR_DIM}      --cwd ~/projects/foo \\\
                         {COLOR_RESET}"
                    );
                    println!(
                        "{COLOR_DIM}      --prompt \"summarize commits to /tmp/brief.md\" \\\
                         {COLOR_RESET}"
                    );
                    println!(
                        "{COLOR_DIM}      [--model gpt-4o] [--max-iterations 30] \
                         [--timeout 600] [--disabled]{COLOR_RESET}"
                    );
                    println!(
                        "{COLOR_DIM}cron is standard 5-field POSIX (`* * * * *`); \
                         see Chapter 19 of the user manual for examples.{COLOR_RESET}"
                    );
                }
                SlashCommand::ScheduleRm(id) => match crate::schedule::ScheduleStore::load() {
                    Ok(mut store) => {
                        if !store.remove(&id) {
                            println!(
                                "{COLOR_YELLOW}/schedule rm '{id}': no such schedule{COLOR_RESET}"
                            );
                        } else if let Err(e) = store.save() {
                            println!("{COLOR_YELLOW}/schedule rm '{id}': save: {e}{COLOR_RESET}");
                        } else {
                            println!("{COLOR_DIM}/schedule rm '{id}': removed{COLOR_RESET}");
                        }
                    }
                    Err(e) => {
                        println!("{COLOR_YELLOW}/schedule rm '{id}': {e}{COLOR_RESET}");
                    }
                },
                SlashCommand::ScheduleInstall => {
                    // Spawn on the blocking pool: install_daemon shells
                    // out to `launchctl bootstrap` (macOS) which can
                    // take a beat. Keeps the REPL responsive.
                    let result =
                        tokio::task::spawn_blocking(crate::schedule::install_daemon).await;
                    match result {
                        Ok(Ok(report)) => {
                            println!(
                                "{COLOR_DIM}/schedule install: wrote {}{COLOR_RESET}",
                                report.supervisor_path.display()
                            );
                            if report.next_steps.is_empty() {
                                println!(
                                    "{COLOR_DIM}/schedule install: daemon bootstrapped — try /schedule status{COLOR_RESET}"
                                );
                            } else {
                                println!("{COLOR_DIM}/schedule install: next steps:{COLOR_RESET}");
                                for step in &report.next_steps {
                                    println!("{COLOR_DIM}  $ {step}{COLOR_RESET}");
                                }
                            }
                        }
                        Ok(Err(e)) => {
                            println!("{COLOR_YELLOW}/schedule install: {e}{COLOR_RESET}");
                        }
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/schedule install: join error: {e}{COLOR_RESET}"
                            );
                        }
                    }
                }
                SlashCommand::ScheduleUninstall => {
                    let result =
                        tokio::task::spawn_blocking(crate::schedule::uninstall_daemon).await;
                    match result {
                        Ok(Ok(path)) => {
                            if path.exists() {
                                println!(
                                    "{COLOR_YELLOW}/schedule uninstall: warning — supervisor file {} still exists{COLOR_RESET}",
                                    path.display()
                                );
                            } else {
                                println!(
                                    "{COLOR_DIM}/schedule uninstall: daemon uninstalled{COLOR_RESET}"
                                );
                            }
                        }
                        Ok(Err(e)) => {
                            println!("{COLOR_YELLOW}/schedule uninstall: {e}{COLOR_RESET}");
                        }
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/schedule uninstall: join error: {e}{COLOR_RESET}"
                            );
                        }
                    }
                }
                SlashCommand::SchedulePresetList => {
                    println!(
                        "{}",
                        crate::schedule_presets::format_preset_list()
                    );
                }
                SlashCommand::SchedulePresetAdd { preset_id, kms, cwd } => {
                    let resolved_cwd = cwd.unwrap_or_else(|| {
                        std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."))
                    });
                    match crate::schedule_presets::add_from_preset(
                        &preset_id,
                        &kms,
                        resolved_cwd,
                    ) {
                        Ok(schedule) => {
                            let preset = crate::schedule_presets::find(&preset_id);
                            let desc = preset
                                .map(|p| crate::schedule_presets::render_description(p, &kms))
                                .unwrap_or_default();
                            println!(
                                "{COLOR_DIM}✓ schedule '{id}' created from preset '{preset_id}' (cron: {cron}){COLOR_RESET}\n  {desc}",
                                id = schedule.id,
                                cron = schedule.cron,
                            );
                        }
                        Err(e) => {
                            println!("{COLOR_YELLOW}/schedule preset add: {e}{COLOR_RESET}");
                        }
                    }
                }
                SlashCommand::Agent { name, prompt } => {
                    #[cfg(feature = "gui")]
                    {
                        // Side-channel spawn requires the worker's
                        // events_tx, which exists in `--gui` and
                        // `--serve` modes. CLI REPL has no broadcast
                        // surface — fall through to the not-available
                        // message even when gui feature compiles in.
                        // For now: tell user this is GUI-only.
                        let _ = (&name, &prompt);
                        println!(
                            "{COLOR_YELLOW}/agent is only available in GUI mode \
                             (thclaws or thclaws --serve). For terminal use, \
                             call the Task tool from the model directly.{COLOR_RESET}"
                        );
                    }
                    #[cfg(not(feature = "gui"))]
                    {
                        let _ = (&name, &prompt);
                        println!(
                            "{COLOR_YELLOW}/agent is not available in thclaws-cli \
                             (rebuild with --features gui or use thclaws --gui).{COLOR_RESET}"
                        );
                    }
                }
                SlashCommand::AgentsList => {
                    #[cfg(feature = "gui")]
                    {
                        let active = crate::side_channel::list_side_channels();
                        if active.is_empty() {
                            println!(
                                "{COLOR_DIM}no active background agents{COLOR_RESET}"
                            );
                        } else {
                            for (id, name, elapsed) in active {
                                println!(
                                    "{COLOR_DIM}  {id}  {name:24}  {elapsed:.1}s elapsed{COLOR_RESET}"
                                );
                            }
                        }
                    }
                    #[cfg(not(feature = "gui"))]
                    {
                        println!(
                            "{COLOR_YELLOW}/agents not available in thclaws-cli.{COLOR_RESET}"
                        );
                    }
                }
                SlashCommand::AgentCancel(id) => {
                    #[cfg(feature = "gui")]
                    {
                        if crate::side_channel::cancel_side_channel(&id) {
                            println!("{COLOR_DIM}/agent cancel '{id}': signal sent{COLOR_RESET}");
                        } else {
                            println!(
                                "{COLOR_YELLOW}/agent cancel '{id}': no such active agent (try /agents){COLOR_RESET}"
                            );
                        }
                    }
                    #[cfg(not(feature = "gui"))]
                    {
                        let _ = id;
                        println!(
                            "{COLOR_YELLOW}/agent cancel not available in thclaws-cli.{COLOR_RESET}"
                        );
                    }
                }
                SlashCommand::AgentNew(name) | SlashCommand::AgentEdit(name) => {
                    // GUI-only: the editor is a modal with no terminal
                    // surface. Point CLI users at the file they can edit
                    // by hand instead.
                    let _ = name;
                    println!(
                        "{COLOR_YELLOW}/agent new and /agent edit are only available in GUI mode \
                         (thclaws or thclaws --serve). In the terminal, edit \
                         .thclaws/agents/<name>.md directly.{COLOR_RESET}"
                    );
                }
                SlashCommand::Dream { focus, all_sessions } => {
                    let _ = (focus, all_sessions);
                    #[cfg(feature = "gui")]
                    {
                        println!(
                            "{COLOR_YELLOW}/dream is only available in GUI mode \
                             (thclaws or thclaws --serve). It dispatches the \
                             built-in dream agent as a side channel.{COLOR_RESET}"
                        );
                    }
                    #[cfg(not(feature = "gui"))]
                    {
                        println!(
                            "{COLOR_YELLOW}/dream is not available in thclaws-cli \
                             (rebuild with --features gui or use thclaws --gui).{COLOR_RESET}"
                        );
                    }
                }
                SlashCommand::Deploy {
                    pod,
                    token,
                    dry_run,
                    full,
                    include_memory,
                    allow_stdio_mcp,
                    restart,
                } => {
                    let resolved_pod = pod.or_else(crate::remote_agent::url);
                    let resolved_token = token.or_else(crate::remote_agent::token);
                    let Some(pod_url) = resolved_pod else {
                        println!(
                            "{COLOR_YELLOW}[deploy] REMOTE_AGENT_URL not set — \
                             open Settings → Provider API keys → Deploy target, \
                             or pass --pod <URL>{COLOR_RESET}"
                        );
                        continue;
                    };
                    let Some(token_val) = resolved_token else {
                        println!(
                            "{COLOR_YELLOW}[deploy] REMOTE_AGENT_TOKEN not set — \
                             open Settings → Provider API keys → Deploy target, \
                             or pass --token <T>{COLOR_RESET}"
                        );
                        continue;
                    };
                    let args = crate::deploy_client::DeployArgs {
                        pod: pod_url,
                        token: Some(token_val),
                        include_memory,
                        allow_stdio_mcp,
                        dry_run,
                        full,
                        restart,
                    };
                    let _ = crate::deploy_client::run(args).await;
                }
                SlashCommand::PublishApp { path } => {
                    let cloud_cfg = crate::config::ProjectConfig::load()
                        .and_then(|c| c.cloud.clone());
                    for line in crate::cloud::cmd::publish_app_lines(
                        &path,
                        None,
                        cloud_cfg.as_ref(),
                    )
                    .await
                    {
                        println!("{COLOR_DIM}{line}{COLOR_RESET}");
                    }
                }
                SlashCommand::Cloud(sub) => {
                    let cloud_cfg = crate::config::ProjectConfig::load()
                        .and_then(|c| c.cloud.clone());
                    match sub {
                        CloudSlash::Status => {
                            for line in crate::cloud::cmd::status_lines(None, cloud_cfg.as_ref()) {
                                println!("{line}");
                            }
                        }
                        CloudSlash::List { mine } => {
                            for line in
                                crate::cloud::cmd::list_lines(mine, None, cloud_cfg.as_ref()).await
                            {
                                println!("{line}");
                            }
                        }
                        CloudSlash::Get { slug } => {
                            let cwd = std::env::current_dir()
                                .unwrap_or_else(|_| std::path::PathBuf::from("."));
                            let lines = crate::cloud::cmd::get_into_cwd_lines(
                                slug.clone(),
                                &cwd,
                                None,
                                cloud_cfg.as_ref(),
                            )
                            .await;
                            let installed =
                                lines.iter().any(|l| l.starts_with("✓ Extracted"));
                            for line in &lines {
                                println!("{line}");
                            }
                            // Re-exec so the just-installed agent is live (its
                            // AGENTS.md, defs, skills, and seeded workflows were
                            // built at startup from the old/absent agent).
                            // Sessions survive on disk. Gated on the success
                            // marker so a failed get never restarts the process.
                            if installed {
                                println!(
                                    "{COLOR_DIM}↻ activating '{slug}' — reloading thclaws to make it live (sessions survive)…{COLOR_RESET}"
                                );
                                use std::io::Write;
                                let _ = std::io::stdout().flush();
                                let err = crate::util::reexec_self();
                                println!(
                                    "{COLOR_YELLOW}[reload] re-exec failed: {err} — run /reload to activate the agent{COLOR_RESET}"
                                );
                            }
                        }
                        CloudSlash::Publish => {
                            let cwd = std::env::current_dir()
                                .unwrap_or_else(|_| std::path::PathBuf::from("."));
                            for line in crate::cloud::cmd::publish_cwd_lines(
                                &cwd,
                                None,
                                cloud_cfg.as_ref(),
                            )
                            .await
                            {
                                println!("{line}");
                            }
                        }
                        CloudSlash::Doctor => {
                            let url = crate::cloud::resolve_cloud_url(None, cloud_cfg.as_ref());
                            for line in crate::cloud::browser_login::doctor_lines(&url).await {
                                println!("{line}");
                            }
                        }
                        CloudSlash::Unbind => {
                            for line in crate::cloud::cmd::unbind_lines() {
                                println!("{line}");
                            }
                        }
                        CloudSlash::Revision { workspace } => {
                            match std::env::current_dir() {
                                Ok(cwd) => {
                                    for line in crate::cloud::cmd::revision_lines(&cwd, None, cloud_cfg.as_ref(), workspace.as_deref()).await {
                                        println!("{line}");
                                    }
                                }
                                Err(e) => println!("/cloud revision: can't read cwd: {e}"),
                            }
                        }
                        CloudSlash::Push { delete, dry_run, workspace, force_rebind, force } => {
                            match std::env::current_dir() {
                                Ok(cwd) => {
                                    let opts = crate::cloud::cmd::SyncOpts { delete, dry_run, workspace, force_rebind, force };
                                    crate::cloud::cmd::push_streaming(&cwd, None, cloud_cfg.as_ref(), opts, &mut |line| println!("{line}")).await;
                                }
                                Err(e) => println!("push failed: can't read cwd: {e}"),
                            }
                        }
                        CloudSlash::Pull { delete, dry_run, workspace, force_rebind, force } => {
                            match std::env::current_dir() {
                                Ok(cwd) => {
                                    let opts = crate::cloud::cmd::SyncOpts { delete, dry_run, workspace, force_rebind, force };
                                    crate::cloud::cmd::pull_streaming(&cwd, None, cloud_cfg.as_ref(), opts, &mut |line| println!("{line}")).await;
                                }
                                Err(e) => println!("pull failed: can't read cwd: {e}"),
                            }
                        }
                    }
                }
                SlashCommand::WorkflowRun(prompt) => {
                    let prompt = prompt.trim();
                    if prompt.is_empty() {
                        println!("{COLOR_YELLOW}/workflow run: missing goal{COLOR_RESET}");
                        continue;
                    }
                    let provider = match crate::repl::build_provider(&config) {
                        Ok(p) => p,
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/workflow run: can't build provider: {e}{COLOR_RESET}"
                            );
                            continue;
                        }
                    };
                    let mut revision_note: Option<String> = None;
                    let approved_script: Option<String> = loop {
                        println!(
                            "{COLOR_DIM}/workflow run: authoring script (model={})…{COLOR_RESET}",
                            config.model
                        );
                        let script = match crate::workflow::author(
                            provider.as_ref(),
                            &config.model,
                            prompt,
                            revision_note.as_deref(),
                        )
                        .await
                        {
                            Ok(s) => s,
                            Err(e) => {
                                println!(
                                    "{COLOR_YELLOW}/workflow run: author failed: {e}{COLOR_RESET}"
                                );
                                break None;
                            }
                        };
                        println!("{COLOR_DIM}────────── script ──────────{COLOR_RESET}");
                        for (i, src_line) in script.lines().enumerate() {
                            println!(
                                "{COLOR_DIM}{:>3}{COLOR_RESET}  {src_line}",
                                i + 1
                            );
                        }
                        println!("{COLOR_DIM}────────────────────────────{COLOR_RESET}");
                        print!(
                            "{COLOR_DIM}[a]pprove · [c]ancel · [r]e-author: {COLOR_RESET}"
                        );
                        use std::io::{BufRead as _, Write as _};
                        let _ = std::io::stdout().flush();
                        let mut input = String::new();
                        if std::io::stdin().lock().read_line(&mut input).is_err() {
                            break None;
                        }
                        match input.trim().chars().next() {
                            Some('c') | Some('C') => {
                                println!("{COLOR_DIM}/workflow run: cancelled{COLOR_RESET}");
                                break None;
                            }
                            Some('r') | Some('R') => {
                                print!(
                                    "{COLOR_DIM}revision note (one line): {COLOR_RESET}"
                                );
                                let _ = std::io::stdout().flush();
                                let mut note = String::new();
                                if std::io::stdin().lock().read_line(&mut note).is_err() {
                                    break None;
                                }
                                revision_note = Some(note.trim().to_string());
                                continue;
                            }
                            _ => break Some(script),
                        }
                    };

                    if let Some(script) = approved_script {
                        // Stage D: open a state.jsonl logger for this
                        // run. Failure to create one is non-fatal — we
                        // print a warning and proceed without
                        // checkpointing, so a read-only / undeployable
                        // .thclaws/ dir doesn't block /workflow run.
                        let workflow_id = crate::workflow::generate_workflow_id();
                        let cwd_for_persist = std::env::current_dir().ok();
                        let logger_handle: Option<crate::workflow::LoggerHandle> = match cwd_for_persist
                            .as_ref()
                            .and_then(|cwd| {
                                crate::workflow::WorkflowLogger::new(workflow_id.clone(), cwd).ok()
                            }) {
                            Some(mut l) => {
                                let _ = l.start(prompt, &script);
                                // Stage K: persist the approved script
                                // next to state.jsonl so /workflow
                                // resume can replay against the same
                                // source on restart.
                                if let Some(cwd) = cwd_for_persist.as_ref() {
                                    let _ = crate::workflow::write_workflow_script(
                                        cwd,
                                        &workflow_id,
                                        &script,
                                    );
                                }
                                Some(std::sync::Arc::new(std::sync::Mutex::new(l)))
                            }
                            None => {
                                println!(
                                    "{COLOR_DIM}/workflow run: state.jsonl unavailable — proceeding without checkpoint{COLOR_RESET}"
                                );
                                None
                            }
                        };
                        println!("{COLOR_DIM}/workflow run: id={workflow_id}{COLOR_RESET}");

                        let wf_started = std::time::Instant::now();
                        // Route thclaws.subagent through the parent's
                        // Task tool. `None` is acceptable — the sandbox
                        // falls back to a stub that echoes prompts,
                        // useful if the registry doesn't have the tool
                        // (e.g. a minimal config). spawn_blocking lets
                        // the JS host functions use
                        // `Handle::block_on` without nesting runtimes.
                        let task_tool = tool_registry.get(crate::subagent::TOOL_NAME);
                        let logger_for_thread = logger_handle.clone();
                        let include_base_for_thread = cwd_for_persist.clone();
                        // Boa's JsError contains Rc<> types and isn't
                        // Send — stringify before crossing the
                        // spawn_blocking boundary. Stage I: also drain
                        // the usage sink so the closing summary can
                        // roll up tokens + cost from the same thread.
                        type WfBlockingOut = (
                            std::result::Result<String, String>,
                            Vec<crate::providers::Usage>,
                        );
                        let outcome: std::result::Result<
                            WfBlockingOut,
                            tokio::task::JoinError,
                        > = tokio::task::spawn_blocking(move || {
                            crate::workflow::set_task_tool(task_tool);
                            crate::workflow::set_logger(logger_for_thread);
                            crate::workflow::set_usage_sink(true);
                            crate::workflow::set_include_base(include_base_for_thread);
                            let res = (|| -> std::result::Result<String, String> {
                                let mut sandbox = crate::workflow::WorkflowSandbox::new()
                                    .map_err(|e| e.to_string())?;
                                sandbox.run(&script).map_err(|e| e.to_string())
                            })();
                            let usages = crate::workflow::take_all_usages();
                            crate::workflow::set_task_tool(None);
                            crate::workflow::set_logger(None);
                            crate::workflow::set_usage_sink(false);
                            crate::workflow::set_include_base(None);
                            (res, usages)
                        })
                        .await;

                        // Unwrap join + split usages from the inner
                        // Result so the existing match arms below see
                        // the same shape as before.
                        let (result, all_usages): (
                            std::result::Result<
                                std::result::Result<String, String>,
                                tokio::task::JoinError,
                            >,
                            Vec<crate::providers::Usage>,
                        ) = match outcome {
                            Ok((res, usages)) => (Ok(res), usages),
                            Err(e) => (Err(e), Vec::new()),
                        };

                        let mut workers_count: u32 = 0;
                        if let Some(handle) = &logger_handle {
                            if let Ok(mut l) = handle.lock() {
                                let _ = match &result {
                                    Ok(Ok(text)) => l.done(text),
                                    Ok(Err(e)) => l.error(e),
                                    Err(e) => l.error(&e.to_string()),
                                };
                                workers_count = l.worker_count();
                            }
                        }
                        let total = crate::tool_display::format_duration(wf_started.elapsed());

                        // Stage I: roll up per-worker usage into the
                        // closing summary. Cost via the model_catalogue
                        // pricing path; tier-billed / unknown models
                        // show "cost unknown" instead of a number.
                        let total_in: u64 = all_usages
                            .iter()
                            .map(|u| u.input_tokens as u64)
                            .sum();
                        let total_out: u64 = all_usages
                            .iter()
                            .map(|u| u.output_tokens as u64)
                            .sum();
                        let cost_suffix = if all_usages.is_empty() {
                            String::new()
                        } else {
                            let token_usage = crate::model_catalogue::TokenUsage {
                                prompt_tokens: total_in.min(u32::MAX as u64) as u32,
                                completion_tokens: total_out.min(u32::MAX as u64) as u32,
                                cached_input_tokens: 0,
                                cache_creation_tokens: 0,
                                reasoning_tokens: 0,
                            };
                            let catalogue = crate::model_catalogue::EffectiveCatalogue::load();
                            let cost = catalogue.compute_cost_usd(&config.model, &token_usage);
                            let token_str = format!(
                                "{} in / {} out",
                                format_token_count(total_in),
                                format_token_count(total_out),
                            );
                            match cost {
                                Some(c) if c > 0.0 => {
                                    format!(", {token_str} (≈${c:.4})")
                                }
                                Some(_) => format!(", {token_str} (free)"),
                                None => format!(", {token_str} (cost unknown)"),
                            }
                        };
                        println!(
                            "{COLOR_DIM}workflow done — {workers_count} workers, total {total}{cost_suffix}{COLOR_RESET}"
                        );

                        match result {
                            Ok(Ok(text)) => println!("{COLOR_GREEN}{text}{COLOR_RESET}"),
                            Ok(Err(e)) => println!(
                                "{COLOR_YELLOW}/workflow run: script failed: {e}{COLOR_RESET}"
                            ),
                            Err(e) => println!(
                                "{COLOR_YELLOW}/workflow run: worker thread panicked: {e}{COLOR_RESET}"
                            ),
                        }
                    }
                }
                SlashCommand::WorkflowList => match std::env::current_dir() {
                    Ok(cwd) => match crate::workflow::list_workflows(&cwd) {
                        Ok(workflows) if workflows.is_empty() => {
                            println!(
                                "{COLOR_DIM}no workflows under .thclaws/workflows/{COLOR_RESET}"
                            );
                        }
                        Ok(workflows) => {
                            for wf in &workflows {
                                let preview = if wf.prompt.chars().count() > 50 {
                                    let head: String = wf.prompt.chars().take(50).collect();
                                    format!("{head}…")
                                } else {
                                    wf.prompt.clone()
                                };
                                let id_short: String = wf.id.chars().take(20).collect();
                                let err_suffix = if wf.workers_error > 0 {
                                    format!(" ({} err)", wf.workers_error)
                                } else {
                                    String::new()
                                };
                                println!(
                                    "  {id_short}  {icon} {done}/{started}w{err_suffix}  {preview}",
                                    icon = wf.status.icon(),
                                    done = wf.workers_done,
                                    started = wf.workers_started,
                                );
                            }
                        }
                        Err(e) => println!(
                            "{COLOR_YELLOW}/workflow list: {e}{COLOR_RESET}"
                        ),
                    },
                    Err(e) => println!(
                        "{COLOR_YELLOW}/workflow list: can't read cwd: {e}{COLOR_RESET}"
                    ),
                },
                SlashCommand::WorkflowInspect(prefix) => {
                    let cwd = match std::env::current_dir() {
                        Ok(c) => c,
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/workflow inspect: can't read cwd: {e}{COLOR_RESET}"
                            );
                            continue;
                        }
                    };
                    let id = match crate::workflow::resolve_id_prefix(&cwd, &prefix) {
                        Ok(id) => id,
                        Err(e) => {
                            println!("{COLOR_YELLOW}/workflow inspect: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    let events = match crate::workflow::read_events(&cwd, &id) {
                        Ok(e) => e,
                        Err(e) => {
                            println!("{COLOR_YELLOW}/workflow inspect: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    println!("{COLOR_DIM}workflow {id}{COLOR_RESET}");
                    for ev in &events {
                        let kind = ev.get("kind").and_then(|k| k.as_str()).unwrap_or("?");
                        let ts = ev.get("ts").and_then(|t| t.as_str()).unwrap_or("?");
                        let take_preview = |s: &str, cap: usize| -> String {
                            if s.chars().count() > cap {
                                let head: String = s.chars().take(cap).collect();
                                format!("{head}…")
                            } else {
                                s.to_string()
                            }
                        };
                        match kind {
                            "start" => {
                                let prompt = ev
                                    .get("prompt")
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("");
                                println!("  {ts}  start    {prompt}");
                            }
                            "worker_start" => {
                                let worker =
                                    ev.get("worker").and_then(|w| w.as_str()).unwrap_or("?");
                                let prompt = ev
                                    .get("prompt")
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("");
                                println!(
                                    "  {ts}  {worker} →   {}",
                                    take_preview(prompt, 80)
                                );
                            }
                            "worker_done" => {
                                let worker =
                                    ev.get("worker").and_then(|w| w.as_str()).unwrap_or("?");
                                let output = ev
                                    .get("output")
                                    .and_then(|o| o.as_str())
                                    .unwrap_or("");
                                println!(
                                    "  {ts}  {worker} ✓   {}",
                                    take_preview(output, 80)
                                );
                            }
                            "worker_error" => {
                                let worker =
                                    ev.get("worker").and_then(|w| w.as_str()).unwrap_or("?");
                                let err =
                                    ev.get("error").and_then(|e| e.as_str()).unwrap_or("");
                                println!(
                                    "  {ts}  {worker} ✗   {}",
                                    take_preview(err, 80)
                                );
                            }
                            "done" => {
                                let result = ev
                                    .get("result")
                                    .and_then(|r| r.as_str())
                                    .unwrap_or("");
                                println!(
                                    "  {ts}  done     {}",
                                    take_preview(result, 80)
                                );
                            }
                            "error" => {
                                let err =
                                    ev.get("error").and_then(|e| e.as_str()).unwrap_or("");
                                println!("  {ts}  error    {err}");
                            }
                            other => {
                                println!("  {ts}  {other}");
                            }
                        }
                    }
                }
                SlashCommand::WorkflowRm(prefix) => {
                    let cwd = match std::env::current_dir() {
                        Ok(c) => c,
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/workflow rm: can't read cwd: {e}{COLOR_RESET}"
                            );
                            continue;
                        }
                    };
                    let id = match crate::workflow::resolve_id_prefix(&cwd, &prefix) {
                        Ok(id) => id,
                        Err(e) => {
                            println!("{COLOR_YELLOW}/workflow rm: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    use std::io::{BufRead as _, Write as _};
                    print!("{COLOR_DIM}remove workflow {id}? [y/N]: {COLOR_RESET}");
                    let _ = std::io::stdout().flush();
                    let mut answer = String::new();
                    if std::io::stdin().lock().read_line(&mut answer).is_err() {
                        continue;
                    }
                    let answer = answer.trim().to_lowercase();
                    if answer != "y" && answer != "yes" {
                        println!("{COLOR_DIM}/workflow rm: cancelled{COLOR_RESET}");
                        continue;
                    }
                    match crate::workflow::delete_workflow(&cwd, &id) {
                        Ok(()) => {
                            println!("{COLOR_DIM}removed {id}{COLOR_RESET}")
                        }
                        Err(e) => println!(
                            "{COLOR_YELLOW}/workflow rm: {e}{COLOR_RESET}"
                        ),
                    }
                }
                SlashCommand::WorkflowResume(prefix) => {
                    let cwd = match std::env::current_dir() {
                        Ok(c) => c,
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/workflow resume: can't read cwd: {e}{COLOR_RESET}"
                            );
                            continue;
                        }
                    };
                    let id = match crate::workflow::resolve_id_prefix(&cwd, &prefix) {
                        Ok(id) => id,
                        Err(e) => {
                            println!("{COLOR_YELLOW}/workflow resume: {e}{COLOR_RESET}");
                            continue;
                        }
                    };
                    let script = match crate::workflow::read_workflow_script(&cwd, &id) {
                        Ok(s) => s,
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/workflow resume: can't read script.js for {id}: {e}{COLOR_RESET}"
                            );
                            continue;
                        }
                    };
                    let cache = match crate::workflow::read_completed_workers(&cwd, &id) {
                        Ok(v) => v,
                        Err(e) => {
                            println!(
                                "{COLOR_YELLOW}/workflow resume: can't read state.jsonl for {id}: {e}{COLOR_RESET}"
                            );
                            continue;
                        }
                    };
                    let cache_len = cache.len();
                    println!(
                        "{COLOR_DIM}/workflow resume: id={id} — {cache_len} cached worker(s){COLOR_RESET}"
                    );

                    // Open the logger in append mode and seed the
                    // worker counter so newly-spawned workers
                    // continue numbering past the cache.
                    let logger_handle: Option<crate::workflow::LoggerHandle> =
                        match crate::workflow::WorkflowLogger::new(id.clone(), &cwd) {
                            Ok(mut l) => {
                                l.set_next_worker_id(cache_len as u32);
                                Some(std::sync::Arc::new(std::sync::Mutex::new(l)))
                            }
                            Err(e) => {
                                println!(
                                    "{COLOR_YELLOW}/workflow resume: can't open state.jsonl: {e}{COLOR_RESET}"
                                );
                                continue;
                            }
                        };

                    let wf_started = std::time::Instant::now();
                    let task_tool = tool_registry.get(crate::subagent::TOOL_NAME);
                    let logger_for_thread = logger_handle.clone();
                    let cache_for_thread = Some(cache);
                    let script_for_thread = script.clone();
                    let include_base_for_thread = Some(cwd.clone());

                    type WfBlockingOut = (
                        std::result::Result<String, String>,
                        Vec<crate::providers::Usage>,
                        usize,
                    );
                    let outcome: std::result::Result<
                        WfBlockingOut,
                        tokio::task::JoinError,
                    > = tokio::task::spawn_blocking(move || {
                        crate::workflow::set_task_tool(task_tool);
                        crate::workflow::set_logger(logger_for_thread);
                        crate::workflow::set_usage_sink(true);
                        crate::workflow::set_replay_cache(cache_for_thread);
                        crate::workflow::set_include_base(include_base_for_thread);
                        let res = (|| -> std::result::Result<String, String> {
                            let mut sandbox = crate::workflow::WorkflowSandbox::new()
                                .map_err(|e| e.to_string())?;
                            sandbox.run(&script_for_thread).map_err(|e| e.to_string())
                        })();
                        let usages = crate::workflow::take_all_usages();
                        let remaining = crate::workflow::replay_remaining();
                        crate::workflow::set_task_tool(None);
                        crate::workflow::set_logger(None);
                        crate::workflow::set_usage_sink(false);
                        crate::workflow::set_replay_cache(None);
                        crate::workflow::set_include_base(None);
                        (res, usages, remaining)
                    })
                    .await;

                    let (result, all_usages, remaining) = match outcome {
                        Ok((res, usages, rem)) => (Ok(res), usages, rem),
                        Err(e) => (Err(e), Vec::new(), 0),
                    };

                    if remaining > 0 {
                        println!(
                            "{COLOR_YELLOW}/workflow resume: {remaining} cached worker(s) left unused — script may have diverged{COLOR_RESET}"
                        );
                    }

                    if let Some(handle) = &logger_handle {
                        if let Ok(mut l) = handle.lock() {
                            let _ = match &result {
                                Ok(Ok(text)) => l.done(text),
                                Ok(Err(e)) => l.error(e),
                                Err(e) => l.error(&e.to_string()),
                            };
                        }
                    }

                    let total =
                        crate::tool_display::format_duration(wf_started.elapsed());
                    let total_in: u64 = all_usages
                        .iter()
                        .map(|u| u.input_tokens as u64)
                        .sum();
                    let total_out: u64 = all_usages
                        .iter()
                        .map(|u| u.output_tokens as u64)
                        .sum();
                    println!(
                        "{COLOR_DIM}workflow resume done — {cache_len} replayed + {fresh} fresh, total {total}, {} in / {} out{COLOR_RESET}",
                        format_token_count(total_in),
                        format_token_count(total_out),
                        fresh = all_usages.len(),
                    );

                    match result {
                        Ok(Ok(text)) => println!("{COLOR_GREEN}{text}{COLOR_RESET}"),
                        Ok(Err(e)) => println!(
                            "{COLOR_YELLOW}/workflow resume: script failed: {e}{COLOR_RESET}"
                        ),
                        Err(e) => println!(
                            "{COLOR_YELLOW}/workflow resume: worker thread panicked: {e}{COLOR_RESET}"
                        ),
                    }
                }
                SlashCommand::WorkflowExec(path) => {
                    // Mid-session equivalent of `thclaws --workflow <path>`:
                    // skip author/review, just execute the script from disk.
                    // Delegates to `workflow::headless::run` so the wiring
                    // (logger, sandbox, factory) stays in one place — the
                    // headless runner's println/eprintln land directly in
                    // the REPL terminal, which is already the user's view.
                    let trimmed = path.trim();
                    if trimmed.is_empty() {
                        println!("{COLOR_YELLOW}/workflow exec: missing path{COLOR_RESET}");
                        continue;
                    }
                    let script_path = std::path::PathBuf::from(trimmed);
                    println!(
                        "{COLOR_DIM}/workflow exec: running {}…{COLOR_RESET}",
                        script_path.display()
                    );
                    match crate::workflow::headless::run(config.clone(), script_path, None)
                        .await
                    {
                        Ok(0) => {}
                        Ok(code) => println!(
                            "{COLOR_YELLOW}/workflow exec: exited with code {code}{COLOR_RESET}"
                        ),
                        Err(e) => {
                            println!("{COLOR_YELLOW}/workflow exec: {e}{COLOR_RESET}")
                        }
                    }
                }
                SlashCommand::Unknown(what) => {
                    println!("{COLOR_YELLOW}unknown command: {what}{COLOR_RESET}");
                }
            }
            continue;
        }

        // `! command` — run a shell command directly (output goes to terminal).
        if let Some(shell_cmd) = line.strip_prefix('!') {
            let shell_cmd = shell_cmd.trim();
            if shell_cmd.is_empty() {
                println!("{COLOR_YELLOW}usage: ! <command>{COLOR_RESET}");
                continue;
            }
            println!("{COLOR_DIM}$ {shell_cmd}{COLOR_RESET}");
            let status = crate::util::shell_command_sync(shell_cmd).status();
            // If the child left the cursor mid-line (e.g. `cat` on a file with
            // no trailing newline), readline's next-prompt render issues a CR
            // + clear-to-EOL and wipes whatever the child just wrote. Emit a
            // bare newline so the child's output stays on its own visible line.
            println!();
            match status {
                Ok(s) if !s.success() => {
                    println!(
                        "{COLOR_YELLOW}[exit code {}]{COLOR_RESET}",
                        s.code().unwrap_or(-1)
                    );
                }
                Err(e) => println!("{COLOR_YELLOW}shell error: {e}{COLOR_RESET}"),
                _ => {}
            }
            continue;
        }

        // Run a turn and stream the output live.
        // Ctrl-C during streaming cancels the turn cleanly.
        lead_log!("\n{COLOR_CYAN}{REPL_PROMPT}{line}{COLOR_RESET}\n{COLOR_GREEN}");
        print!("{COLOR_GREEN}");
        let _ = std::io::stdout().flush();
        let turn_start = std::time::Instant::now();
        repl_cancel.reset();
        crate::gateway_turn::set_session(&session.id);
        let mut stream = Box::pin(agent.run_turn(line.to_string()));
        let mut _cancelled = false;
        let mut last_was_thinking = false;
        let mut active_tools: std::collections::HashMap<
            String,
            crate::tool_display::ActiveToolDisplay,
        > = std::collections::HashMap::new();
        let mut spinner_tick: u32 = 0;
        let mut is_connecting = true;
        let mut is_thinking_after_tool = false;
        loop {
            let anim_delay = if is_connecting || is_thinking_after_tool || !active_tools.is_empty()
            {
                crate::tool_display::SPINNER_INTERVAL
            } else {
                std::time::Duration::from_secs(300)
            };
            let ev = tokio::select! {
                ev = stream.next() => ev,
                _ = tokio::signal::ctrl_c() => {
                    print!("{}", crate::tool_display::clear_thinking_line());
                    _cancelled = true;
                    println!("{COLOR_RESET}\n{COLOR_YELLOW}[cancelled by Ctrl-C]{COLOR_RESET}");
                    repl_cancel.cancel();
                    drop(stream);
                    // The calls finished before the stop were billed.
                    let partial = agent.partial_turn_usage();
                    if partial.prompt_tokens() > 0 || partial.output_tokens > 0 {
                        let line = book_repl_turn(
                            &config,
                            &mut session,
                            &mut session_cost_usd,
                            &mut session_cost_for,
                            &partial,
                            turn_start.elapsed(),
                            Some("stopped"),
                        );
                        println!("{COLOR_DIM}{line}{COLOR_RESET}");
                    }
                    break;
                }
                Some(msgs) = inbox_rx.recv(), if team_enabled => {
                    // F29: a teammate reported mid-turn. Show it now for
                    // visibility and buffer it; we handle it after this turn
                    // (can't run a nested turn while `stream` borrows `agent`).
                    print!("{}", crate::tool_display::clear_thinking_line());
                    for m in &msgs {
                        println!(
                            "{COLOR_RESET}\n{COLOR_CYAN}[{} reported — handling after this turn]{COLOR_RESET}",
                            m.from
                        );
                    }
                    print!("{COLOR_GREEN}");
                    let _ = std::io::stdout().flush();
                    deferred_team.extend(msgs);
                    continue;
                }
                _ = tokio::time::sleep(anim_delay) => {
                    spinner_tick += 1;
                    if is_connecting {
                        let elapsed = turn_start.elapsed();
                        print!("{}", crate::tool_display::format_thinking_spinner(elapsed, spinner_tick));
                        let _ = std::io::stdout().flush();
                    } else if !active_tools.is_empty() {
                        if let Some(id) = active_tools.iter().min_by_key(|(_, td)| td.started_at).map(|(k, _)| k.clone()) {
                            if let Some(td) = active_tools.get_mut(&id) {
                                print!("{}", crate::tool_display::format_tool_spinner(&td.label, td.elapsed(), spinner_tick));
                                let _ = std::io::stdout().flush();
                                td.last_heartbeat_at = std::time::Instant::now();
                            }
                        }
                    } else if is_thinking_after_tool {
                        let elapsed = turn_start.elapsed();
                        print!("{}", crate::tool_display::format_thinking_spinner(elapsed, spinner_tick));
                        let _ = std::io::stdout().flush();
                    }
                    continue;
                }
            };
            let Some(ev) = ev else { break };
            let is_content_event = matches!(
                &ev,
                Ok(AgentEvent::Text(_))
                    | Ok(AgentEvent::Thinking(_))
                    | Ok(AgentEvent::ToolCallStart { .. })
                    | Ok(AgentEvent::ToolCallResult { .. })
                    | Err(_)
            );
            if (is_connecting || is_thinking_after_tool) && is_content_event {
                if !matches!(&ev, Ok(AgentEvent::ToolCallStart { .. })) {
                    print!("{}", crate::tool_display::clear_thinking_line());
                    print!("{COLOR_RESET}");
                    let _ = std::io::stdout().flush();
                }
                is_connecting = false;
                is_thinking_after_tool = false;
                spinner_tick = 0;
            }
            match ev {
                Ok(AgentEvent::IterationStart { .. }) => {}
                Ok(AgentEvent::UserMessageInjected { text }) => {
                    println!("\n{COLOR_DIM}[injected mid-turn]{COLOR_RESET} {text}");
                    let _ = std::io::stdout().flush();
                }
                Ok(AgentEvent::Text(s)) => {
                    if last_was_thinking {
                        println!();
                        last_was_thinking = false;
                    }
                    print!("{s}");
                    let _ = std::io::stdout().flush();
                    lead_log!("{s}");
                }
                Ok(AgentEvent::Thinking(s)) => {
                    // Dim-italic so reasoning is visibly distinct from
                    // the model's final answer in the CLI stream.
                    print!("\x1b[2;3m{s}\x1b[0m");
                    last_was_thinking = true;
                    let _ = std::io::stdout().flush();
                }
                Ok(AgentEvent::ToolCallStart {
                    id, name, input, ..
                }) => {
                    last_was_thinking = false;
                    let label = crate::tool_display::tool_label(&name, &input);
                    active_tools.insert(
                        id,
                        crate::tool_display::ActiveToolDisplay::new(label.clone()),
                    );
                    print!(
                        "{}",
                        crate::tool_display::format_tool_spinner(
                            &label,
                            std::time::Duration::ZERO,
                            0
                        )
                    );
                    lead_log!("{COLOR_RESET}\n{COLOR_DIM}[tool: {label}]{COLOR_RESET}");
                    let _ = std::io::stdout().flush();
                }
                Ok(AgentEvent::ToolCallResult {
                    id, name, output, ..
                }) => {
                    let td = active_tools.remove(&id);
                    if td.is_none() {
                        eprintln!("{COLOR_DIM}[tool-display] result for '{name}' (id={id}) has no matching start{COLOR_RESET}");
                    }
                    let dur_val = td.as_ref().map(|t| t.elapsed()).unwrap_or_default();
                    if let Some(n) = crate::cloudgate::closed_notice(&output) {
                        println!("\n{COLOR_YELLOW}{n}{COLOR_RESET}");
                    }
                    match output {
                        Ok(ref body) => {
                            let src_suffix = crate::tools::extract_tool_source(body)
                                .map(|s| crate::tool_display::sanitize_label_field(s))
                                .map(|s| format!(" {COLOR_DIM}(via {s}){COLOR_RESET}"))
                                .unwrap_or_default();
                            let label = td.as_ref().map(|t| t.label.as_str()).unwrap_or(&name);
                            print!(
                                "{}{src_suffix}",
                                crate::tool_display::format_tool_done(label, dur_val, false)
                            );
                            lead_log!(
                                " {COLOR_DIM}✓ {}{COLOR_RESET}{src_suffix}\n{COLOR_GREEN}",
                                crate::tool_display::format_duration(dur_val)
                            );
                        }
                        Err(ref e) => {
                            let label = td.as_ref().map(|t| t.label.as_str()).unwrap_or(&name);
                            print!(
                                "{}",
                                crate::tool_display::format_tool_done(label, dur_val, true)
                            );
                            lead_log!(
                                " {COLOR_YELLOW}✗ {} {e}{COLOR_RESET}\n{COLOR_GREEN}",
                                crate::tool_display::format_duration(dur_val)
                            );
                        }
                    }
                    if PLAN_TOOL_NAMES.contains(&name.as_str()) {
                        if let Some(plan) = crate::tools::plan_state::get() {
                            let block = format_plan_for_cli(&plan);
                            print!("{block}");
                            lead_log!("{block}");
                        }
                    }
                    if active_tools.is_empty() {
                        is_thinking_after_tool = true;
                        spinner_tick = 0;
                        print!(
                            "{}",
                            crate::tool_display::format_thinking_spinner(turn_start.elapsed(), 0)
                        );
                    }
                    print!("{COLOR_GREEN}");
                    let _ = std::io::stdout().flush();
                }
                Ok(AgentEvent::ToolCallDenied { id, name, .. }) => {
                    let td = active_tools.remove(&id);
                    let dur_str = td
                        .as_ref()
                        .map(|t| format!(" {}", crate::tool_display::format_duration(t.elapsed())))
                        .unwrap_or_default();
                    print!("{}", crate::tool_display::clear_thinking_line());
                    println!("{COLOR_RESET}\n{COLOR_YELLOW}[denied: {name}{dur_str}]{COLOR_RESET}");
                    lead_log!(
                        "{COLOR_RESET}\n{COLOR_YELLOW}[denied: {name}{dur_str}]{COLOR_RESET}\n{COLOR_GREEN}"
                    );
                    if active_tools.is_empty() {
                        is_thinking_after_tool = true;
                        spinner_tick = 0;
                        print!(
                            "{}",
                            crate::tool_display::format_thinking_spinner(turn_start.elapsed(), 0)
                        );
                    }
                    print!("{COLOR_GREEN}");
                    let _ = std::io::stdout().flush();
                }
                Ok(AgentEvent::Progress(kind)) => {
                    use crate::providers::ProgressKind;
                    match kind {
                        ProgressKind::Thinking => {}
                        ProgressKind::ToolStart { id, label } => {
                            if is_connecting || is_thinking_after_tool {
                                is_connecting = false;
                                is_thinking_after_tool = false;
                                spinner_tick = 0;
                            }
                            active_tools.insert(
                                id,
                                crate::tool_display::ActiveToolDisplay::new(label.clone()),
                            );
                            print!(
                                "{}",
                                crate::tool_display::format_tool_spinner(
                                    &label,
                                    std::time::Duration::ZERO,
                                    0
                                )
                            );
                            lead_log!("{COLOR_RESET}\n{COLOR_DIM}[tool: {label}]{COLOR_RESET}");
                            let _ = std::io::stdout().flush();
                        }
                        ProgressKind::ToolDone {
                            id,
                            label,
                            is_error,
                        } => {
                            let td = active_tools.remove(&id);
                            let dur = td.as_ref().map(|t| t.elapsed()).unwrap_or_default();
                            print!(
                                "{}",
                                crate::tool_display::format_tool_done(&label, dur, is_error)
                            );
                            lead_log!(
                                " {COLOR_DIM}{} {}{COLOR_RESET}\n{COLOR_GREEN}",
                                if is_error { "✗" } else { "✓" },
                                crate::tool_display::format_duration(dur)
                            );
                            let _ = std::io::stdout().flush();
                            if active_tools.is_empty() {
                                is_thinking_after_tool = true;
                                spinner_tick = 0;
                                print!(
                                    "{}",
                                    crate::tool_display::format_thinking_spinner(
                                        turn_start.elapsed(),
                                        0
                                    )
                                );
                                let _ = std::io::stdout().flush();
                            }
                            print!("{COLOR_GREEN}");
                            let _ = std::io::stdout().flush();
                        }
                    }
                }
                Ok(AgentEvent::Done { stop_reason, usage }) => {
                    if is_thinking_after_tool || is_connecting {
                        print!("{}", crate::tool_display::clear_thinking_line());
                        is_thinking_after_tool = false;
                        is_connecting = false;
                    }
                    print!("{COLOR_RESET}");
                    if let Some(reason) = stop_reason {
                        if reason == "max_iterations" {
                            println!("\n{COLOR_YELLOW}[hit max_iterations]{COLOR_RESET}");
                            lead_log!("\n{COLOR_YELLOW}[hit max_iterations]{COLOR_RESET}\n");
                        }
                    }
                    // Show token usage + elapsed turn duration, and book it.
                    let line = book_repl_turn(
                        &config,
                        &mut session,
                        &mut session_cost_usd,
                        &mut session_cost_for,
                        &usage,
                        turn_start.elapsed(),
                        None,
                    );
                    // Push the running total to the Cardputer display.
                    // Send fails silently when no device is paired —
                    // we don't want a missing buddy to disrupt the REPL.
                    #[cfg(feature = "cost_bridge")]
                    let _ = cost_bridge.tx_cost.send(session_cost_usd);
                    println!("\n{COLOR_DIM}{line}{COLOR_RESET}");
                    lead_log!("\n{COLOR_DIM}{line}{COLOR_RESET}\n");
                    let _ = std::io::stdout().flush();

                    // Auto-save the session after each completed turn.
                    if let Some(store) = &session_store {
                        session.sync(agent.history_snapshot());
                        if let Err(e) = store.save(&mut session) {
                            eprintln!("{COLOR_YELLOW}[autosave failed: {e}]{COLOR_RESET}");
                        }
                    }
                }
                Err(e) => {
                    println!("{COLOR_RESET}\n{COLOR_YELLOW}error: {e}{COLOR_RESET}");
                    lead_log!("{COLOR_RESET}\n{COLOR_YELLOW}error: {e}{COLOR_RESET}\n");
                    drop(stream);
                    let partial = agent.partial_turn_usage();
                    if partial.prompt_tokens() > 0 || partial.output_tokens > 0 {
                        let line = book_repl_turn(
                            &config,
                            &mut session,
                            &mut session_cost_usd,
                            &mut session_cost_for,
                            &partial,
                            turn_start.elapsed(),
                            Some("failed"),
                        );
                        println!("{COLOR_DIM}{line}{COLOR_RESET}");
                    }
                    break;
                }
            }
        }
    }

    // Discard-on-exit for sessions the user never engaged with —
    // same rule as the GUI worker (see shared_session.rs near
    // `SessionEnd` for the rationale). A fresh CLI launch mints a
    // session whose JSONL header lands on disk on first event;
    // exiting without a single message leaves an empty file that
    // shows up in the sidebar / `--resume last` flow as a
    // confusing ghost entry.
    if session.messages.is_empty() && session.title.is_none() {
        if let Some(ref store) = session_store {
            match store.delete(&session.id) {
                Ok(()) => eprintln!(
                    "{COLOR_DIM}[session] discarded empty session {} on exit{COLOR_RESET}",
                    session.id
                ),
                Err(e) => eprintln!(
                    "{COLOR_YELLOW}[session] could not discard empty session {}: {e}{COLOR_RESET}",
                    session.id
                ),
            }
        }
    }

    // M6.35 HOOK2: fire session_end before teardown.
    crate::hooks::fire_session(
        &hooks_arc,
        crate::hooks::HookEvent::SessionEnd,
        &session.id,
        &config.model,
    );
    // Kill any teammate processes spawned by this session.
    // M6.34 TEAM3: scoped to this lead's team_dir.
    crate::team::kill_my_teammates();
    crate::audit::shutdown();
    println!("{COLOR_DIM}bye{COLOR_RESET}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_exit_codes() {
        use super::print_exit as x;
        assert_eq!(print_exit_code(None, false, false), x::OK);
        assert_eq!(print_exit_code(Some("end_turn"), false, false), x::OK);
        assert_eq!(
            print_exit_code(Some("max_iterations"), false, false),
            x::MAX_ITERATIONS
        );
        assert_eq!(
            print_exit_code(Some("degenerate_tool_loop"), false, false),
            x::TOOL_LOOP
        );
        assert_eq!(
            print_exit_code(Some("max_iterations"), true, false),
            x::TIMEOUT
        );
        assert_eq!(print_exit_code(None, true, true), x::ERROR);
    }

    /// A KMS name may contain spaces — the sidebar creates them — and
    /// `/kms drop` took only the first token, so deleting "Age of
    /// Abundance" from the sidebar tried to delete a KMS called "Age"
    /// and reported that it did not exist. The name is whatever is left
    /// once the flags are removed, quoted or not.
    #[test]
    fn kms_drop_keeps_a_name_that_has_spaces() {
        for line in [
            "drop Age of Abundance --force",
            "drop \"Age of Abundance\" --force",
            "drop --force 'Age of Abundance'",
        ] {
            let SlashCommand::KmsDrop { name, force } = parse_kms_subcommand(line) else {
                panic!("not a drop command: {line}");
            };
            assert_eq!(name, "Age of Abundance", "from: {line}");
            assert!(force, "from: {line}");
        }

        // A plain name and the dry-run default still behave.
        let SlashCommand::KmsDrop { name, force } = parse_kms_subcommand("drop notes") else {
            panic!("not a drop command");
        };
        assert_eq!(name, "notes");
        assert!(!force);

        assert!(matches!(
            parse_kms_subcommand("drop --force"),
            SlashCommand::Unknown(_)
        ));
        assert!(matches!(
            parse_kms_subcommand("drop notes --nope"),
            SlashCommand::Unknown(_)
        ));
    }

    /// Every `/kms` subcommand that takes a KMS name must take one with
    /// spaces in it. They all split on whitespace, so "Age of Abundance"
    /// became "Age" — silently, for eleven of them, and `/kms dump` wrote
    /// the rest of the name into the note it filed in the wrong place.
    #[test]
    fn every_kms_subcommand_keeps_a_spaced_name_whole() {
        let _h = crate::research::test_helpers::scoped_home();
        crate::kms::create("Age of Abundance", crate::kms::KmsScope::Project).unwrap();
        let name = "Age of Abundance";

        // Typed bare: the run of words that names an existing KMS is the name.
        match parse_kms_subcommand("dump Age of Abundance note to self") {
            SlashCommand::KmsDump { name: n, text } => {
                assert_eq!(n, name);
                assert_eq!(text, "note to self");
            }
            other => panic!("dump: {other:?}"),
        }
        match parse_kms_subcommand("search Age of Abundance ค่าครองชีพ \"exact phrase\"")
        {
            SlashCommand::KmsSearch {
                name: n,
                query,
                is_pattern,
            } => {
                assert_eq!(n, name);
                assert_eq!(query, "ค่าครองชีพ \"exact phrase\"", "query kept verbatim");
                assert!(!is_pattern);
            }
            other => panic!("search: {other:?}"),
        }
        match parse_kms_subcommand("file-answer Age of Abundance My Title") {
            SlashCommand::KmsFileAnswer { name: n, title } => {
                assert_eq!(n, name);
                assert_eq!(title, "My Title");
            }
            other => panic!("file-answer: {other:?}"),
        }
        // Quoted works whether or not the KMS exists yet.
        match parse_kms_subcommand("dump \"Not Yet Made\" some text") {
            SlashCommand::KmsDump { name: n, text } => {
                assert_eq!(n, "Not Yet Made");
                assert_eq!(text, "some text");
            }
            other => panic!("quoted dump: {other:?}"),
        }
        // Name + flags.
        for line in [
            "verify Age of Abundance --fix",
            "wrap-up Age of Abundance",
            "maintain Age of Abundance --apply",
            "link Age of Abundance --apply",
            "entry Age of Abundance",
            "consolidate Age of Abundance",
        ] {
            let rendered = format!("{:?}", parse_kms_subcommand(line));
            assert!(
                rendered.contains("Age of Abundance"),
                "`{line}` lost the name: {rendered}"
            );
            assert!(!rendered.contains("Unknown"), "`{line}`: {rendered}");
        }
        // The subcommands that take the whole line as the name must accept
        // it quoted as well as bare — quoting is what the others need, so it
        // cannot be the thing that breaks these.
        for sub in ["use", "off", "show", "lint", "reindex"] {
            for line in [
                format!("{sub} Age of Abundance"),
                format!("{sub} \"Age of Abundance\""),
                format!("{sub} 'Age of Abundance'"),
            ] {
                let rendered = format!("{:?}", parse_kms_subcommand(&line));
                assert!(
                    rendered.contains("(\"Age of Abundance\")"),
                    "`{line}` → {rendered}"
                );
            }
        }
        // A bare lower-case name is found loosely and comes back canonical.
        match parse_kms_subcommand("dump age of abundance remember this") {
            SlashCommand::KmsDump { name: n, text } => {
                assert_eq!(n, name);
                assert_eq!(text, "remember this");
            }
            other => panic!("loose dump: {other:?}"),
        }
        // …but never at the expense of a base the first word names exactly:
        // "notes my" must not be pulled into a base called "Notes My".
        crate::kms::create("notes", crate::kms::KmsScope::Project).unwrap();
        crate::kms::create("Notes My", crate::kms::KmsScope::Project).unwrap();
        match parse_kms_subcommand("dump notes my idea") {
            SlashCommand::KmsDump { name: n, text } => {
                assert_eq!((n.as_str(), text.as_str()), ("notes", "my idea"));
            }
            other => panic!("{other:?}"),
        }
        // A one-word name is untouched.
        match parse_kms_subcommand("dump notes hello world") {
            SlashCommand::KmsDump { name: n, text } => {
                assert_eq!((n.as_str(), text.as_str()), ("notes", "hello world"));
            }
            other => panic!("{other:?}"),
        }
    }

    /// Two names cannot be told apart without quotes, so the GUI quotes
    /// them — and the parser has to honour that rather than splitting on
    /// every space.
    #[test]
    fn kms_rename_round_trips_quoted_names() {
        let line = format!(
            "rename {} {}",
            quote_slash_arg("Age of Abundance"),
            quote_slash_arg("ยุคใหม่ ของความรู้")
        );
        let SlashCommand::KmsRename { old, new } = parse_kms_subcommand(&line) else {
            panic!("not a rename command: {line}");
        };
        assert_eq!(old, "Age of Abundance");
        assert_eq!(new, "ยุคใหม่ ของความรู้");

        // A name carrying a double quote falls back to single quoting.
        let line = format!("rename {} b", quote_slash_arg("say \"hi\""));
        let SlashCommand::KmsRename { old, new } = parse_kms_subcommand(&line) else {
            panic!("not a rename command: {line}");
        };
        assert_eq!(old, "say \"hi\"");
        assert_eq!(new, "b");
    }

    #[test]
    fn parse_kms_verify_reads_every_flag() {
        let SlashCommand::KmsVerify {
            name,
            llm,
            stale_days,
            page,
            fix,
            ground,
        } = parse_kms_subcommand("verify notes --llm --fix --stale-days 30 --page deepseek.md")
        else {
            panic!("not a verify command");
        };
        assert_eq!(name.as_deref(), Some("notes"));
        assert!(llm && fix);
        assert_eq!(stale_days, Some(30));
        assert_eq!(page.as_deref(), Some("deepseek"), "the .md is dropped");

        // Bare form: the name falls back to the attached KMS, flags off.
        assert!(!ground);
        // `--ground` needs the auditor, so it turns it on.
        assert!(matches!(
            parse_kms_subcommand("verify notes --ground"),
            SlashCommand::KmsVerify {
                llm: true,
                ground: true,
                ..
            }
        ));
        let SlashCommand::KmsVerify { name, llm, fix, .. } = parse_kms_subcommand("verify") else {
            panic!("not a verify command");
        };
        assert!(name.is_none() && !llm && !fix);
        assert!(matches!(
            parse_kms_subcommand("verify --nope"),
            SlashCommand::Unknown(_)
        ));
    }

    /// The agent/* SDK bridge is a SECOND registry, built fresh in
    /// `build_provider`. The operator's lists were only ever applied to
    /// the agent's own registry, so a run restricted to `Read` still
    /// advertised `mcp__thclaws__Bash` / `Write` / `Edit` to the model.
    /// Same predicate now gates both.
    #[test]
    fn bridge_registry_honours_the_operator_lists() {
        let full = crate::providers::agent_sdk::AgentSdkProvider::default_bridge_registry();
        let names: Vec<String> = full.names().iter().map(|s| s.to_string()).collect();
        assert!(names.iter().any(|n| n == "Bash"), "baseline has Bash");
        assert!(names.iter().any(|n| n == "Read"), "baseline has Read");

        let allow_read = vec!["Read".to_string()];
        let kept: Vec<&String> = names
            .iter()
            .filter(|n| tool_passes_filters(n, Some(&allow_read), None))
            .collect();
        assert_eq!(kept, vec!["Read"], "allow-list keeps only what it names");

        let deny = vec!["Bash".to_string(), "Write".to_string()];
        let kept: Vec<&String> = names
            .iter()
            .filter(|n| tool_passes_filters(n, None, Some(&deny)))
            .collect();
        assert!(!kept.iter().any(|n| *n == "Bash" || *n == "Write"));
        assert!(kept.iter().any(|n| *n == "Read"), "unrelated tools survive");
    }

    /// `--allowed-tools ''` parses to `Some([""])` (app.rs splits the
    /// empty string), which must mean "nothing survives" — the case
    /// `scripts/changelog-stub.sh` relies on to get a tool-free
    /// one-shot generation.
    #[test]
    fn tool_filters_govern_task_and_workflow_run() {
        let empty_allow = vec![String::new()];
        assert!(!tool_passes_filters("Task", Some(&empty_allow), None));
        assert!(!tool_passes_filters(
            "WorkflowRun",
            Some(&empty_allow),
            None
        ));

        // No lists at all → unrestricted.
        assert!(tool_passes_filters("Task", None, None));

        // An allow-list keeps only what it names.
        let allow_read = vec!["Read".to_string()];
        assert!(!tool_passes_filters("Task", Some(&allow_read), None));
        let allow_task = vec!["Read".to_string(), "Task".to_string()];
        assert!(tool_passes_filters("Task", Some(&allow_task), None));
        assert!(!tool_passes_filters("WorkflowRun", Some(&allow_task), None));

        // Deny wins over allow.
        let deny_task = vec!["Task".to_string()];
        assert!(!tool_passes_filters(
            "Task",
            Some(&allow_task),
            Some(&deny_task)
        ));
        assert!(tool_passes_filters(
            "Task",
            None,
            Some(&vec!["Bash".into()])
        ));
    }

    #[test]
    fn cloud_push_pull_positional_slug_and_em_dash() {
        // positional slug (no --workspace)
        match parse_cloud_subcommand("push my-agent") {
            SlashCommand::Cloud(CloudSlash::Push {
                workspace, delete, ..
            }) => {
                assert_eq!(workspace.as_deref(), Some("my-agent"));
                assert!(!delete);
            }
            other => panic!("expected Push, got {other:?}"),
        }
        // em-dash flags normalize to "--", positional still resolves
        match parse_cloud_subcommand("pull my-agent —delete —dry-run") {
            SlashCommand::Cloud(CloudSlash::Pull {
                workspace,
                delete,
                dry_run,
                ..
            }) => {
                assert_eq!(workspace.as_deref(), Some("my-agent"));
                assert!(delete);
                assert!(dry_run);
            }
            other => panic!("expected Pull, got {other:?}"),
        }
        // --workspace still works; flags-only has no positional
        match parse_cloud_subcommand("push --workspace ws1 --delete") {
            SlashCommand::Cloud(CloudSlash::Push {
                workspace, delete, ..
            }) => {
                assert_eq!(workspace.as_deref(), Some("ws1"));
                assert!(delete);
            }
            other => panic!("expected Push, got {other:?}"),
        }
        match parse_cloud_subcommand("push --dry-run") {
            SlashCommand::Cloud(CloudSlash::Push {
                workspace, dry_run, ..
            }) => {
                assert_eq!(workspace, None);
                assert!(dry_run);
            }
            other => panic!("expected Push, got {other:?}"),
        }
    }

    #[test]
    fn format_token_count_thresholds() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(1_000), "1.0k");
        assert_eq!(format_token_count(1_234), "1.2k");
        assert_eq!(format_token_count(9_950), "9.9k");
        assert_eq!(format_token_count(10_000), "10k");
        assert_eq!(format_token_count(312_500), "312k");
        assert_eq!(format_token_count(1_000_000), "1.0M");
        assert_eq!(format_token_count(2_300_000), "2.3M");
    }

    #[test]
    fn readline_config_matches_platform() {
        #[cfg(windows)]
        assert_eq!(
            readline_config().behavior(),
            rustyline::Behavior::PreferTerm
        );
        #[cfg(not(windows))]
        assert_eq!(readline_config().behavior(), rustyline::Behavior::Stdio);
    }

    #[test]
    fn grapheme_backspace_deletes_whole_cluster() {
        // ASCII: one codepoint per grapheme.
        assert_eq!(grapheme_backspace_chars("abc", 1), 1);
        // Combining acute: "e" + U+0301 = one grapheme, two codepoints.
        assert_eq!(grapheme_backspace_chars("abe\u{301}", 1), 2);
        // Thai consonant + tone mark (U+0E48) = one cluster, two codepoints.
        assert_eq!(grapheme_backspace_chars("ก\u{0E48}", 1), 2);
        // Emoji ZWJ family = one grapheme, five codepoints.
        assert_eq!(grapheme_backspace_chars("👨\u{200d}👩\u{200d}👧", 1), 5);
        // Beginning-of-line: nothing to delete (handler defers to default).
        assert_eq!(grapheme_backspace_chars("", 1), 0);
        // Repeat count spans multiple clusters: last 2 of [a, b, é] = 1 + 2.
        assert_eq!(grapheme_backspace_chars("abe\u{301}", 2), 3);
    }

    #[test]
    fn parse_slash_returns_none_for_plain_text() {
        assert!(parse_slash("hello").is_none());
        assert!(parse_slash("").is_none());
        assert!(parse_slash("  ").is_none());
    }

    #[test]
    fn parse_slash_help_aliases() {
        assert_eq!(parse_slash("/help"), Some(SlashCommand::Help));
        assert_eq!(parse_slash("/h"), Some(SlashCommand::Help));
        assert_eq!(parse_slash("/?"), Some(SlashCommand::Help));
    }

    #[test]
    fn parse_slash_quit_aliases() {
        assert_eq!(parse_slash("/quit"), Some(SlashCommand::Quit));
        assert_eq!(parse_slash("/q"), Some(SlashCommand::Quit));
        assert_eq!(parse_slash("/exit"), Some(SlashCommand::Quit));
    }

    #[test]
    fn parse_slash_cloud_rejects_a_mistyped_flag_instead_of_running() {
        // The one that motivated this: `--dryrun` used to be swallowed and
        // the push ran for real. A typo in the safety word must not silently
        // mean "no safety".
        for input in [
            "/cloud push --dryrun",
            "/cloud pull --dry_run",
            "/cloud push --forcerebind",
            "/cloud push -delete",
            "/cloud rev --delete", // valid flag, wrong subcommand
        ] {
            match parse_slash(input) {
                Some(SlashCommand::Unknown(msg)) => {
                    assert!(msg.contains("unknown option"), "{input:?} → {msg}");
                    assert!(
                        msg.contains("Nothing was run"),
                        "the message must say nothing happened: {msg}"
                    );
                }
                other => panic!("{input:?} should have been refused, got {other:?}"),
            }
        }
    }

    #[test]
    fn parse_slash_cloud_still_accepts_every_real_flag_form() {
        // Guard against the rejection being over-eager.
        let ok = |input: &str| match parse_slash(input) {
            Some(SlashCommand::Cloud(c)) => c,
            other => panic!("{input:?} should have parsed, got {other:?}"),
        };
        match ok("/cloud push --delete --dry-run --force-rebind") {
            CloudSlash::Push {
                delete,
                dry_run,
                force_rebind,
                force,
                ..
            } => assert!(delete && dry_run && force_rebind && force),
            other => panic!("{other:?}"),
        }
        // Both `--workspace` spellings, plus the bare positional.
        for input in [
            "/cloud push --workspace my-ws",
            "/cloud push --workspace=my-ws",
            "/cloud push my-ws",
            "/cloud push —workspace=my-ws", // em-dash tolerance still applies
        ] {
            match ok(input) {
                CloudSlash::Push { workspace, .. } => {
                    assert_eq!(workspace.as_deref(), Some("my-ws"), "{input:?}")
                }
                other => panic!("{input:?} → {other:?}"),
            }
        }
        match ok("/cloud rev --workspace=my-ws") {
            CloudSlash::Revision { workspace } => {
                assert_eq!(workspace.as_deref(), Some("my-ws"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_slash_cloud_revision_takes_an_optional_target() {
        for input in ["/cloud revision", "/cloud rev"] {
            assert_eq!(
                parse_slash(input),
                Some(SlashCommand::Cloud(CloudSlash::Revision {
                    workspace: None
                })),
                "{input:?}"
            );
        }
        // Named the same way push/pull name a workspace: bare positional or
        // the explicit flag (em-dash tolerated, as elsewhere).
        for input in [
            "/cloud revision nvidia-gpu",
            "/cloud rev --workspace nvidia-gpu",
            "/cloud revision —workspace nvidia-gpu",
        ] {
            assert_eq!(
                parse_slash(input),
                Some(SlashCommand::Cloud(CloudSlash::Revision {
                    workspace: Some("nvidia-gpu".to_string())
                })),
                "{input:?}"
            );
        }
    }

    #[test]
    fn parse_slash_cloud_push_force_rebind_implies_force() {
        // `--force-rebind` is a superset of `--force`: it must also skip the
        // divergence guard so the push goes through in any case. Also tolerates
        // an em-dash (—force-rebind) from smart-dash terminals/IMEs.
        for input in [
            "/cloud push nvidia-gpu --force-rebind",
            "/cloud push nvidia-gpu —force-rebind",
        ] {
            match parse_slash(input) {
                Some(SlashCommand::Cloud(CloudSlash::Push {
                    force_rebind,
                    force,
                    ..
                })) => {
                    assert!(force_rebind, "force_rebind should be set for {input:?}");
                    assert!(force, "force-rebind must imply force for {input:?}");
                }
                other => panic!("expected Cloud::Push for {input:?}, got {other:?}"),
            }
        }
        // Plain push: neither flag.
        match parse_slash("/cloud push nvidia-gpu") {
            Some(SlashCommand::Cloud(CloudSlash::Push {
                force,
                force_rebind,
                ..
            })) => {
                assert!(!force && !force_rebind);
            }
            other => panic!("expected Cloud::Push, got {other:?}"),
        }
        // Pull honours the same superset rule.
        match parse_slash("/cloud pull nvidia-gpu --force-rebind") {
            Some(SlashCommand::Cloud(CloudSlash::Pull {
                force,
                force_rebind,
                ..
            })) => {
                assert!(
                    force_rebind && force,
                    "force-rebind must imply force on pull"
                );
            }
            other => panic!("expected Cloud::Pull, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_model_captures_arg() {
        assert_eq!(
            parse_slash("/model claude-sonnet-4-5"),
            Some(SlashCommand::Model("claude-sonnet-4-5".into()))
        );
    }

    #[test]
    fn parse_slash_model_without_arg_yields_empty_string() {
        assert_eq!(
            parse_slash("/model"),
            Some(SlashCommand::Model(String::new()))
        );
    }

    #[test]
    fn parse_slash_config_key_value() {
        assert_eq!(
            parse_slash("/config model=gpt-4o"),
            Some(SlashCommand::Config {
                key: "model".into(),
                value: "gpt-4o".into(),
            })
        );
    }

    #[test]
    fn parse_slash_config_without_equals_is_unknown() {
        match parse_slash("/config not-kv") {
            Some(SlashCommand::Unknown(msg)) => assert!(msg.contains("key=value")),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_cost() {
        assert_eq!(
            parse_slash("/cost"),
            Some(SlashCommand::Cost { reset: false })
        );
        assert_eq!(
            parse_slash("/cost reset"),
            Some(SlashCommand::Cost { reset: true })
        );
        assert_eq!(
            parse_slash("/cost clear"),
            Some(SlashCommand::Cost { reset: true })
        );
        assert!(matches!(
            parse_slash("/cost bogus"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_unknown_command() {
        assert_eq!(
            parse_slash("/bogus"),
            Some(SlashCommand::Unknown("bogus".into()))
        );
    }

    #[test]
    fn parse_slash_handles_leading_trailing_whitespace() {
        assert_eq!(parse_slash("  /help  "), Some(SlashCommand::Help));
        assert_eq!(
            parse_slash("  /model  gpt-4o  "),
            Some(SlashCommand::Model("gpt-4o".into()))
        );
    }

    #[test]
    fn render_help_lists_commands() {
        let h = render_help();
        for needle in &[
            "/help",
            "/quit",
            "/clear",
            "/model",
            "/config",
            "/history",
            "/save",
            "/load",
            "/resume",
            "/sessions",
            "/rename",
        ] {
            assert!(h.contains(needle), "missing {needle} in help");
        }
    }

    #[test]
    fn parse_slash_resume_aliases_to_load() {
        // Bare /resume → Load("last")
        assert_eq!(
            parse_slash("/resume"),
            Some(SlashCommand::Load("last".into()))
        );
        // /resume last (case-insensitive) → Load("last")
        assert_eq!(
            parse_slash("/resume last"),
            Some(SlashCommand::Load("last".into()))
        );
        assert_eq!(
            parse_slash("/resume LAST"),
            Some(SlashCommand::Load("last".into()))
        );
        // /resume <name> → Load(name) (same handler path as /load)
        assert_eq!(
            parse_slash("/resume sess-abc123"),
            Some(SlashCommand::Load("sess-abc123".into()))
        );
        assert_eq!(
            parse_slash("/resume my-refactor"),
            Some(SlashCommand::Load("my-refactor".into()))
        );
    }

    #[test]
    fn parse_slash_save_load_sessions() {
        assert_eq!(parse_slash("/save"), Some(SlashCommand::Save));
        assert_eq!(parse_slash("/sessions"), Some(SlashCommand::Sessions));
        assert_eq!(
            parse_slash("/load sess-abc123"),
            Some(SlashCommand::Load("sess-abc123".into()))
        );
        assert_eq!(
            parse_slash("/load"),
            Some(SlashCommand::Load(String::new()))
        );
    }

    #[test]
    fn parse_slash_mcp_subcommands() {
        assert_eq!(parse_slash("/mcp"), Some(SlashCommand::Mcp));
        assert_eq!(
            parse_slash("/mcp add weather https://example.com/mcp"),
            Some(SlashCommand::McpAdd {
                name: "weather".into(),
                url: "https://example.com/mcp".into(),
                user: false,
                headers: vec![],
            })
        );
        assert_eq!(
            parse_slash("/mcp add --user weather https://example.com/mcp"),
            Some(SlashCommand::McpAdd {
                name: "weather".into(),
                url: "https://example.com/mcp".into(),
                user: true,
                headers: vec![],
            })
        );
        // --header "K: V" (quoted, space after colon) → one header pair.
        assert_eq!(
            parse_slash(
                "/mcp add fd https://mcp.financialdatasets.ai/api --header \"X-API-KEY: abc123\""
            ),
            Some(SlashCommand::McpAdd {
                name: "fd".into(),
                url: "https://mcp.financialdatasets.ai/api".into(),
                user: false,
                headers: vec![("X-API-KEY".into(), "abc123".into())],
            })
        );
        // Repeatable; -H alias; flags before positionals; ${VAR} preserved
        // verbatim (resolved later at connect time).
        assert_eq!(
            parse_slash(
                "/mcp add --user fd https://x.test/api -H \"X-API-KEY: ${FD_KEY}\" --header \"X-Trace: on\""
            ),
            Some(SlashCommand::McpAdd {
                name: "fd".into(),
                url: "https://x.test/api".into(),
                user: true,
                headers: vec![
                    ("X-API-KEY".into(), "${FD_KEY}".into()),
                    ("X-Trace".into(), "on".into()),
                ],
            })
        );
        // After a stdio (non-URL) command, --header is just a passed-through
        // arg, not one of our flags.
        assert_eq!(
            parse_slash("/mcp add foo some-cmd --header bar"),
            Some(SlashCommand::McpAddStdio {
                name: "foo".into(),
                command: "some-cmd".into(),
                args: vec!["--header".into(), "bar".into()],
                user: false,
            })
        );
        // After a URL, only --header is accepted — a bare positional is rejected.
        assert!(matches!(
            parse_slash("/mcp add fd https://x.test/api bogus"),
            Some(SlashCommand::Unknown(_))
        ));
        // Malformed --header (no colon) → Unknown.
        assert!(matches!(
            parse_slash("/mcp add fd https://x.test/api --header nocolon"),
            Some(SlashCommand::Unknown(_))
        ));
        // Empty header key → Unknown.
        assert!(matches!(
            parse_slash("/mcp add fd https://x.test/api --header \": value\""),
            Some(SlashCommand::Unknown(_))
        ));
        // --header with no following value → Unknown.
        assert!(matches!(
            parse_slash("/mcp add fd https://x.test/api --header"),
            Some(SlashCommand::Unknown(_))
        ));
        assert_eq!(
            parse_slash("/mcp remove weather"),
            Some(SlashCommand::McpRemove {
                name: "weather".into(),
                user: false,
            })
        );
        assert_eq!(
            parse_slash("/mcp rm --user weather"),
            Some(SlashCommand::McpRemove {
                name: "weather".into(),
                user: true,
            })
        );
        // Missing url → Unknown with usage hint.
        assert!(matches!(
            parse_slash("/mcp add weather"),
            Some(SlashCommand::Unknown(_))
        ));
        assert_eq!(
            parse_slash("/mcp reauth weather"),
            Some(SlashCommand::McpReauth {
                name: "weather".into(),
            })
        );
        assert_eq!(
            parse_slash("/mcp login weather"),
            Some(SlashCommand::McpReauth {
                name: "weather".into(),
            })
        );
        assert!(matches!(
            parse_slash("/mcp reauth"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_system_modes() {
        assert_eq!(
            parse_slash("/system"),
            Some(SlashCommand::System {
                mode: SystemPromptViewMode::Full,
            })
        );
        assert_eq!(
            parse_slash("/system stats"),
            Some(SlashCommand::System {
                mode: SystemPromptViewMode::Stats,
            })
        );
        assert_eq!(
            parse_slash("/system grep KMS"),
            Some(SlashCommand::System {
                mode: SystemPromptViewMode::Grep("KMS".into()),
            })
        );
        assert_eq!(
            parse_slash("/system grep multi word pattern"),
            Some(SlashCommand::System {
                mode: SystemPromptViewMode::Grep("multi word pattern".into()),
            })
        );
        // grep with no pattern → Unknown
        assert!(matches!(
            parse_slash("/system grep "),
            Some(SlashCommand::Unknown(_))
        ));
        // unknown subcommand → Unknown
        assert!(matches!(
            parse_slash("/system unknown"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn render_system_prompt_view_full_includes_header_and_body() {
        let s = "# Working directory\n/foo/bar\n\n# Memory\nlots of stuff";
        let out = render_system_prompt_view(s, &SystemPromptViewMode::Full);
        assert!(out.starts_with("=== SYSTEM PROMPT"));
        assert!(out.contains("Working directory"));
        assert!(out.contains("/foo/bar"));
    }

    #[test]
    fn render_system_prompt_view_stats_lists_sections() {
        let s = "# Working directory\nfoo\n\n# Memory\nbar baz\nqux";
        let out = render_system_prompt_view(s, &SystemPromptViewMode::Stats);
        assert!(out.contains("# Working directory"));
        assert!(out.contains("# Memory"));
        // Stats should NOT include the body content.
        assert!(!out.contains("bar baz"));
        assert!(!out.contains("foo"));
    }

    #[test]
    fn render_system_prompt_view_grep_filters_sections() {
        let s = "# Working directory\nfoo\n\n# Memory\nbar matched here\n\n# Other\nzzz";
        let out = render_system_prompt_view(s, &SystemPromptViewMode::Grep("matched".into()));
        assert!(out.contains("# Memory"));
        assert!(out.contains("bar matched here"));
        assert!(!out.contains("# Working directory"));
        assert!(!out.contains("# Other"));
        assert!(out.contains("1 section(s) matched"));
    }

    #[test]
    fn render_system_prompt_view_grep_case_insensitive() {
        let s = "# A\nMATCHME\n";
        let out = render_system_prompt_view(s, &SystemPromptViewMode::Grep("matchme".into()));
        assert!(out.contains("# A"));
    }

    #[test]
    fn render_system_prompt_view_grep_zero_hits() {
        let s = "# A\nbody\n";
        let out = render_system_prompt_view(s, &SystemPromptViewMode::Grep("zzz".into()));
        assert!(out.contains("no sections matched"));
    }

    #[test]
    fn parse_slash_research_subcommands() {
        // bare /research with no args → list
        assert_eq!(parse_slash("/research"), Some(SlashCommand::ResearchList));
        assert_eq!(
            parse_slash("/research list"),
            Some(SlashCommand::ResearchList)
        );

        // start with bare query
        assert_eq!(
            parse_slash("/research what is OBON"),
            Some(SlashCommand::ResearchStart {
                query: "what is OBON".into(),
                kms_target: None,
                min_iter: None,
                max_iter: None,
                score_threshold_pct: None,
                max_pages: None,
                budget_time_secs: None,
                max_notes: None,
                novelty_pct: None,
                append: false,
                dry_run: false,
                legacy: false,
                digest_model: None,
                language: None,
            })
        );

        // start with --kms flag
        assert_eq!(
            parse_slash("/research --kms japanese-festivals what is OBON"),
            Some(SlashCommand::ResearchStart {
                query: "what is OBON".into(),
                kms_target: Some("japanese-festivals".into()),
                min_iter: None,
                max_iter: None,
                score_threshold_pct: None,
                max_pages: None,
                budget_time_secs: None,
                max_notes: None,
                novelty_pct: None,
                append: false,
                dry_run: false,
                legacy: false,
                digest_model: None,
                language: None,
            })
        );

        // multiple flags + query
        assert_eq!(
            parse_slash(
                "/research --min-iter 3 --max-iter 10 --score-threshold 0.85 deep dive query"
            ),
            Some(SlashCommand::ResearchStart {
                query: "deep dive query".into(),
                kms_target: None,
                min_iter: Some(3),
                max_iter: Some(10),
                score_threshold_pct: Some(85),
                max_pages: None,
                budget_time_secs: None,
                max_notes: None,
                novelty_pct: None,
                append: false,
                dry_run: false,
                legacy: false,
                digest_model: None,
                language: None,
            })
        );

        // score-threshold accepts integer percent too
        assert_eq!(
            parse_slash("/research --score-threshold 75 query"),
            Some(SlashCommand::ResearchStart {
                query: "query".into(),
                kms_target: None,
                min_iter: None,
                max_iter: None,
                score_threshold_pct: Some(75),
                max_pages: None,
                budget_time_secs: None,
                max_notes: None,
                novelty_pct: None,
                append: false,
                dry_run: false,
                legacy: false,
                digest_model: None,
                language: None,
            })
        );

        // --budget-time uses duration parser
        assert_eq!(
            parse_slash("/research --budget-time 5m short query"),
            Some(SlashCommand::ResearchStart {
                query: "short query".into(),
                kms_target: None,
                min_iter: None,
                max_iter: None,
                score_threshold_pct: None,
                max_pages: None,
                budget_time_secs: Some(300),
                max_notes: None,
                novelty_pct: None,
                append: false,
                dry_run: false,
                legacy: false,
                digest_model: None,
                language: None,
            })
        );

        // An UNKNOWN flag still falls through into the query — that is
        // deliberate, so `/research --opinion of the user` researches
        // the phrase rather than erroring.
        match parse_slash("/research --opinion of the user") {
            Some(SlashCommand::ResearchStart { query, .. }) => {
                assert_eq!(query, "--opinion of the user");
            }
            other => panic!("unknown flag should fall through, got {other:?}"),
        }

        // A KNOWN flag with a bad value must NOT take that path. Pre-fix
        // it did: parsing stopped and the flag text was prepended to the
        // query, so `--max-notes 30` silently researched the string
        // "--max-notes 30 thai labour law" instead of setting 30 notes.
        for bad in [
            "/research --max-notes 0 thai labour law",
            "/research --max-notes abc thai labour law",
            "/research --novelty 500 thai labour law",
            "/research --novelty abc thai labour law",
            "/research --max-iter abc thai labour law",
            "/research --budget-time nope thai labour law",
        ] {
            match parse_slash(bad) {
                Some(SlashCommand::Unknown(msg)) => {
                    assert!(
                        msg.contains("invalid value"),
                        "{bad}: expected a usage error, got {msg}"
                    );
                }
                other => panic!("{bad}: expected Unknown, got {other:?}"),
            }
        }

        // --novelty takes EITHER a 0.0-1.0 fraction or a 0-100 percent,
        // so `5` is a valid 5% and must not be mistaken for out-of-range.
        for (arg, want) in [("0.35", 35u32), ("5", 5), ("100", 100), ("1", 100)] {
            match parse_slash(&format!("/research --novelty {arg} q")) {
                Some(SlashCommand::ResearchStart { novelty_pct, .. }) => {
                    assert_eq!(novelty_pct, Some(want), "--novelty {arg}");
                }
                other => panic!("--novelty {arg} rejected: {other:?}"),
            }
        }

        // The documented default (30) and the pipeline ceiling (50) must
        // both be reachable — the old 1..=20 gate made neither settable.
        for n in [1u32, 30, crate::research::plan::HARD_MAX_NOTES] {
            match parse_slash(&format!("/research --max-notes {n} q")) {
                Some(SlashCommand::ResearchStart { max_notes, .. }) => {
                    assert_eq!(max_notes, Some(n), "--max-notes {n} should be accepted");
                }
                other => panic!("--max-notes {n} rejected: {other:?}"),
            }
        }

        // status / show / cancel / wait
        assert_eq!(
            parse_slash("/research status research-abc123"),
            Some(SlashCommand::ResearchStatus {
                id: "research-abc123".into(),
            })
        );
        assert_eq!(
            parse_slash("/research show research-abc123"),
            Some(SlashCommand::ResearchShow {
                id: "research-abc123".into(),
            })
        );
        assert_eq!(
            parse_slash("/research cancel research-abc123"),
            Some(SlashCommand::ResearchCancel {
                id: "research-abc123".into(),
            })
        );
        assert_eq!(
            parse_slash("/research wait research-abc123"),
            Some(SlashCommand::ResearchWait {
                id: "research-abc123".into(),
            })
        );

        // empty subcommand args → Unknown with usage
        assert!(matches!(
            parse_slash("/research status"),
            Some(SlashCommand::Unknown(_))
        ));
        assert!(matches!(
            parse_slash("/research cancel"),
            Some(SlashCommand::Unknown(_))
        ));

        // empty query (only flags, no positional) → Unknown
        assert!(matches!(
            parse_slash("/research --kms foo"),
            Some(SlashCommand::Unknown(_))
        ));
        // refresh: one positional = slug in the attached KMS; two = kms + slug
        assert_eq!(
            parse_slash("/research refresh overtime-pay"),
            Some(SlashCommand::ResearchRefresh {
                kms: None,
                slugs: vec!["overtime-pay".into()],
                all: false,
                older_than_days: None,
                digest_model: None,
                language: None,
            })
        );
        assert_eq!(
            parse_slash("/research refresh labour --all --older-than 14d --lang en"),
            Some(SlashCommand::ResearchRefresh {
                kms: Some("labour".into()),
                slugs: vec![],
                all: true,
                older_than_days: Some(14),
                digest_model: None,
                language: Some("en".into()),
            })
        );

        // Unicode query (Thai) preserved
        if let Some(SlashCommand::ResearchStart { query, .. }) =
            parse_slash("/research ค้นหาข่าว OBON")
        {
            assert_eq!(query, "ค้นหาข่าว OBON");
        } else {
            panic!("expected ResearchStart");
        }
    }

    #[test]
    fn parse_slash_mcp_add_stdio() {
        // Single-binary command (no args).
        assert_eq!(
            parse_slash("/mcp add ldr ldr-mcp"),
            Some(SlashCommand::McpAddStdio {
                name: "ldr".into(),
                command: "ldr-mcp".into(),
                args: vec![],
                user: false,
            })
        );
        // Command + multi-arg (npx flow).
        assert_eq!(
            parse_slash("/mcp add gh-mcp npx -y @modelcontextprotocol/server-github"),
            Some(SlashCommand::McpAddStdio {
                name: "gh-mcp".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "@modelcontextprotocol/server-github".into(),],
                user: false,
            })
        );
        // --user flag composes with stdio routing.
        assert_eq!(
            parse_slash("/mcp add --user ldr ldr-mcp"),
            Some(SlashCommand::McpAddStdio {
                name: "ldr".into(),
                command: "ldr-mcp".into(),
                args: vec![],
                user: true,
            })
        );
        // URL still routes to HTTP variant — extra args after URL are
        // rejected (HTTP transport takes no positional args).
        assert!(matches!(
            parse_slash("/mcp add weather https://example.com/mcp extra-arg"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_rename() {
        assert_eq!(
            parse_slash("/rename my chat"),
            Some(SlashCommand::Rename("my chat".into()))
        );
        assert_eq!(
            parse_slash("/rename"),
            Some(SlashCommand::Rename(String::new()))
        );
    }

    #[test]
    fn parse_slash_sso_subcommands() {
        assert_eq!(
            parse_slash("/sso"),
            Some(SlashCommand::Sso {
                sub: SsoSubcommand::Status
            })
        );
        assert_eq!(
            parse_slash("/sso status"),
            Some(SlashCommand::Sso {
                sub: SsoSubcommand::Status
            })
        );
        assert_eq!(
            parse_slash("/sso login"),
            Some(SlashCommand::Sso {
                sub: SsoSubcommand::Login
            })
        );
        assert_eq!(
            parse_slash("/sso logout"),
            Some(SlashCommand::Sso {
                sub: SsoSubcommand::Logout
            })
        );
        assert!(matches!(
            parse_slash("/sso bogus"),
            Some(SlashCommand::Unknown(msg)) if msg.contains("unknown /sso subcommand")
        ));
    }

    #[test]
    fn parse_slash_models() {
        assert_eq!(parse_slash("/models"), Some(SlashCommand::Models));
        assert_eq!(
            parse_slash("/models refresh"),
            Some(SlashCommand::ModelsRefresh)
        );
    }

    #[test]
    fn parse_slash_models_set_context() {
        // Default scope is user.
        assert_eq!(
            parse_slash("/models set-context anthropic/claude-sonnet-4-6 200000"),
            Some(SlashCommand::ModelsSetContext {
                key: "anthropic/claude-sonnet-4-6".into(),
                size: 200_000,
                project: false,
            })
        );
        // --project flag scopes to project.
        assert_eq!(
            parse_slash("/models set-context --project openai/gpt-4o 128000"),
            Some(SlashCommand::ModelsSetContext {
                key: "openai/gpt-4o".into(),
                size: 128_000,
                project: true,
            })
        );
        // Suffix shorthand: "128k", "1m".
        assert_eq!(
            parse_slash("/models set-context anthropic/claude-sonnet-4-6 200k"),
            Some(SlashCommand::ModelsSetContext {
                key: "anthropic/claude-sonnet-4-6".into(),
                size: 200_000,
                project: false,
            })
        );
        assert_eq!(
            parse_slash("/models set-context anthropic/claude-opus-4-7-1m 1m"),
            Some(SlashCommand::ModelsSetContext {
                key: "anthropic/claude-opus-4-7-1m".into(),
                size: 1_000_000,
                project: false,
            })
        );
        // Unset.
        assert_eq!(
            parse_slash("/models unset-context anthropic/claude-sonnet-4-6"),
            Some(SlashCommand::ModelsUnsetContext {
                key: "anthropic/claude-sonnet-4-6".into(),
                project: false,
            })
        );
        assert_eq!(
            parse_slash("/models unset-context --project openai/gpt-4o"),
            Some(SlashCommand::ModelsUnsetContext {
                key: "openai/gpt-4o".into(),
                project: true,
            })
        );
        // Bad usage → Unknown with hint.
        assert!(matches!(
            parse_slash("/models set-context"),
            Some(SlashCommand::Unknown(msg)) if msg.contains("usage:")
        ));
        assert!(matches!(
            parse_slash("/models set-context openai/gpt-4o not-a-number"),
            Some(SlashCommand::Unknown(msg)) if msg.contains("invalid size")
        ));
        assert!(matches!(
            parse_slash("/models foo"),
            Some(SlashCommand::Unknown(msg)) if msg.contains("unknown /models subcommand")
        ));
    }

    #[test]
    fn parse_slash_provider() {
        assert_eq!(
            parse_slash("/provider"),
            Some(SlashCommand::Provider(String::new()))
        );
        assert_eq!(
            parse_slash("/provider gemini"),
            Some(SlashCommand::Provider("gemini".into()))
        );
    }

    #[test]
    fn parse_slash_providers() {
        assert_eq!(parse_slash("/providers"), Some(SlashCommand::Providers));
    }

    #[test]
    fn parse_slash_mcp() {
        assert_eq!(parse_slash("/mcp"), Some(SlashCommand::Mcp));
    }

    #[test]
    fn parse_slash_new_commands() {
        assert_eq!(parse_slash("/tasks"), Some(SlashCommand::Tasks));
        assert_eq!(
            parse_slash("/todo"),
            Some(SlashCommand::Todo { clear: false })
        );
        assert_eq!(
            parse_slash("/todo clear"),
            Some(SlashCommand::Todo { clear: true })
        );
        assert!(matches!(
            parse_slash("/todo nuke"),
            Some(SlashCommand::Unknown(_))
        ));
        assert_eq!(parse_slash("/context"), Some(SlashCommand::Context));
        assert_eq!(parse_slash("/version"), Some(SlashCommand::Version));
        assert_eq!(parse_slash("/v"), Some(SlashCommand::Version));
        assert_eq!(parse_slash("/cwd"), Some(SlashCommand::Cwd));
        assert_eq!(parse_slash("/pwd"), Some(SlashCommand::Cwd));
        assert_eq!(
            parse_slash("/thinking 10000"),
            Some(SlashCommand::Thinking("10000".into()))
        );
        assert_eq!(
            parse_slash("/thinking"),
            Some(SlashCommand::Thinking(String::new()))
        );
    }

    #[test]
    fn parse_slash_skill_marketplace() {
        assert_eq!(
            parse_slash("/skill marketplace"),
            Some(SlashCommand::SkillMarketplace { refresh: false })
        );
        assert_eq!(
            parse_slash("/skill marketplace --refresh"),
            Some(SlashCommand::SkillMarketplace { refresh: true })
        );
        assert_eq!(
            parse_slash("/skill search playwright"),
            Some(SlashCommand::SkillSearch("playwright".into()))
        );
        assert!(matches!(
            parse_slash("/skill search"),
            Some(SlashCommand::Unknown(msg)) if msg.contains("usage: /skill search")
        ));
        assert_eq!(
            parse_slash("/skill info skill-creator"),
            Some(SlashCommand::SkillInfo("skill-creator".into()))
        );
        assert!(matches!(
            parse_slash("/skill info"),
            Some(SlashCommand::Unknown(msg)) if msg.contains("usage: /skill info")
        ));
    }

    #[test]
    fn parse_slash_skill_install_bare_name() {
        // Bare name (no URL): parser still emits SkillInstall — the
        // executor decides if it's a marketplace lookup.
        assert_eq!(
            parse_slash("/skill install skill-creator"),
            Some(SlashCommand::SkillInstall {
                git_url: "skill-creator".into(),
                name: None,
                project: true,
            })
        );
        // URL form still works.
        assert_eq!(
            parse_slash("/skill install https://github.com/x/y.git"),
            Some(SlashCommand::SkillInstall {
                git_url: "https://github.com/x/y.git".into(),
                name: None,
                project: true,
            })
        );
        // --user flag.
        assert_eq!(
            parse_slash("/skill install --user skill-creator"),
            Some(SlashCommand::SkillInstall {
                git_url: "skill-creator".into(),
                name: None,
                project: false,
            })
        );
    }

    #[test]
    fn parse_slash_skill_update() {
        assert_eq!(
            parse_slash("/skill update thai-text-image"),
            Some(SlashCommand::SkillUpdate {
                name: "thai-text-image".into(),
                project: true,
            })
        );
        assert_eq!(
            parse_slash("/skill update --user thai-text-image"),
            Some(SlashCommand::SkillUpdate {
                name: "thai-text-image".into(),
                project: false,
            })
        );
        assert!(matches!(
            parse_slash("/skill update"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_mcp_marketplace() {
        assert_eq!(
            parse_slash("/mcp marketplace"),
            Some(SlashCommand::McpMarketplace { refresh: false })
        );
        assert_eq!(
            parse_slash("/mcp marketplace --refresh"),
            Some(SlashCommand::McpMarketplace { refresh: true })
        );
        assert_eq!(
            parse_slash("/mcp search weather"),
            Some(SlashCommand::McpSearch("weather".into()))
        );
        assert_eq!(
            parse_slash("/mcp info weather-mcp"),
            Some(SlashCommand::McpInfo("weather-mcp".into()))
        );
        assert_eq!(
            parse_slash("/mcp install weather-mcp"),
            Some(SlashCommand::McpInstall {
                name: "weather-mcp".into(),
                user: false,
            })
        );
        assert_eq!(
            parse_slash("/mcp install --user weather-mcp"),
            Some(SlashCommand::McpInstall {
                name: "weather-mcp".into(),
                user: true,
            })
        );
    }

    #[test]
    fn parse_slash_plugin_marketplace() {
        assert_eq!(
            parse_slash("/plugin marketplace"),
            Some(SlashCommand::PluginMarketplace { refresh: false })
        );
        assert_eq!(
            parse_slash("/plugin search code-review"),
            Some(SlashCommand::PluginSearch("code-review".into()))
        );
        assert_eq!(
            parse_slash("/plugin info code-review"),
            Some(SlashCommand::PluginInfo("code-review".into()))
        );
        // /plugin show <name> still works for installed-plugin detail
        assert_eq!(
            parse_slash("/plugin show code-review"),
            Some(SlashCommand::PluginShow {
                name: "code-review".into()
            })
        );
        // M6.16.1 BUG L2: /plugin gc parses with no args.
        assert_eq!(parse_slash("/plugin gc"), Some(SlashCommand::PluginGc));
    }

    #[test]
    fn looks_like_url_classification() {
        assert!(looks_like_url("https://x.com/r.git"));
        assert!(looks_like_url("http://x.com/r.git"));
        assert!(looks_like_url("git@github.com:x/y.git"));
        assert!(looks_like_url("/local/path"));
        assert!(looks_like_url("./relative"));
        assert!(looks_like_url("../up"));
        assert!(looks_like_url("https://x.com/r.git#main:skills/foo"));
        assert!(looks_like_url("https://example.com/pack.zip"));
        // Marketplace slug (NOT a URL).
        assert!(!looks_like_url("skill-creator"));
        assert!(!looks_like_url("frontend-design"));
        assert!(!looks_like_url("webapp-testing"));
    }

    /// dev-plan/64 P5.8: the slash popup offers these by name, so
    /// every one of them has to be a subcommand the parser actually
    /// has. A catalogue entry for a subcommand that does not exist is
    /// a menu item that fails when it is picked.
    ///
    /// Each is tried at more than one arity, because they do not share
    /// one — `list` takes nothing, `show` takes an id, `restore` takes
    /// a base and maybe a page — and the claim being tested is only
    /// that the *word* is recognised, not that any particular usage is.
    #[test]
    fn every_catalogued_subcommand_parses() {
        let subs: Vec<&str> = built_in_commands()
            .iter()
            .map(|c| c.name)
            .filter(|n| n.contains(' '))
            .collect();
        assert!(
            subs.len() > 20,
            "the catalogue lost its subcommands: {subs:?}"
        );
        for name in subs {
            let (head, sub) = name.split_once(' ').expect("filtered on a space");
            let arities = [
                sub.to_string(),
                format!("{sub} nb"),
                format!("{sub} nb page"),
            ];
            match head {
                "kms" => {
                    let recognised = arities.iter().any(|a| {
                        !matches!(
                            parse_kms_subcommand(a),
                            SlashCommand::Unknown(ref m) if m.starts_with("unknown kms subcommand")
                        )
                    });
                    assert!(
                        recognised,
                        "/{name} is in the popup but the parser has no `{sub}`"
                    );
                }
                "research" => {
                    // An unrecognised research subcommand falls through
                    // into the query, so `Unknown` is not the tell —
                    // `ResearchStart` is. A popup entry that quietly
                    // researches the word "refresh" is the bug here.
                    let recognised = arities.iter().any(|a| {
                        !matches!(
                            parse_research_subcommand(a),
                            SlashCommand::ResearchStart { .. }
                        )
                    });
                    assert!(
                        recognised,
                        "/{name} is in the popup but falls through into a query at every arity"
                    );
                }
                other => panic!("catalogue has an unexpected multi-word head: {other}"),
            }
        }
    }

    #[test]
    fn parse_slash_kms() {
        assert_eq!(parse_slash("/kms"), Some(SlashCommand::Kms));
        assert_eq!(parse_slash("/kms list"), Some(SlashCommand::Kms));
        // Default scope is project — `./.thclaws/kms/<name>`.
        assert_eq!(
            parse_slash("/kms new default"),
            Some(SlashCommand::KmsNew {
                name: "default".into(),
                project: true,
            })
        );
        // --user opts out into `~/.config/thclaws/kms/<name>`.
        assert_eq!(
            parse_slash("/kms new --user notes"),
            Some(SlashCommand::KmsNew {
                name: "notes".into(),
                project: false,
            })
        );
        // --project is still accepted as a no-op back-compat alias.
        assert_eq!(
            parse_slash("/kms new --project notes"),
            Some(SlashCommand::KmsNew {
                name: "notes".into(),
                project: true,
            })
        );
        assert_eq!(
            parse_slash("/kms use notes"),
            Some(SlashCommand::KmsUse("notes".into()))
        );
        assert_eq!(
            parse_slash("/kms retention self_learn 90"),
            Some(SlashCommand::KmsRetention {
                name: "self_learn".into(),
                set: Some("90".into()),
            })
        );
        assert_eq!(
            parse_slash("/kms retention self_learn"),
            Some(SlashCommand::KmsRetention {
                name: "self_learn".into(),
                set: None,
            })
        );
        assert_eq!(
            parse_slash("/kms forget บริษัทฟ้าใส --yes"),
            Some(SlashCommand::KmsForget("บริษัทฟ้าใส --yes".into()))
        );
        assert_eq!(
            parse_slash("/kms off notes"),
            Some(SlashCommand::KmsOff("notes".into()))
        );
        assert_eq!(
            parse_slash("/kms show notes"),
            Some(SlashCommand::KmsShow("notes".into()))
        );
        assert_eq!(
            parse_slash("/kms ingest notes ./README.md"),
            Some(SlashCommand::KmsIngest {
                name: "notes".into(),
                file: "./README.md".into(),
                alias: None,
                force: false,
            })
        );
        assert_eq!(
            parse_slash("/kms ingest notes ./doc.md as intro --force"),
            Some(SlashCommand::KmsIngest {
                name: "notes".into(),
                file: "./doc.md".into(),
                alias: Some("intro".into()),
                force: true,
            })
        );
        // `add` alias mirrors `ingest`.
        assert_eq!(
            parse_slash("/kms add notes ./file.txt"),
            Some(SlashCommand::KmsIngest {
                name: "notes".into(),
                file: "./file.txt".into(),
                alias: None,
                force: false,
            })
        );
        // Missing args → Unknown with usage hint.
        assert!(matches!(
            parse_slash("/kms ingest notes"),
            Some(SlashCommand::Unknown(_))
        ));
        // Missing name → Unknown with usage hint.
        assert!(matches!(
            parse_slash("/kms new"),
            Some(SlashCommand::Unknown(_))
        ));
        assert!(matches!(
            parse_slash("/kms use"),
            Some(SlashCommand::Unknown(_))
        ));

        // M6.28: `$` source = current chat session → KmsIngestSession
        assert_eq!(
            parse_slash("/kms ingest mynotes $"),
            Some(SlashCommand::KmsIngestSession {
                name: "mynotes".into(),
                alias: None,
                force: false,
            })
        );
        // With `as <alias>` and `--force` flags.
        assert_eq!(
            parse_slash("/kms ingest mynotes $ as my-thread --force"),
            Some(SlashCommand::KmsIngestSession {
                name: "mynotes".into(),
                alias: Some("my-thread".into()),
                force: true,
            })
        );
    }

    #[test]
    fn parse_slash_kms_dump_captures_text() {
        // The text after the KMS name is the dump body. Whitespace is
        // trimmed but internal multi-word content is preserved verbatim.
        match parse_slash("/kms dump notes Big meeting today. Decisions: ship X by Friday.") {
            Some(SlashCommand::KmsDump { name, text }) => {
                assert_eq!(name, "notes");
                assert_eq!(text, "Big meeting today. Decisions: ship X by Friday.");
            }
            other => panic!("expected KmsDump, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_kms_capture_alias() {
        // `capture` is an alias for `dump`.
        assert!(matches!(
            parse_slash("/kms capture notes anything"),
            Some(SlashCommand::KmsDump { .. })
        ));
    }

    #[test]
    fn parse_slash_kms_dump_rejects_missing_text() {
        assert!(matches!(
            parse_slash("/kms dump notes"),
            Some(SlashCommand::Unknown(_))
        ));
        assert!(matches!(
            parse_slash("/kms dump notes   "),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_kms_dump_rejects_missing_name() {
        assert!(matches!(
            parse_slash("/kms dump"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn build_kms_dump_prompt_embeds_name_and_text() {
        let p = build_kms_dump_prompt(
            "notes",
            "Decision: defer Redis migration. Tom raised cost concerns.",
        );
        assert!(p.contains("notes"));
        assert!(p.contains("Decision: defer Redis migration"));
        assert!(p.contains("Tom raised cost concerns"));
        // The routing categories are present so the agent has the contract.
        assert!(p.contains("append-to-existing"));
        assert!(p.contains("create-new-page"));
        assert!(p.contains("defer"));
        // The announce-then-execute pattern is loaded.
        assert!(p.contains("Announce-then-execute") || p.contains("BEFORE making any tool calls"));
        // Hard rules.
        assert!(p.contains("Don't invent"));
        assert!(p.contains("KmsDelete"));
    }

    // ─── /kms challenge ───────────────────────────────────────────────────

    #[test]
    fn parse_slash_kms_challenge_captures_idea() {
        match parse_slash("/kms challenge notes I should build feature X next sprint") {
            Some(SlashCommand::KmsChallenge { name, idea }) => {
                assert_eq!(name, "notes");
                assert_eq!(idea, "I should build feature X next sprint");
            }
            other => panic!("expected KmsChallenge, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_kms_redteam_alias() {
        assert!(matches!(
            parse_slash("/kms redteam notes anything"),
            Some(SlashCommand::KmsChallenge { .. })
        ));
    }

    #[test]
    fn parse_slash_kms_challenge_rejects_missing_idea() {
        assert!(matches!(
            parse_slash("/kms challenge notes"),
            Some(SlashCommand::Unknown(_))
        ));
        assert!(matches!(
            parse_slash("/kms challenge notes   "),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_kms_challenge_rejects_missing_name() {
        assert!(matches!(
            parse_slash("/kms challenge"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn build_kms_challenge_prompt_embeds_position_and_search_steps() {
        let p = build_kms_challenge_prompt("notes", "I should ship feature X this week");
        assert!(p.contains("notes"));
        assert!(p.contains("I should ship feature X this week"));
        // Structured analysis sections.
        assert!(p.contains("Counter-evidence from your vault"));
        assert!(p.contains("Blind spots"));
        assert!(p.contains("Verdict"));
        // Hard rules — the agent must push back.
        assert!(p.contains("Don't be agreeable"));
        // Read-only contract.
        assert!(p.contains("read-only") || p.contains("Don't write to the vault"));
    }

    // ─── /kms reconcile ───────────────────────────────────────────────────

    #[test]
    fn parse_slash_kms_html_basic() {
        match parse_slash("/kms html llm-wiki") {
            Some(SlashCommand::KmsHtml { name, output_dir }) => {
                assert_eq!(name, "llm-wiki");
                assert!(output_dir.is_none());
            }
            other => panic!("expected KmsHtml, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_kms_html_with_output_dir() {
        match parse_slash("/kms html llm-wiki ./out") {
            Some(SlashCommand::KmsHtml { name, output_dir }) => {
                assert_eq!(name, "llm-wiki");
                assert_eq!(output_dir, Some("./out".into()));
            }
            other => panic!("expected KmsHtml with output_dir, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_kms_export_okf() {
        match parse_slash("/kms export-okf notes") {
            Some(SlashCommand::KmsExportOkf { name, output_dir }) => {
                assert_eq!(name, "notes");
                assert!(output_dir.is_none());
            }
            other => panic!("expected KmsExportOkf, got {other:?}"),
        }
        match parse_slash("/kms export-okf notes ./bundle") {
            Some(SlashCommand::KmsExportOkf { name, output_dir }) => {
                assert_eq!(name, "notes");
                assert_eq!(output_dir, Some("./bundle".into()));
            }
            other => panic!("expected KmsExportOkf with dir, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_kms_import_okf() {
        match parse_slash("/kms import-okf ./bundle notes") {
            Some(SlashCommand::KmsImportOkf {
                bundle,
                name,
                scope,
            }) => {
                assert_eq!(bundle, "./bundle");
                assert_eq!(name, "notes");
                assert_eq!(scope, crate::kms::KmsScope::User);
            }
            other => panic!("expected KmsImportOkf, got {other:?}"),
        }
        match parse_slash("/kms import-okf ./bundle notes --project") {
            Some(SlashCommand::KmsImportOkf { scope, .. }) => {
                assert_eq!(scope, crate::kms::KmsScope::Project);
            }
            other => panic!("expected KmsImportOkf project, got {other:?}"),
        }
        // Missing the name positional → usage error.
        assert!(matches!(
            parse_slash("/kms import-okf ./bundle"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn build_kms_html_prompt_substitutes_placeholders() {
        let p = build_kms_html_prompt("llm-wiki", "/Users/x/site");
        assert!(p.contains("llm-wiki"));
        assert!(p.contains("/Users/x/site"));
        assert!(!p.contains("{kms_name}"));
        assert!(!p.contains("{output_dir}"));
        // Workflow phase markers must be present so the prompt
        // actually drives the explore-design-assemble flow.
        assert!(p.contains("Phase 1: Explore"));
        assert!(p.contains("Phase 2: Design"));
        assert!(p.contains("Phase 3:"));
    }

    #[test]
    fn parse_slash_kms_reconcile_basic() {
        match parse_slash("/kms reconcile notes") {
            Some(SlashCommand::KmsReconcile { name, focus, apply }) => {
                assert_eq!(name, "notes");
                assert!(focus.is_none());
                assert!(!apply); // dry-run by default
            }
            other => panic!("expected KmsReconcile, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_kms_reconcile_with_focus() {
        match parse_slash("/kms reconcile notes auth") {
            Some(SlashCommand::KmsReconcile { name, focus, apply }) => {
                assert_eq!(name, "notes");
                assert_eq!(focus, Some("auth".into()));
                assert!(!apply);
            }
            other => panic!("expected KmsReconcile with focus, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_kms_reconcile_apply_flag() {
        match parse_slash("/kms reconcile notes --apply") {
            Some(SlashCommand::KmsReconcile { name, apply, .. }) => {
                assert_eq!(name, "notes");
                assert!(apply);
            }
            other => panic!("expected KmsReconcile --apply, got {other:?}"),
        }
        // Order-insensitive: --apply before name should also work.
        assert!(matches!(
            parse_slash("/kms reconcile --apply notes"),
            Some(SlashCommand::KmsReconcile { apply: true, .. })
        ));
    }

    #[test]
    fn parse_slash_kms_resolve_alias() {
        assert!(matches!(
            parse_slash("/kms resolve notes"),
            Some(SlashCommand::KmsReconcile { .. })
        ));
    }

    #[test]
    fn parse_slash_kms_maintain_basic() {
        match parse_slash("/kms maintain notes") {
            Some(SlashCommand::KmsMaintain { name, apply }) => {
                assert_eq!(name, "notes");
                assert!(!apply); // dry-run by default
            }
            other => panic!("expected KmsMaintain, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_kms_maintain_apply_and_alias() {
        assert!(matches!(
            parse_slash("/kms maintain notes --apply"),
            Some(SlashCommand::KmsMaintain { apply: true, .. })
        ));
        // order-insensitive
        assert!(matches!(
            parse_slash("/kms maintain --apply notes"),
            Some(SlashCommand::KmsMaintain { apply: true, .. })
        ));
        // `tidy` alias
        assert!(matches!(
            parse_slash("/kms tidy notes"),
            Some(SlashCommand::KmsMaintain { apply: false, .. })
        ));
    }

    #[test]
    fn parse_slash_kms_maintain_rejects_missing_name_and_bad_flag() {
        assert!(matches!(
            parse_slash("/kms maintain"),
            Some(SlashCommand::Unknown(_))
        ));
        assert!(matches!(
            parse_slash("/kms maintain notes --bogus"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_kms_reconcile_rejects_unknown_flag() {
        assert!(matches!(
            parse_slash("/kms reconcile notes --bogus"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_kms_reconcile_rejects_missing_name() {
        assert!(matches!(
            parse_slash("/kms reconcile"),
            Some(SlashCommand::Unknown(_))
        ));
        assert!(matches!(
            parse_slash("/kms reconcile --apply"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    // ─── /schedule preset ─────────────────────────────────────────────────

    #[test]
    fn parse_slash_schedule_preset_bare_lists() {
        assert!(matches!(
            parse_slash("/schedule preset"),
            Some(SlashCommand::SchedulePresetList)
        ));
        assert!(matches!(
            parse_slash("/schedule preset list"),
            Some(SlashCommand::SchedulePresetList)
        ));
        assert!(matches!(
            parse_slash("/schedule presets ls"),
            Some(SlashCommand::SchedulePresetList)
        ));
    }

    #[test]
    fn parse_slash_schedule_preset_add_basic() {
        match parse_slash("/schedule preset add nightly-close --kms notes") {
            Some(SlashCommand::SchedulePresetAdd {
                preset_id,
                kms,
                cwd,
            }) => {
                assert_eq!(preset_id, "nightly-close");
                assert_eq!(kms, "notes");
                assert!(cwd.is_none());
            }
            other => panic!("expected SchedulePresetAdd, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_schedule_preset_add_with_cwd() {
        match parse_slash("/schedule preset add nightly-close --kms notes --cwd /tmp/foo") {
            Some(SlashCommand::SchedulePresetAdd {
                preset_id,
                kms,
                cwd,
            }) => {
                assert_eq!(preset_id, "nightly-close");
                assert_eq!(kms, "notes");
                assert_eq!(cwd, Some(std::path::PathBuf::from("/tmp/foo")));
            }
            other => panic!("expected SchedulePresetAdd with cwd, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_schedule_preset_add_rejects_missing_kms() {
        assert!(matches!(
            parse_slash("/schedule preset add nightly-close"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn parse_slash_schedule_preset_add_rejects_missing_id() {
        assert!(matches!(
            parse_slash("/schedule preset add --kms notes"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    /// M6.28: build_kms_ingest_session_prompt produces a non-empty
    /// prompt referencing the KMS name + page + KmsWrite tool, with a
    /// provenance hint that varies by alias source.
    #[test]
    fn build_kms_ingest_session_prompt_mentions_kms_and_tool() {
        let p = build_kms_ingest_session_prompt(
            "mynotes",
            "session-page-slug",
            KmsIngestSessionAliasSource::SessionId,
            false,
        );
        assert!(p.contains("mynotes"));
        assert!(p.contains("KmsWrite"));
        assert!(p.contains("session-page-slug"));
        assert!(p.contains("session id"));

        let p_user = build_kms_ingest_session_prompt(
            "mynotes",
            "my-topic",
            KmsIngestSessionAliasSource::UserSupplied,
            true,
        );
        assert!(p_user.contains("my-topic"));
        assert!(p_user.contains("user-supplied"));
        // Force hint changes when --force is set.
        assert!(p_user.contains("--force"));

        let p_title = build_kms_ingest_session_prompt(
            "mynotes",
            "memory-overhaul",
            KmsIngestSessionAliasSource::SessionTitle,
            false,
        );
        assert!(p_title.contains("memory-overhaul"));
        assert!(p_title.contains("session title"));
    }

    // ─── M6.29: /loop + /goal parser tests ──────────────────────────

    #[test]
    fn parse_slash_loop_status() {
        assert_eq!(parse_slash("/loop"), Some(SlashCommand::LoopStatus));
        assert_eq!(parse_slash("/loop status"), Some(SlashCommand::LoopStatus));
    }

    #[test]
    fn parse_slash_loop_stop() {
        assert_eq!(parse_slash("/loop stop"), Some(SlashCommand::LoopStop));
        assert_eq!(parse_slash("/loop cancel"), Some(SlashCommand::LoopStop));
    }

    #[test]
    fn parse_slash_loop_with_interval() {
        assert_eq!(
            parse_slash("/loop 30s /goal continue"),
            Some(SlashCommand::Loop {
                interval_secs: Some(30),
                body: "/goal continue".into(),
            })
        );
        assert_eq!(
            parse_slash("/loop 5m do this thing"),
            Some(SlashCommand::Loop {
                interval_secs: Some(300),
                body: "do this thing".into(),
            })
        );
        assert_eq!(
            parse_slash("/loop 2h /kms ingest mynotes $"),
            Some(SlashCommand::Loop {
                interval_secs: Some(7200),
                body: "/kms ingest mynotes $".into(),
            })
        );
    }

    #[test]
    fn parse_slash_loop_self_paced() {
        // No interval token → self-paced; whole input is the body.
        assert_eq!(
            parse_slash("/loop /goal continue"),
            Some(SlashCommand::Loop {
                interval_secs: None,
                body: "/goal continue".into(),
            })
        );
    }

    #[test]
    fn parse_duration_secs_units() {
        assert_eq!(parse_duration_secs("30s"), Some(30));
        assert_eq!(parse_duration_secs("5m"), Some(300));
        assert_eq!(parse_duration_secs("2h"), Some(7200));
        assert_eq!(parse_duration_secs("1d"), Some(86400));
        assert_eq!(parse_duration_secs("nonsense"), None);
        assert_eq!(parse_duration_secs(""), None);
    }

    #[test]
    fn parse_slash_goal_lifecycle() {
        assert_eq!(parse_slash("/goal"), Some(SlashCommand::GoalStatus));
        assert_eq!(parse_slash("/goal status"), Some(SlashCommand::GoalStatus));
        assert_eq!(parse_slash("/goal show"), Some(SlashCommand::GoalShow));
        assert_eq!(
            parse_slash("/goal continue"),
            Some(SlashCommand::GoalContinue)
        );
        assert_eq!(
            parse_slash("/goal complete done audited"),
            Some(SlashCommand::GoalComplete {
                reason: Some("done audited".into())
            })
        );
        assert_eq!(
            parse_slash("/goal abandon need API key"),
            Some(SlashCommand::GoalAbandon {
                reason: Some("need API key".into())
            })
        );
    }

    #[test]
    fn parse_slash_goal_start_with_budgets() {
        assert_eq!(
            parse_slash(
                "/goal start \"ship the auth refactor\" --budget-tokens 200000 --budget-time 30m"
            ),
            Some(SlashCommand::GoalStart {
                objective: "ship the auth refactor".into(),
                budget_tokens: Some(200_000),
                budget_time_secs: Some(1800),
                auto_continue: false,
                require_paths: vec![],
            })
        );
        // Without quotes — objective is words up to first --flag.
        assert_eq!(
            parse_slash("/goal start build a REST API --budget-tokens 50000"),
            Some(SlashCommand::GoalStart {
                objective: "build a REST API".into(),
                budget_tokens: Some(50_000),
                budget_time_secs: None,
                auto_continue: false,
                require_paths: vec![],
            })
        );
    }

    #[test]
    fn parse_slash_goal_start_with_auto_flag() {
        // Phase D1: --auto flips auto_continue so the worker queues the
        // next /goal continue automatically after each finishing turn.
        assert_eq!(
            parse_slash("/goal start \"refactor X\" --auto --budget-tokens 10000"),
            Some(SlashCommand::GoalStart {
                objective: "refactor X".into(),
                budget_tokens: Some(10_000),
                budget_time_secs: None,
                auto_continue: true,
                require_paths: vec![],
            })
        );
        // --auto-continue alias.
        assert_eq!(
            parse_slash("/goal start \"refactor X\" --auto-continue"),
            Some(SlashCommand::GoalStart {
                objective: "refactor X".into(),
                budget_tokens: None,
                budget_time_secs: None,
                auto_continue: true,
                require_paths: vec![],
            })
        );
    }

    #[test]
    fn parse_slash_goal_start_with_require_paths() {
        // --require (repeatable) collects artifacts the engine will verify
        // on disk before MarkGoalComplete is accepted.
        assert_eq!(
            parse_slash(
                "/goal start \"build feature\" --auto --require .thclaws/gui-shell/.audit-pass --require dist/index.html"
            ),
            Some(SlashCommand::GoalStart {
                objective: "build feature".into(),
                budget_tokens: None,
                budget_time_secs: None,
                auto_continue: true,
                require_paths: vec![
                    ".thclaws/gui-shell/.audit-pass".into(),
                    "dist/index.html".into(),
                ],
            })
        );
    }

    #[test]
    fn parse_slash_goal_start_missing_objective_errors() {
        match parse_slash("/goal start") {
            Some(SlashCommand::Unknown(_)) => {}
            other => panic!("expected Unknown, got {other:?}"),
        }
        match parse_slash("/goal start --budget-tokens 100") {
            Some(SlashCommand::Unknown(_)) => {}
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_schedule_basics() {
        // Bare /schedule and explicit list both → Schedule.
        assert_eq!(parse_slash("/schedule"), Some(SlashCommand::Schedule));
        assert_eq!(parse_slash("/schedule list"), Some(SlashCommand::Schedule));
        assert_eq!(parse_slash("/schedule ls"), Some(SlashCommand::Schedule));
        // The /sched alias.
        assert_eq!(parse_slash("/sched"), Some(SlashCommand::Schedule));
        assert_eq!(parse_slash("/sched list"), Some(SlashCommand::Schedule));
    }

    #[test]
    fn parse_slash_schedule_show_run() {
        assert_eq!(
            parse_slash("/schedule show morning-brief"),
            Some(SlashCommand::ScheduleShow("morning-brief".into())),
        );
        assert_eq!(
            parse_slash("/schedule run morning-brief"),
            Some(SlashCommand::ScheduleRun("morning-brief".into())),
        );
    }

    #[test]
    fn parse_slash_schedule_status() {
        assert_eq!(
            parse_slash("/schedule status"),
            Some(SlashCommand::ScheduleStatus),
        );
    }

    #[test]
    fn parse_slash_schedule_pause_resume() {
        assert_eq!(
            parse_slash("/schedule pause foo"),
            Some(SlashCommand::SchedulePause("foo".into())),
        );
        assert_eq!(
            parse_slash("/schedule resume foo"),
            Some(SlashCommand::ScheduleResume("foo".into())),
        );
    }

    #[test]
    fn parse_slash_schedule_rm_aliases() {
        // rm / remove / delete all map to ScheduleRm.
        assert_eq!(
            parse_slash("/schedule rm foo"),
            Some(SlashCommand::ScheduleRm("foo".into())),
        );
        assert_eq!(
            parse_slash("/schedule remove foo"),
            Some(SlashCommand::ScheduleRm("foo".into())),
        );
        assert_eq!(
            parse_slash("/schedule delete foo"),
            Some(SlashCommand::ScheduleRm("foo".into())),
        );
    }

    #[test]
    fn parse_slash_schedule_missing_id_errors() {
        for input in [
            "/schedule show",
            "/schedule run",
            "/schedule pause",
            "/schedule resume",
            "/schedule rm",
        ] {
            match parse_slash(input) {
                Some(SlashCommand::Unknown(_)) => {}
                other => panic!("expected Unknown for '{input}', got {other:?}"),
            }
        }
    }

    /// `/schedule add` returns the ScheduleAdd variant — the GUI Chat
    /// dispatch turns it into an open-modal event; the REPL handler
    /// prints help text. Aliases `new` / `create` map to the same.
    #[test]
    fn parse_slash_schedule_add_returns_variant() {
        assert_eq!(
            parse_slash("/schedule add"),
            Some(SlashCommand::ScheduleAdd)
        );
        assert_eq!(
            parse_slash("/schedule new"),
            Some(SlashCommand::ScheduleAdd)
        );
        assert_eq!(
            parse_slash("/schedule create"),
            Some(SlashCommand::ScheduleAdd),
        );
        // Trailing junk is ignored (the modal builds its own form);
        // /sched alias also routes here.
        assert_eq!(
            parse_slash("/schedule add foo --cron \"* * * * *\""),
            Some(SlashCommand::ScheduleAdd),
        );
        assert_eq!(parse_slash("/sched add"), Some(SlashCommand::ScheduleAdd));
    }

    #[test]
    fn parse_slash_schedule_unknown_subcommand_errors() {
        match parse_slash("/schedule wat") {
            Some(SlashCommand::Unknown(msg)) => {
                assert!(
                    msg.contains("unknown schedule subcommand"),
                    "expected helpful error, got: {msg}"
                );
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_schedule_install_uninstall() {
        assert_eq!(
            parse_slash("/schedule install"),
            Some(SlashCommand::ScheduleInstall),
        );
        assert_eq!(
            parse_slash("/schedule uninstall"),
            Some(SlashCommand::ScheduleUninstall),
        );
        // /sched alias works for these too.
        assert_eq!(
            parse_slash("/sched install"),
            Some(SlashCommand::ScheduleInstall),
        );
    }

    #[test]
    fn parse_slash_agent_basic() {
        assert_eq!(
            parse_slash("/agent translator แปลไฟล์ x"),
            Some(SlashCommand::Agent {
                name: "translator".into(),
                prompt: "แปลไฟล์ x".into(),
            }),
        );
        assert_eq!(
            parse_slash("/agent researcher  multi-word  prompt  here"),
            Some(SlashCommand::Agent {
                name: "researcher".into(),
                prompt: "multi-word  prompt  here".into(),
            }),
        );
    }

    #[test]
    fn parse_slash_agent_no_prompt_errors() {
        match parse_slash("/agent translator") {
            Some(SlashCommand::Unknown(msg)) => {
                assert!(msg.contains("prompt cannot be empty"), "got: {msg}");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_agent_new_and_edit() {
        assert_eq!(
            parse_slash("/agent new reviewer"),
            Some(SlashCommand::AgentNew("reviewer".into())),
        );
        assert_eq!(
            parse_slash("/agent edit translator"),
            Some(SlashCommand::AgentEdit("translator".into())),
        );
        // Bare keyword → usage hint.
        match parse_slash("/agent new") {
            Some(SlashCommand::Unknown(msg)) => assert!(msg.contains("usage: /agent new")),
            other => panic!("expected Unknown, got {other:?}"),
        }
        // `new`/`edit` must be standalone words — `newsletter` is an
        // agent name with a prompt, not the new-agent subcommand.
        assert_eq!(
            parse_slash("/agent newsletter write today's digest"),
            Some(SlashCommand::Agent {
                name: "newsletter".into(),
                prompt: "write today's digest".into(),
            }),
        );
    }

    #[test]
    fn parse_slash_subagent_and_marketplace() {
        assert_eq!(
            parse_slash("/subagent marketplace"),
            Some(SlashCommand::SubagentMarketplace { refresh: false }),
        );
        assert_eq!(
            parse_slash("/subagent marketplace --refresh"),
            Some(SlashCommand::SubagentMarketplace { refresh: true }),
        );
        assert_eq!(
            parse_slash("/subagent search review"),
            Some(SlashCommand::SubagentSearch("review".into())),
        );
        assert_eq!(
            parse_slash("/subagent install reviewer"),
            Some(SlashCommand::SubagentInstall {
                arg: "reviewer".into(),
                name: None,
                project: true,
            }),
        );
        assert_eq!(
            parse_slash("/subagent install --user reviewer myrev"),
            Some(SlashCommand::SubagentInstall {
                arg: "reviewer".into(),
                name: Some("myrev".into()),
                project: false,
            }),
        );
        assert_eq!(
            parse_slash("/marketplace"),
            Some(SlashCommand::Marketplace { refresh: false }),
        );
        assert_eq!(
            parse_slash("/marketplace --refresh"),
            Some(SlashCommand::Marketplace { refresh: true }),
        );
    }

    #[test]
    fn parse_slash_agent_bare_errors() {
        match parse_slash("/agent") {
            Some(SlashCommand::Unknown(msg)) => {
                assert!(msg.contains("usage: /agent"), "got: {msg}");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_agents_list() {
        assert_eq!(parse_slash("/agents"), Some(SlashCommand::AgentsList));
    }

    /// `/subagent` is the canonical command: besides the marketplace ops
    /// it now also runs / manages agent defs (merged from the old
    /// `/agent`). `/agent` remains a working alias.
    #[test]
    fn parse_slash_subagent_runs_and_manages() {
        // Run a named agent.
        assert_eq!(
            parse_slash("/subagent researcher find X"),
            Some(SlashCommand::Agent {
                name: "researcher".into(),
                prompt: "find X".into(),
            }),
        );
        // new / edit / cancel / list.
        assert_eq!(
            parse_slash("/subagent new reviewer"),
            Some(SlashCommand::AgentNew("reviewer".into())),
        );
        assert_eq!(
            parse_slash("/subagent edit translator"),
            Some(SlashCommand::AgentEdit("translator".into())),
        );
        assert_eq!(
            parse_slash("/subagent cancel side-abc123"),
            Some(SlashCommand::AgentCancel("side-abc123".into())),
        );
        assert_eq!(
            parse_slash("/subagent list"),
            Some(SlashCommand::AgentsList),
        );
        // Subcommands match as standalone words → an agent named
        // `infosec` / `newsbot` isn't shadowed by `info` / `new`.
        assert_eq!(
            parse_slash("/subagent infosec audit the repo"),
            Some(SlashCommand::Agent {
                name: "infosec".into(),
                prompt: "audit the repo".into(),
            }),
        );
        assert_eq!(
            parse_slash("/subagent newsbot write the digest"),
            Some(SlashCommand::Agent {
                name: "newsbot".into(),
                prompt: "write the digest".into(),
            }),
        );
        // Usage hints carry the canonical label.
        match parse_slash("/subagent new") {
            Some(SlashCommand::Unknown(msg)) => assert!(msg.contains("usage: /subagent new")),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    /// `/agent` stays a deprecated alias — same dispatch, label in hints.
    #[test]
    fn parse_slash_agent_alias_still_works() {
        assert_eq!(
            parse_slash("/agent install reviewer"),
            Some(SlashCommand::SubagentInstall {
                arg: "reviewer".into(),
                name: None,
                project: true,
            }),
        );
        assert_eq!(
            parse_slash("/agent marketplace"),
            Some(SlashCommand::SubagentMarketplace { refresh: false }),
        );
    }

    #[test]
    fn parse_slash_agent_cancel() {
        assert_eq!(
            parse_slash("/agent cancel side-abc123"),
            Some(SlashCommand::AgentCancel("side-abc123".into())),
        );
    }

    /// `/translate xxx` is a parse-time alias for
    /// `/agent translator xxx` — same dispatch path, same permissions,
    /// same settings.json model override.
    #[test]
    fn parse_slash_translate_aliases_to_agent_translator() {
        assert_eq!(
            parse_slash("/translate hello world"),
            Some(SlashCommand::Agent {
                name: "translator".into(),
                prompt: "hello world".into(),
            }),
        );
        // Multi-byte (Thai) input round-trips intact.
        assert_eq!(
            parse_slash("/translate แปลไฟล์ src/foo.md เป็นภาษาไทย"),
            Some(SlashCommand::Agent {
                name: "translator".into(),
                prompt: "แปลไฟล์ src/foo.md เป็นภาษาไทย".into(),
            }),
        );
    }

    /// `/summarize xxx` (and the `/summarise` spelling) is a parse-time
    /// alias for `/agent summarizer xxx` — same dispatch path as /translate.
    #[test]
    fn parse_slash_summarize_aliases_to_agent_summarizer() {
        assert_eq!(
            parse_slash("/summarize --language=th report.md"),
            Some(SlashCommand::Agent {
                name: "summarizer".into(),
                prompt: "--language=th report.md".into(),
            }),
        );
        assert_eq!(
            parse_slash("/summarise this paragraph"),
            Some(SlashCommand::Agent {
                name: "summarizer".into(),
                prompt: "this paragraph".into(),
            }),
        );
    }

    /// `/extract` (and `/clip`) alias to `/agent content-extractor`.
    #[test]
    fn parse_slash_extract_aliases_to_agent_content_extractor() {
        assert_eq!(
            parse_slash("/extract https://example.com/post"),
            Some(SlashCommand::Agent {
                name: "content-extractor".into(),
                prompt: "https://example.com/post".into(),
            }),
        );
        assert_eq!(
            parse_slash("/clip docs/page.html"),
            Some(SlashCommand::Agent {
                name: "content-extractor".into(),
                prompt: "docs/page.html".into(),
            }),
        );
    }

    #[test]
    fn parse_slash_index_routes_to_folder_indexer() {
        assert_eq!(
            parse_slash("/index --language=th articles"),
            Some(SlashCommand::Agent {
                name: "folder-indexer".into(),
                prompt: "--language=th articles".into(),
            }),
        );
        match parse_slash("/index") {
            Some(SlashCommand::Unknown(msg)) => {
                assert!(msg.contains("usage: /index"), "got: {msg}")
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_translate_bare_errors() {
        match parse_slash("/translate") {
            Some(SlashCommand::Unknown(msg)) => {
                assert!(msg.contains("usage: /translate"), "got: {msg}");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_slash_dream_with_focus() {
        assert_eq!(
            parse_slash("/dream auth"),
            Some(SlashCommand::Dream {
                focus: "auth".into(),
                all_sessions: false,
            }),
        );
        assert_eq!(
            parse_slash("/dream consolidate the marketplace KMS"),
            Some(SlashCommand::Dream {
                focus: "consolidate the marketplace KMS".into(),
                all_sessions: false,
            }),
        );
    }

    #[test]
    fn parse_slash_dream_bare() {
        // Bare /dream is valid — the dispatch fills in a default
        // "consolidate everything" prompt.
        assert_eq!(
            parse_slash("/dream"),
            Some(SlashCommand::Dream {
                focus: String::new(),
                all_sessions: false,
            }),
        );
    }

    #[test]
    fn parse_slash_dream_all_flag() {
        // `/dream --all` sets the flag, empty focus.
        assert_eq!(
            parse_slash("/dream --all"),
            Some(SlashCommand::Dream {
                focus: String::new(),
                all_sessions: true,
            }),
        );
        // Order-insensitive: focus + flag in either order.
        assert_eq!(
            parse_slash("/dream --all auth"),
            Some(SlashCommand::Dream {
                focus: "auth".into(),
                all_sessions: true,
            }),
        );
        assert_eq!(
            parse_slash("/dream auth --all"),
            Some(SlashCommand::Dream {
                focus: "auth".into(),
                all_sessions: true,
            }),
        );
    }

    #[test]
    fn parse_slash_agent_cancel_no_id_errors() {
        match parse_slash("/agent cancel") {
            Some(SlashCommand::Unknown(msg)) => {
                assert!(msg.contains("usage: /agent cancel"), "got: {msg}");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    /// M6.28: resolve_session_alias precedence — user > title > id.
    #[test]
    fn resolve_session_alias_precedence() {
        // 1. User-supplied wins.
        assert_eq!(
            resolve_session_alias(Some("my-page"), Some("My Session Title"), "sess-194a3b7c"),
            (
                "my-page".to_string(),
                KmsIngestSessionAliasSource::UserSupplied
            ),
        );
        // 2. Title used when no user alias; sanitized (spaces → `_`).
        assert_eq!(
            resolve_session_alias(None, Some("My Session Title"), "sess-194a3b7c"),
            (
                "My_Session_Title".to_string(),
                KmsIngestSessionAliasSource::SessionTitle,
            ),
        );
        // 3. Session id used when neither user alias nor title.
        assert_eq!(
            resolve_session_alias(None, None, "sess-194a3b7c"),
            (
                "sess-194a3b7c".to_string(),
                KmsIngestSessionAliasSource::SessionId
            ),
        );
        // 4. Empty user alias / empty title → fall through to next.
        assert_eq!(
            resolve_session_alias(Some(""), None, "sess-abc"),
            (
                "sess-abc".to_string(),
                KmsIngestSessionAliasSource::SessionId
            ),
        );
        assert_eq!(
            resolve_session_alias(None, Some(""), "sess-abc"),
            (
                "sess-abc".to_string(),
                KmsIngestSessionAliasSource::SessionId
            ),
        );
        // 5. Title that sanitizes to empty (e.g. all special chars).
        assert_eq!(
            resolve_session_alias(None, Some("///"), "sess-fallback"),
            (
                "sess-fallback".to_string(),
                KmsIngestSessionAliasSource::SessionId
            ),
        );
    }

    #[test]
    fn default_model_for_provider_covers_all_supported() {
        assert_eq!(
            default_model_for_provider("anthropic"),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(default_model_for_provider("openai"), Some("gpt-4.1"));
        assert_eq!(
            default_model_for_provider("gemini"),
            Some("gemini-3.5-flash")
        );
        assert_eq!(
            default_model_for_provider("ollama"),
            Some("ollama/llama3.2")
        );
        assert_eq!(default_model_for_provider("mystery"), None);
    }

    #[test]
    fn parse_slash_memory() {
        // Bare `/memory` → list
        assert_eq!(parse_slash("/memory"), Some(SlashCommand::MemoryList));
        assert_eq!(parse_slash("/memory list"), Some(SlashCommand::MemoryList));
        // `/memory read NAME`
        assert_eq!(
            parse_slash("/memory read user_role"),
            Some(SlashCommand::MemoryRead("user_role".into()))
        );
        // Aliases for read
        assert_eq!(
            parse_slash("/memory show foo"),
            Some(SlashCommand::MemoryRead("foo".into()))
        );
        assert_eq!(
            parse_slash("/memory cat bar"),
            Some(SlashCommand::MemoryRead("bar".into()))
        );
        // Unknown subcommand bubbles up
        match parse_slash("/memory wat") {
            Some(SlashCommand::Unknown(msg)) => assert!(msg.contains("memory wat")),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    /// M6.27: `# <name>:<body>` shortcut → MemoryWrite. Strict slug-name
    /// pattern lets real markdown headers pass through to the agent.
    #[test]
    fn parse_memory_shortcut_basic() {
        match parse_slash("# user_role: senior backend engineer") {
            Some(SlashCommand::MemoryWrite {
                name,
                body,
                type_,
                description,
            }) => {
                assert_eq!(name, "user_role");
                assert_eq!(body.as_deref(), Some("senior backend engineer"));
                assert_eq!(type_, None);
                assert_eq!(description, None);
            }
            other => panic!("expected MemoryWrite, got {other:?}"),
        }
    }

    #[test]
    fn parse_memory_shortcut_no_space_after_hash() {
        // `#name:body` (no space) also accepted.
        match parse_slash("#quick_fact: always use absolute paths") {
            Some(SlashCommand::MemoryWrite { name, body, .. }) => {
                assert_eq!(name, "quick_fact");
                assert_eq!(body.as_deref(), Some("always use absolute paths"));
            }
            other => panic!("expected MemoryWrite, got {other:?}"),
        }
    }

    #[test]
    fn parse_memory_shortcut_body_with_special_chars() {
        // Body may contain colons, dashes, etc. (only the FIRST colon
        // splits name from body).
        match parse_slash("# build_flags: --release means optimized: true") {
            Some(SlashCommand::MemoryWrite { name, body, .. }) => {
                assert_eq!(name, "build_flags");
                assert_eq!(body.as_deref(), Some("--release means optimized: true"));
            }
            other => panic!("expected MemoryWrite, got {other:?}"),
        }
    }

    #[test]
    fn parse_memory_shortcut_rejects_markdown_headers() {
        // Name with space (real markdown header) → falls through.
        assert_eq!(parse_slash("# Architecture Plan: build a REST API"), None);
        // Name with non-slug char.
        assert_eq!(parse_slash("# user.role: foo"), None);
        // Missing colon.
        assert_eq!(parse_slash("# remember this"), None);
        // Empty name or body.
        assert_eq!(parse_slash("# : value"), None);
        assert_eq!(parse_slash("# name:"), None);
        assert_eq!(parse_slash("# name: "), None);
    }

    #[test]
    fn parse_memory_shortcut_doesnt_steal_non_hash_input() {
        // Plain text + slash commands still parse normally.
        assert_eq!(parse_slash("hello"), None);
        assert_eq!(parse_slash("/memory list"), Some(SlashCommand::MemoryList));
    }

    // Env-var tests use the crate-wide env lock (`kms::test_env_lock`)
    // so they serialise against every other env-mutating test in the
    // crate, not just siblings inside this module.

    #[test]
    fn build_provider_honors_env_keys() {
        let _guard = crate::kms::test_env_lock();

        let saved_a = std::env::var("ANTHROPIC_API_KEY").ok();
        let saved_o = std::env::var("OPENAI_API_KEY").ok();
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");

        // Case 1: no key → error with a pointer at the env var.
        let cfg = AppConfig::default();
        match build_provider(&cfg) {
            Ok(_) => panic!("expected error when no API key is set"),
            Err(e) => assert!(format!("{e}").contains("ANTHROPIC_API_KEY")),
        }

        // Case 2: anthropic key set → builds.
        std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-fake");
        build_provider(&cfg).expect("anthropic should build");
        std::env::remove_var("ANTHROPIC_API_KEY");

        // Case 3: openai model + openai key → builds openai.
        std::env::set_var("OPENAI_API_KEY", "sk-fake");
        let mut openai_cfg = AppConfig::default();
        openai_cfg.model = "gpt-4o".into();
        build_provider(&openai_cfg).expect("openai should build");
        std::env::remove_var("OPENAI_API_KEY");

        // Restore original env if the caller had any.
        if let Some(v) = saved_a {
            std::env::set_var("ANTHROPIC_API_KEY", v);
        }
        if let Some(v) = saved_o {
            std::env::set_var("OPENAI_API_KEY", v);
        }
    }

    // Regression: cloud runners ship placeholder provider keys and rely
    // ENTIRELY on the gateway overlay. A compat provider whose arm
    // forgets `compat_endpoint` silently calls the upstream with the
    // placeholder → 401 (dev-plan: the book4 dashscope incident).
    #[test]
    fn compat_endpoint_routes_via_gateway_when_enabled() {
        let _guard = crate::kms::test_env_lock();
        let saved = std::env::var("THCLAWS_GATEWAY_API_KEY").ok();
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw_v1_test");
        std::env::remove_var("THCLAWS_GATEWAY_BASE_URL");

        let mut cfg = AppConfig::default();
        cfg.gateway_use_for = vec!["dashscope".into(), "zai".into()];

        let (key, url) = compat_endpoint(
            &cfg,
            ProviderKind::DashScope,
            "DASHSCOPE_BASE_URL",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "placeholder".into(),
        );
        assert_eq!(key, "gw_v1_test");
        assert_eq!(
            url,
            format!(
                "{}/dashscope/chat/completions",
                crate::providers::thclaws_gateway::GATEWAY_BASE_URL
            )
        );

        // Provider not in gateway_use_for → native upstream + own key.
        let (key, url) = compat_endpoint(
            &cfg,
            ProviderKind::DeepSeek,
            "DEEPSEEK_BASE_URL",
            "https://api.deepseek.com/v1",
            "sk-native".into(),
        );
        assert_eq!(key, "sk-native");
        assert_eq!(url, "https://api.deepseek.com/v1/chat/completions");

        match saved {
            Some(v) => std::env::set_var("THCLAWS_GATEWAY_API_KEY", v),
            None => std::env::remove_var("THCLAWS_GATEWAY_API_KEY"),
        }
    }

    /// Regression: an exported-but-empty env var ("ANTHROPIC_API_KEY=")
    /// must NOT count as configured. Before the fix, it did — the GUI's
    /// post-key switch refused to move off Anthropic even after the user
    /// pasted a key for a different provider, because
    /// `std::env::var(name).is_ok()` returns true for empty values. Still
    /// load-bearing: `provider_has_credentials` gates that switch.
    /// Trace: https://github.com/thClaws/thClaws (screenshot in Thai)
    #[test]
    fn a_locked_install_refuses_an_unpriced_model_on_a_local_key() {
        let _guard = crate::kms::test_env_lock();
        let vars = [
            "THCLAWS_GATEWAY_PROVIDERS",
            "THCLAWS_GATEWAY_API_KEY",
            "DASHSCOPE_API_KEY",
        ];
        let saved: Vec<_> = vars.iter().map(|v| std::env::var(v).ok()).collect();
        std::env::set_var("THCLAWS_GATEWAY_PROVIDERS", "dashscope");
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw_test");
        std::env::set_var("DASHSCOPE_API_KEY", "sk-local");

        let mut cfg = AppConfig::default();
        cfg.gateway_use_for = vec!["dashscope".into()];
        cfg.model = "dashscope/ccai-pro".into();
        let unpriced = build_provider(&cfg).map(|_| ());
        cfg.model = "dashscope/deepseek-v3.2".into();
        let priced = build_provider(&cfg).map(|_| ());

        for (v, old) in vars.iter().zip(saved) {
            match old {
                Some(x) => std::env::set_var(v, x),
                None => std::env::remove_var(v),
            }
        }
        let err = unpriced.expect_err("unpriced model must not build on a locked install");
        assert!(
            format!("{err}").contains("not available on this deployment"),
            "{err}"
        );
        priced.expect("a priced model routes through the gateway");
    }

    #[test]
    fn empty_env_var_treated_as_unset() {
        let _guard = crate::kms::test_env_lock();

        let saved_a = std::env::var("ANTHROPIC_API_KEY").ok();
        let saved_g = std::env::var("GEMINI_API_KEY").ok();

        // Empty Anthropic env (the bug-trigger), no Gemini env.
        std::env::set_var("ANTHROPIC_API_KEY", "");
        std::env::remove_var("GEMINI_API_KEY");

        // api_key_from_env on a Claude model should NOT return Some("")
        // — that produces a 401 with an empty bearer.
        let mut cfg = AppConfig::default();
        cfg.model = "claude-sonnet-4-6".into();
        assert!(
            cfg.api_key_from_env().is_none()
                || cfg
                    .api_key_from_env()
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false),
            "empty ANTHROPIC_API_KEY must not produce an empty Some(\"\")"
        );

        // build_provider should error pointing at the env var, same as
        // the var-not-set case (see build_provider_honors_env_keys).
        match build_provider(&cfg) {
            Ok(_) => panic!("empty env var must not let build_provider succeed"),
            Err(e) => assert!(
                format!("{e}").contains("ANTHROPIC_API_KEY"),
                "error should point at the missing env var, got: {e}"
            ),
        }

        // Restore original env.
        std::env::remove_var("ANTHROPIC_API_KEY");
        if let Some(v) = saved_a {
            std::env::set_var("ANTHROPIC_API_KEY", v);
        }
        if let Some(v) = saved_g {
            std::env::set_var("GEMINI_API_KEY", v);
        }
    }

    /// M6.20 BUG H1: ReplAgentFactory must propagate the parent's
    /// approver and permission_mode onto every child agent. Pre-fix the
    /// child fell through to `Agent::new`'s defaults (`AutoApprover` +
    /// `PermissionMode::Auto`), and the dispatch fallback at
    /// agent.rs:1112 promoted the global Ask back to Auto — bypassing
    /// the user's approval gate for any subagent tool call.
    #[tokio::test]
    async fn subagent_factory_propagates_approver_and_permission_mode() {
        use crate::permissions::{ApprovalSink, DenyApprover, PermissionMode};
        use crate::providers::{EventStream, Provider, ProviderEvent, StreamRequest};
        use crate::subagent::AgentFactory;
        use crate::tools::ToolRegistry;
        use async_trait::async_trait;
        use futures::stream;

        struct StubProvider;
        #[async_trait]
        impl Provider for StubProvider {
            async fn stream(&self, _req: StreamRequest) -> Result<EventStream> {
                Ok(Box::pin(stream::iter(vec![Ok::<ProviderEvent, _>(
                    ProviderEvent::MessageStart {
                        model: "test".into(),
                    },
                )])))
            }
        }

        let approver: Arc<dyn ApprovalSink> = Arc::new(DenyApprover);
        let factory = crate::subagent::ProductionAgentFactory {
            snapshot: Arc::new(std::sync::RwLock::new(crate::subagent::FactorySnapshot {
                system: String::new(),
                tools: ToolRegistry::new(),
                model: "test".into(),
                provider: Arc::new(StubProvider),
            })),
            max_iterations: 1,
            max_depth: 3,
            max_tokens: 8192,
            agent_defs: crate::agent_defs::AgentDefsConfig::default(),
            approver: approver.clone(),
            permission_mode: PermissionMode::Ask,
            cancel: None,
            hooks: None,
        };
        let child = factory
            .build("go", None, 1)
            .await
            .expect("factory builds child");
        // permission_mode must propagate (the actual gate-promotion bug
        // in the dispatch fallback was triggered when child default was
        // Auto; verifying it's Ask here proves the propagation path).
        assert_eq!(child.permission_mode, PermissionMode::Ask);
        // Arc identity check: the child shares the parent's approver
        // Arc, so a yolo flag set on parent propagates to the child
        // (and vice versa) within a session.
        // We can't reach into Agent's private approver field, but we
        // can prove Arc::strong_count grew when factory.build fired.
        // Pre-fix the child wouldn't have cloned `approver` at all.
        assert!(
            Arc::strong_count(&approver) >= 2,
            "factory should have cloned the approver Arc, got strong_count={}",
            Arc::strong_count(&approver),
        );
    }

    /// Regression: `refresh_repl_system_prompt` must re-append the
    /// lead/teammate addendum after rebuilding from
    /// `build_full_system_prompt`. Pre-fix (the v0.26.1 audit found
    /// this), set_system replaced the entire prompt — silently
    /// wiping the lead delegation rules in lead-mode REPL and the
    /// agent role + team coordination rules in teammate-mode REPL
    /// whenever the user ran any mid-session mutator
    /// (`/mcp add`, `/skill install`, `/kms use`, `/reload-prompt`).
    #[tokio::test]
    async fn refresh_repl_system_prompt_preserves_addendum() {
        // `build_full_system_prompt` reads `current_dir()` (via
        // `MemoryStore::default_path`) and `$HOME` (via `home_dir`).
        // Take the crate-wide env lock so we don't race against
        // sibling tests in kms/plugins/context/agent/config that flip
        // cwd / HOME — without it, the two refresh calls in this test
        // can read different project / memory snapshots and the
        // empty-addendum length assertion intermittently fails.
        let _env_lock = crate::kms::test_env_lock();

        use crate::providers::{EventStream, Provider, ProviderEvent, StreamRequest};
        use async_trait::async_trait;
        use futures::stream;

        struct StubProvider;
        #[async_trait]
        impl Provider for StubProvider {
            async fn stream(&self, _req: StreamRequest) -> Result<EventStream> {
                Ok(Box::pin(stream::iter(vec![Ok::<ProviderEvent, _>(
                    ProviderEvent::MessageStart {
                        model: "test".into(),
                    },
                )])))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let cfg = AppConfig::default();
        let provider: Arc<dyn Provider> = Arc::new(StubProvider);
        let tool_registry = ToolRegistry::new();
        let mut agent = Agent::new(provider, tool_registry.clone(), &cfg.model, "INITIAL_BASE");
        let mut system = String::from("INITIAL_BASE");
        let factory_snapshot = Arc::new(std::sync::RwLock::new(crate::subagent::FactorySnapshot {
            system: system.clone(),
            tools: tool_registry.clone(),
            model: cfg.model.clone(),
            provider: Arc::new(StubProvider),
        }));
        let addendum = "\n\n# Agent Role: TEST\nTEST_RULES\n";

        // Refresh — should rebuild base from build_full_system_prompt
        // (against the tempdir cwd, so no project state) AND append
        // the addendum at the end.
        super::refresh_repl_system_prompt(
            &mut agent,
            &mut system,
            &factory_snapshot,
            &tool_registry,
            &cfg,
            tmp.path(),
            &None,
            &[],
            addendum,
        );

        let agent_sys = agent.system_text();
        assert!(
            agent_sys.ends_with(addendum),
            "agent.system must end with addendum after refresh; got tail: {:?}",
            &agent_sys[agent_sys.len().saturating_sub(120)..]
        );
        assert_eq!(
            system, agent_sys,
            "local `system` mirror must stay byte-identical to agent.system"
        );
        // Factory snapshot must be byte-identical to the local mirror —
        // that's the whole point of plumbing it through, so subagents
        // spawned post-refresh see the same system the parent does.
        let snap_sys = factory_snapshot.read().unwrap().system.clone();
        assert_eq!(
            snap_sys, system,
            "factory snapshot must mirror agent.system after refresh"
        );

        // Empty-addendum path: no extra bytes appended.
        let before_len = system.len();
        super::refresh_repl_system_prompt(
            &mut agent,
            &mut system,
            &factory_snapshot,
            &tool_registry,
            &cfg,
            tmp.path(),
            &None,
            &[],
            "",
        );
        assert_eq!(
            system.len(),
            before_len - addendum.len(),
            "empty addendum must leave just the base"
        );
    }

    // --- SlashCompleter tests ---------------------------------------------
    //
    // Exercise `crate::cli_completer::SlashCompleter` directly so we don't
    // need a real terminal. The candidate set is sourced from
    // `built_in_commands()`, so these double as a regression guard against
    // accidentally dropping a command from the public list.
    mod completer_tests {
        use crate::cli_completer::SlashCompleter;
        use rustyline::completion::Completer;
        use rustyline::hint::Hinter;
        use rustyline::history::DefaultHistory;
        use rustyline::Context;

        fn complete(line: &str, pos: usize) -> Vec<(String, String)> {
            let history = DefaultHistory::new();
            let ctx = Context::new(&history);
            let (_start, pairs) = SlashCompleter
                .complete(line, pos, &ctx)
                .expect("completer ok");
            pairs
                .into_iter()
                .map(|p| (p.display, p.replacement))
                .collect()
        }

        fn hint(line: &str, pos: usize) -> Option<String> {
            let history = DefaultHistory::new();
            let ctx = Context::new(&history);
            SlashCompleter.hint(line, pos, &ctx)
        }

        #[test]
        fn slash_completer_lists_all_on_just_slash() {
            let pairs = complete("/", 1);
            assert_eq!(pairs.len(), super::built_in_commands().len());
        }

        #[test]
        fn slash_completer_filters_by_prefix() {
            let pairs = complete("/he", 3);
            assert_eq!(pairs.len(), 1, "only /help should match: {pairs:?}");
            assert!(pairs[0].1.starts_with("/help"));
        }

        #[test]
        fn slash_completer_multiple_matches() {
            let pairs = complete("/m", 2);
            let names: Vec<&str> = pairs.iter().map(|(_, r)| r.trim()).collect();
            for expected in ["/mcp", "/memory", "/model", "/models"] {
                assert!(
                    names.contains(&expected),
                    "expected {expected} in {names:?}"
                );
            }
        }

        #[test]
        fn slash_completer_no_match_for_non_slash() {
            assert!(complete("hello", 5).is_empty());
        }

        #[test]
        fn slash_completer_no_match_after_first_word() {
            // v1 only completes the leading slash-token; once the user types
            // a space, the completer bows out.
            assert!(complete("/model ", 7).is_empty());
        }

        #[test]
        fn hinter_returns_remainder_for_unique_prefix() {
            // `/he` → only `/help` matches → hint shows `lp`.
            assert_eq!(hint("/he", 3).as_deref(), Some("lp"));
        }

        #[test]
        fn hinter_returns_remainder_for_first_match_when_ambiguous() {
            // `/m` matches several commands; we show the first one's
            // remainder so the user still sees *something*. Tab cycles
            // through the rest.
            let h = hint("/m", 2).expect("expected a hint");
            assert!(!h.is_empty());
            // First match in the catalogue starting with `m` must be one of
            // the known commands; we just guard against an empty/garbled
            // hint.
            assert!(
                ["cp", "emory", "odel", "odels"].contains(&h.as_str()),
                "unexpected hint: {h:?}"
            );
        }

        #[test]
        fn hinter_silent_for_bare_slash() {
            // No char after `/` → don't pick an arbitrary command.
            assert_eq!(hint("/", 1), None);
        }

        #[test]
        fn hinter_silent_for_non_slash() {
            assert_eq!(hint("hello", 5), None);
        }
    }

    #[test]
    fn post_merge_workflow_hint_substitutes_both_names() {
        let h = post_merge_workflow_hint("alpha", "beta");
        // Every step in the canonical workflow is present with the
        // correct kms name substituted.
        assert!(h.contains("/kms wrap-up beta --fix"));
        assert!(h.contains("/kms link beta"));
        assert!(h.contains("/kms link beta --apply"));
        assert!(h.contains("/kms reconcile beta --apply"));
        assert!(h.contains("/kms drop alpha --force"));
        // No placeholders leaked through.
        assert!(!h.contains("{src}"));
        assert!(!h.contains("{dst}"));
    }

    #[test]
    fn readline_retries_transient_errors_and_keeps_long_utf8_line() {
        let thai = "ก".repeat(410);
        assert!(thai.len() > 1024);
        let mut attempts = 0;
        let mut reported = Vec::new();
        let line = read_line_with_retry(
            || {
                attempts += 1;
                match attempts {
                    1 => Err(ReadlineError::from(std::io::ErrorKind::InvalidData)),
                    2 => Err(ReadlineError::WindowResized),
                    _ => Ok(thai.clone()),
                }
            },
            |err| reported.push(err.to_string()),
        );
        assert_eq!(line.as_deref(), Some(thai.as_str()));
        assert_eq!(attempts, 3);
        assert_eq!(reported.len(), 2, "both errors are delivered to the caller");
    }

    #[test]
    fn readline_ends_session_only_on_eof_or_interrupt() {
        for interrupt in [false, true] {
            let mut reported = 0;
            let line = read_line_with_retry(
                || {
                    if interrupt {
                        Err(ReadlineError::Interrupted)
                    } else {
                        Err(ReadlineError::Eof)
                    }
                },
                |_| reported += 1,
            );
            assert!(line.is_none());
            assert_eq!(reported, 0);
        }
    }
}
