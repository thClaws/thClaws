//! Client-side tool-call audit (Enterprise Edition Phase 5, RFC 0001).
//!
//! Activated only by `policies.audit` in the signed org policy. With the
//! block absent every entry point here is one `Option` check. Records are
//! thin indexes into the session JSONL (digests + a bounded summary,
//! never payloads) and every sink is fail-open: a sink error is counted,
//! never surfaced to the tool call.

pub mod file;
pub mod http;
pub mod record;
pub mod sink;

use record::{Actor, ActorKind, Confine, Decision, Event, Host, Record};
use sink::AuditSink;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

struct Registered {
    sink: Box<dyn AuditSink>,
    dropped: AtomicU64,
}

struct Audit {
    sinks: Vec<Registered>,
    include_summary: bool,
    correlate_gateway: bool,
    require_intent_for: Vec<crate::policy::IntentRequirement>,
    host: Host,
}

static AUDIT: OnceLock<Option<Audit>> = OnceLock::new();
static SESSION: Mutex<Option<String>> = Mutex::new(None);
static TURN: AtomicU32 = AtomicU32::new(0);

fn audit() -> Option<&'static Audit> {
    AUDIT.get().and_then(|a| a.as_ref())
}

pub fn enabled() -> bool {
    audit().is_some()
}

/// Build sinks from the active policy. Call once at startup, after
/// `policy::load_or_refuse()`. Idempotent; a second call is a no-op.
pub fn init() {
    let _ = AUDIT.get_or_init(build);
}

fn build() -> Option<Audit> {
    let active = crate::policy::active()?;
    let p = active.policy.policies.audit.as_ref()?;
    if !p.enabled {
        return None;
    }
    let sinks = p
        .sinks
        .iter()
        .map(|s| {
            let sink: Box<dyn AuditSink> = match s {
                crate::policy::AuditSinkConfig::File { path } => Box::new(file::FileSink::new(
                    path.clone().unwrap_or_else(file::FileSink::default_path),
                )),
                crate::policy::AuditSinkConfig::Http {
                    url,
                    auth_header_template,
                    batch,
                    flush_secs,
                } => Box::new(http::HttpSink::new(
                    url.clone(),
                    auth_header_template.clone(),
                    *batch,
                    *flush_secs,
                )),
            };
            Registered {
                sink,
                dropped: AtomicU64::new(0),
            }
        })
        .collect();
    let policy_fp = std::fs::read(&active.source_path)
        .ok()
        .map(|b| record::sha256_hex(&b)[..8].to_string());
    Some(Audit {
        sinks,
        include_summary: p.include_summary,
        correlate_gateway: p.correlate_gateway,
        require_intent_for: p.require_intent_for.clone(),
        host: Host {
            engine: env!("CARGO_PKG_VERSION").to_string(),
            policy_fp,
            machine: Some(machine_id()),
        },
    })
}

/// Stable per machine+user, never reversible to either: sha256 of the
/// home dir path and login name.
fn machine_id() -> String {
    let home = crate::util::home_dir()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_default();
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    format!(
        "m-{}",
        &record::sha256_hex(format!("{home}\n{user}").as_bytes())[..8]
    )
}

fn actor() -> Actor {
    if let Some(id) = crate::multi_tenant::member::current_member_id() {
        return Actor {
            kind: ActorKind::Multiuser,
            id,
        };
    }
    if let Some(sso) = crate::policy::active().and_then(|a| a.policy.policies.sso.as_ref()) {
        if sso.enabled {
            if let Some(s) = crate::sso::current_session(sso) {
                if let Some(id) = s.email.clone().or_else(|| s.sub.clone()) {
                    return Actor {
                        kind: ActorKind::Sso,
                        id,
                    };
                }
            }
        }
    }
    if let Some(id) = cloud_owner(std::env::var("THCLAWS_OWNER").ok()) {
        return Actor {
            kind: ActorKind::Cloud,
            id,
        };
    }
    Actor {
        kind: ActorKind::Os,
        id: std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "unknown".into()),
    }
}

fn cloud_owner(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn emit(a: &Audit, rec: &Record) {
    let line = rec.to_line();
    for r in &a.sinks {
        if let Err(e) = r.sink.write(&line) {
            let n = r.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 {
                eprintln!(
                    "[audit] {} sink dropped a record: {e} (fail-open; counted)",
                    r.sink.name()
                );
            }
        }
    }
}

fn base(a: &Audit, event: Event) -> Record {
    let sid = SESSION
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default();
    Record::base(
        event,
        sid,
        TURN.load(Ordering::Relaxed),
        actor(),
        a.host.clone(),
    )
}

pub fn dropped_counts() -> BTreeMap<String, u64> {
    let mut m = BTreeMap::new();
    if let Some(a) = audit() {
        for r in &a.sinks {
            let n = r.dropped.load(Ordering::Relaxed) + r.sink.dropped_extra();
            *m.entry(r.sink.name().to_string()).or_insert(0) += n;
        }
    }
    m
}

/// A session became current. Closes the previous one (if different)
/// with `session_end`, resets the turn counter, opens with `session_start`.
pub fn set_session(id: &str) {
    let Some(a) = audit() else { return };
    let prev = match SESSION.lock() {
        Ok(mut g) => {
            if g.as_deref() == Some(id) {
                return;
            }
            std::mem::replace(&mut *g, Some(id.to_string()))
        }
        Err(_) => return,
    };
    if let Some(prev) = prev {
        let mut rec = base(a, Event::SessionEnd);
        rec.session_id = prev;
        rec.dropped = Some(dropped_counts());
        emit(a, &rec);
    }
    TURN.store(0, Ordering::Relaxed);
    emit(a, &base(a, Event::SessionStart));
}

/// Called at the top of every agent turn. Only the main agent advances
/// the counter; subagent / side-channel turns are attributed to the user
/// turn that spawned them.
pub fn begin_turn(main_agent: bool) {
    if main_agent && enabled() {
        TURN.fetch_add(1, Ordering::Relaxed);
    }
}

/// Process exit: close the session and flush buffered sinks.
pub fn shutdown() {
    let Some(a) = audit() else { return };
    let sid = SESSION.lock().ok().and_then(|mut g| g.take());
    if let Some(sid) = sid {
        let mut rec = base(a, Event::SessionEnd);
        rec.session_id = sid;
        rec.dropped = Some(dropped_counts());
        emit(a, &rec);
    }
    for r in &a.sinks {
        r.sink.flush();
    }
}

/// Outbound headers for provider requests when `correlate_gateway` is on.
pub fn correlation_headers() -> Vec<(&'static str, String)> {
    let Some(a) = audit() else { return Vec::new() };
    if !a.correlate_gateway {
        return Vec::new();
    }
    let sid = SESSION
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default();
    vec![
        ("x-thclaws-session", sid),
        ("x-thclaws-turn", TURN.load(Ordering::Relaxed).to_string()),
    ]
}

/// One line for `/policy status`.
pub fn status_line() -> String {
    match audit() {
        None => "audit: off".into(),
        Some(a) => {
            let sinks: Vec<String> = a
                .sinks
                .iter()
                .map(|r| {
                    format!(
                        "{}(dropped {})",
                        r.sink.name(),
                        r.dropped.load(Ordering::Relaxed) + r.sink.dropped_extra()
                    )
                })
                .collect();
            format!(
                "audit: on — sinks {} · turn {} · correlate_gateway={}",
                sinks.join(", "),
                TURN.load(Ordering::Relaxed),
                a.correlate_gateway
            )
        }
    }
}

/// A call that cleared every gate and is about to run.
pub struct Intent<'a> {
    pub tool_use_id: &'a str,
    pub tool: &'a dyn crate::tools::Tool,
    pub input: &'a serde_json::Value,
    pub decision: Decision,
    pub decided_by: &'static str,
    /// A person approved this call at the approval gate.
    pub approved_by_person: bool,
    /// The `actions` check already made at dispatch, when the block is on.
    pub checked: Option<&'a (
        crate::policy::actions::ActionDescriptor,
        crate::policy::actions::ActionVerdict,
    )>,
}

/// Step 3 of "identify, decide, record, act": write `tool_intent` before
/// the call runs. `Ok(Some(id))` links the later `tool_call`; `Ok(None)`
/// means audit is off. `Err(message)` means the intent was required
/// (`require_intent_for`) and no sink took it, so the call must not run;
/// the message is for the model.
pub async fn record_intent(i: Intent<'_>) -> Result<Option<String>, String> {
    let Some(a) = audit() else { return Ok(None) };
    let described;
    let (d, effect) = match i.checked {
        Some((d, v)) => (d, Some(v.effect)),
        None => {
            described = crate::policy::actions::describe_call(
                i.tool.name(),
                i.input,
                i.tool.requires_approval(i.input),
            );
            (&described, None)
        }
    };
    let required = intent_required(
        &a.require_intent_for,
        d,
        effect,
        i.approved_by_person,
        i.tool.name(),
    );
    let intent_id = new_intent_id();
    let mut rec = base(a, Event::ToolIntent);
    fill_tool_fields(a, &mut rec, i.tool_use_id, i.tool, i.input);
    rec.intent_id = Some(intent_id.clone());
    rec.decision = Some(i.decision);
    rec.decided_by = Some(i.decided_by);
    rec.action = Some(record::Action::of(d, effect));
    rec.required = Some(required);
    if !required {
        emit(a, &rec);
        return Ok(Some(intent_id));
    }
    emit_required(&a.sinks, &rec.to_line())
        .await
        .map(|_| Some(intent_id))
        .map_err(|e| {
            format!(
                "Blocked: org policy requires an audit record before this {} call runs, \
                 and the record could not be written ({e}). The call did not run. \
                 Do not retry it in another form; tell the user.",
                i.tool.name()
            )
        })
}

fn intent_required(
    reqs: &[crate::policy::IntentRequirement],
    d: &crate::policy::actions::ActionDescriptor,
    effect: Option<crate::policy::actions::Effect>,
    approved_by_person: bool,
    tool: &str,
) -> bool {
    use crate::policy::actions::{Effect, Verb};
    use crate::policy::IntentRequirement as R;
    reqs.iter().any(|r| match r {
        R::Ask => approved_by_person || effect == Some(Effect::Ask),
        R::Irreversible => {
            matches!(d.verb, Verb::Delete | Verb::Send) || crate::payments::is_payment_tool(tool)
        }
    })
}

fn new_intent_id() -> String {
    format!("i-{}", &uuid::Uuid::new_v4().simple().to_string()[..16])
}

/// Every sink must confirm the record; one that fails is counted as a
/// drop and fails the whole write.
async fn emit_required(sinks: &[Registered], line: &str) -> Result<(), String> {
    let results = futures::future::join_all(sinks.iter().map(|r| r.sink.write_now(line))).await;
    let mut failed = Vec::new();
    for (r, res) in sinks.iter().zip(results) {
        if let Err(e) = res {
            r.dropped.fetch_add(1, Ordering::Relaxed);
            failed.push(format!("{} sink: {e}", r.sink.name()));
        }
    }
    if sinks.is_empty() {
        failed.push("no audit sink".into());
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// Everything the dispatch site knows about one tool call.
pub struct ToolCall<'a> {
    pub tool_use_id: &'a str,
    pub tool: &'a dyn crate::tools::Tool,
    pub input: &'a serde_json::Value,
    pub decision: Decision,
    pub decided_by: &'static str,
    /// Materialized result text as pushed into history (post-truncation).
    pub output: &'a str,
    pub is_error: bool,
    pub duration_ms: u64,
    pub intent_id: Option<&'a str>,
}

fn fill_tool_fields(
    a: &Audit,
    rec: &mut Record,
    tool_use_id: &str,
    tool: &dyn crate::tools::Tool,
    input: &serde_json::Value,
) {
    rec.tool_use_id = Some(tool_use_id.to_string());
    rec.tool = Some(tool.name().to_string());
    rec.tool_kind = Some(tool.audit_kind());
    rec.mcp_server = tool.audit_mcp_server().map(str::to_string);
    rec.input_sha256 = Some(record::sha256_hex(
        serde_json::to_string(input).unwrap_or_default().as_bytes(),
    ));
    if tool.name() == "Bash" {
        let (mode, enforced) = crate::confine::enforcement_state();
        rec.confine = Some(Confine {
            mode: mode.as_str(),
            enforced,
        });
    }
    if let Some(s) = tool.audit_summary(input) {
        if !s.targets.is_empty() {
            let mut t = s.targets;
            t.truncate(record::MAX_TARGETS);
            rec.targets = Some(t);
        }
        if a.include_summary {
            rec.summary = s
                .summary
                .as_deref()
                .map(record::clamp_summary)
                .filter(|s| !s.is_empty());
        }
    }
}

pub fn record_tool_call(call: ToolCall<'_>) {
    let Some(a) = audit() else { return };
    let mut rec = base(a, Event::ToolCall);
    fill_tool_fields(a, &mut rec, call.tool_use_id, call.tool, call.input);
    rec.decision = Some(call.decision);
    rec.decided_by = Some(call.decided_by);
    rec.output_sha256 = Some(record::sha256_hex(call.output.as_bytes()));
    rec.is_error = Some(call.is_error);
    rec.duration_ms = Some(call.duration_ms);
    rec.intent_id = call.intent_id.map(str::to_string);
    emit(a, &rec);
}

pub fn record_denied(
    tool_use_id: &str,
    tool: &dyn crate::tools::Tool,
    input: &serde_json::Value,
    decided_by: &'static str,
    reason: &str,
) {
    let Some(a) = audit() else { return };
    let mut rec = base(a, Event::ToolDenied);
    fill_tool_fields(a, &mut rec, tool_use_id, tool, input);
    rec.decision = Some(Decision::Deny);
    rec.decided_by = Some(decided_by);
    rec.deny_reason = Some(record::clamp_summary(reason));
    emit(a, &rec);
}

/// dev-plan/77 M3. Written whatever `include_summary` says: the summary is
/// counts only, and a data-subject request needs the trail.
pub fn record_memory_forget(term_sha256: &str, files: usize, kmss: usize, purged: bool) {
    let Some(a) = audit() else { return };
    let mut rec = base(a, Event::MemoryForget);
    rec.input_sha256 = Some(term_sha256.to_string());
    rec.summary = Some(format!(
        "forgot {files} file(s) in {kmss} KMS{}",
        if purged { "; trash purged" } else { "" }
    ));
    emit(a, &rec);
}

pub fn record_folder_lock(keys: &[String], unnamed: bool) {
    folder_event(Event::FolderLock, keys, unnamed);
}

pub fn record_folder_release(keys: &[String], unnamed: bool) {
    folder_event(Event::FolderRelease, keys, unnamed);
}

fn folder_event(ev: Event, keys: &[String], unnamed: bool) {
    let Some(a) = audit() else { return };
    let mut rec = base(a, ev);
    rec.summary = Some(format!(
        "{} {}{}",
        crate::closed_folder::root().display(),
        keys.join(","),
        if unnamed { " +unnamed" } else { "" }
    ));
    emit(a, &rec);
}

pub fn decision_of(d: &crate::permissions::ApprovalDecision) -> Decision {
    match d {
        crate::permissions::ApprovalDecision::Allow => Decision::Allow,
        crate::permissions::ApprovalDecision::AllowForSession => Decision::AllowForSession,
        crate::permissions::ApprovalDecision::Deny => Decision::Deny,
    }
}

pub use record::ToolKind as AuditToolKind;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::actions::{ActionDescriptor, Effect, Target, Verb};
    use crate::policy::IntentRequirement as R;

    struct Broken;
    impl sink::AuditSink for Broken {
        fn name(&self) -> &'static str {
            "broken"
        }
        fn write(&self, _: &str) -> Result<(), String> {
            Err("disk full".into())
        }
    }

    fn registered(sink: Box<dyn sink::AuditSink>) -> Registered {
        Registered {
            sink,
            dropped: AtomicU64::new(0),
        }
    }

    fn desc(verb: Verb) -> ActionDescriptor {
        ActionDescriptor {
            tool: "x".into(),
            verb,
            target: Target::Unknown,
            inside_workspace: None,
            external: None,
            command: None,
            browser: false,
        }
    }

    #[test]
    fn only_listed_kinds_are_required() {
        let read = desc(Verb::Read);
        let del = desc(Verb::Delete);
        let send = desc(Verb::Send);
        assert!(!intent_required(&[], &del, None, true, "Bash"));
        assert!(intent_required(
            &[R::Irreversible],
            &del,
            None,
            false,
            "Bash"
        ));
        assert!(intent_required(
            &[R::Irreversible],
            &send,
            None,
            false,
            "mail__send"
        ));
        assert!(!intent_required(
            &[R::Irreversible],
            &read,
            None,
            true,
            "Read"
        ));
        assert!(intent_required(&[R::Ask], &read, None, true, "Read"));
        assert!(intent_required(
            &[R::Ask],
            &read,
            Some(Effect::Ask),
            false,
            "Read"
        ));
        assert!(!intent_required(
            &[R::Ask],
            &del,
            Some(Effect::Allow),
            false,
            "Bash"
        ));
    }

    #[tokio::test]
    async fn a_failing_sink_fails_a_required_write_and_counts_a_drop() {
        let dir = tempfile::tempdir().unwrap();
        let ok = registered(Box::new(file::FileSink::new(
            dir.path().join("a.jsonl").display().to_string(),
        )));
        assert!(emit_required(std::slice::from_ref(&ok), "{}").await.is_ok());
        let sinks = vec![ok, registered(Box::new(Broken))];
        let err = emit_required(&sinks, "{}").await.unwrap_err();
        assert!(err.contains("broken sink: disk full"), "{err}");
        assert_eq!(sinks[1].dropped.load(Ordering::Relaxed), 1);
        assert!(emit_required(&[], "{}").await.is_err());
    }

    #[test]
    fn cloud_owner_ignores_blank() {
        assert_eq!(
            cloud_owner(Some(" a@b.co ".into())).as_deref(),
            Some("a@b.co")
        );
        assert_eq!(cloud_owner(Some("  ".into())), None);
        assert_eq!(cloud_owner(None), None);
    }

    #[test]
    fn intent_ids_match_the_schema_pattern() {
        let id = new_intent_id();
        assert_eq!(id.len(), 18);
        assert!(id[2..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }
}
