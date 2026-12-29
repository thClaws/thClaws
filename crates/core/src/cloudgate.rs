//! Text from a document collection its owner closed to cloud AI goes only to
//! models this box runs itself.
//!
//! The AI Server Suite flags every MCP result with
//! `_meta["aiserver/cloud_ok"]` (true only when every collection used is open)
//! and `_meta["aiserver/collections"]`. From a Suite server a missing flag
//! counts as closed. A closed result is fenced with [`MARK`]; the mark is saved
//! with the session, so the rule follows the text through a reopen, compaction
//! and hand-offs to sub-agents and teammates. [`Gated`] wraps every provider and
//! refuses any request that carries the mark to a model not listed in
//! `localModels` / `THCLAWS_LOCAL_MODELS` — "local" is the box's own list, never
//! guessed from a model name.

use crate::error::{Error, Result};
use crate::providers::{EventStream, ModelInfo, Provider, StreamRequest};
use crate::types::{ContentBlock, Message, ToolResultContent};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::{Arc, RwLock};

pub const MARK: &str = "⟦closed collection: local models only⟧";
const ENV: &str = "THCLAWS_LOCAL_MODELS";

static LOCAL: RwLock<Vec<String>> = RwLock::new(Vec::new());

pub fn set_local_models(models: &[String]) {
    if let Ok(mut g) = LOCAL.write() {
        *g = models
            .iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect();
    }
}

pub fn is_local(model: &str) -> bool {
    let model = model.trim();
    if model.is_empty() {
        return false;
    }
    if let Some(n) = model.strip_prefix("litellm/") {
        if crate::aiserver::box_lists_local() {
            return crate::aiserver::local_models().iter().any(|m| m == n);
        }
    }
    // A hand-set self-hosted name (Ollama, LM Studio, vLLM, llama.cpp) counts
    // only while its server is on this machine.
    if !runs_here(model) {
        return false;
    }
    let env_hit = std::env::var(ENV)
        .map(|v| v.split(',').any(|m| m.trim() == model))
        .unwrap_or(false);
    let box_hit = model
        .strip_prefix("litellm/")
        .is_some_and(|n| crate::aiserver::local_models().iter().any(|m| m == n));
    env_hit
        || box_hit
        || LOCAL
            .read()
            .map(|g| g.iter().any(|m| m == model))
            .unwrap_or(false)
}

/// Whether this program could reach any cloud model: a gateway key, a key for
/// a hosted provider, or a self-hosted runtime set to another machine. When
/// none, closed text can't leave, so a folder locks without asking. Getting
/// this wrong only locks a folder without a question: the lock still refuses
/// a cloud model added later.
pub fn cloud_reachable() -> bool {
    use crate::providers::ProviderKind as K;
    if crate::providers::thclaws_gateway::has_access_key() {
        return true;
    }
    // an org gateway (SiS and the like) is off this box unless it is loopback
    if let Some(g) = crate::policy::active()
        .and_then(|p| p.policy.policies.gateway.as_ref())
        .filter(|g| g.enabled)
    {
        if !is_loopback_url(&g.url) {
            return true;
        }
    }
    K::ALL.iter().any(|k| match k {
        K::LiteLlm => {
            !crate::aiserver::box_lists_local()
                && std::env::var("LITELLM_BASE_URL")
                    .ok()
                    .is_some_and(|u| !u.trim().is_empty() && !is_loopback_url(&u))
        }
        K::Ollama | K::OllamaAnthropic | K::LMStudio | K::VLlm | K::LlamaCpp | K::OpenAICompat => {
            self_hosted_base(*k).is_some_and(|(var, default)| !base_is_loopback(var, default))
        }
        _ => k.api_key_env().is_some() && k.has_key_available(),
    })
}

fn self_hosted_base(kind: crate::providers::ProviderKind) -> Option<(&'static str, &'static str)> {
    use crate::providers::ProviderKind as K;
    Some(match kind {
        K::Ollama | K::OllamaAnthropic => ("OLLAMA_BASE_URL", "http://localhost:11434"),
        K::LMStudio => ("LMSTUDIO_BASE_URL", "http://localhost:1234"),
        K::VLlm => ("VLLM_BASE_URL", "http://localhost:8000"),
        K::LlamaCpp => ("LLAMACPP_BASE_URL", "http://localhost:8080"),
        K::OpenAICompat => ("OPENAI_COMPAT_BASE_URL", "http://localhost:8000/v1"),
        _ => return None,
    })
}

fn runs_here(model: &str) -> bool {
    match crate::providers::ProviderKind::detect(model).and_then(self_hosted_base) {
        Some((var, default)) => base_is_loopback(var, default),
        None => true,
    }
}

fn base_is_loopback(var: &str, default: &str) -> bool {
    let base = std::env::var(var)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default.to_string());
    is_loopback_url(&base)
}

/// True when nothing thClaws itself holds leads off this machine: no key, no
/// gateway, no self-hosted server at another address.
pub fn no_off_box_provider() -> bool {
    use crate::providers::ProviderKind as K;
    let Ok(cfg) = crate::config::AppConfig::load() else {
        return false;
    };
    K::display_ordered().into_iter().all(|k| {
        if !crate::providers::kind_is_reachable(&cfg, k) {
            return true;
        }
        if crate::providers::thclaws_gateway::for_kind(&cfg, k).is_some() {
            return false;
        }
        match k {
            K::Ollama | K::OllamaAnthropic => runs_here("ollama/x"),
            K::LMStudio => runs_here("lmstudio/x"),
            K::VLlm => runs_here("vllm/x"),
            K::LlamaCpp => runs_here("llamacpp/x"),
            K::OpenAICompat => runs_here("oai/x"),
            K::LiteLlm => std::env::var("LITELLM_BASE_URL").is_ok_and(|u| is_loopback_url(&u)),
            // the Claude subscription's own program
            K::AgentSdk => std::env::var_os("PATH").is_none_or(|p| {
                !std::env::split_paths(&p)
                    .any(|d| d.join("claude").is_file() || d.join("claude.exe").is_file())
            }),
            _ => false,
        }
    })
}

fn is_loopback_url(url: &str) -> bool {
    // read the address the way the HTTP client reads it
    let url = if url.contains("://") {
        url.to_string()
    } else {
        format!("http://{url}")
    };
    let Ok(u) = reqwest::Url::parse(&url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").trim_matches(['[', ']']);
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| {
            let ip = ip.to_canonical();
            ip.is_loopback() || ip.is_unspecified()
        })
}

pub fn is_suite_server(server_info_name: &str) -> bool {
    server_info_name.starts_with("aiserver")
}

/// `Some(collections)` when an MCP `tools/call` result must stay local.
pub fn closed_collections(result: &Value, from_suite: bool) -> Option<Vec<String>> {
    let meta = result.get("_meta");
    let flag = meta.and_then(|m| m.get("aiserver/cloud_ok"));
    if flag.is_none() && !from_suite {
        return None;
    }
    if flag.and_then(Value::as_bool) == Some(true) {
        return None;
    }
    Some(
        meta.and_then(|m| m.get("aiserver/collections"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

pub fn fence(collections: &[String], text: &str) -> String {
    if collections.is_empty() {
        format!("{MARK}\n{text}")
    } else {
        format!("{MARK} [{}]\n{text}", collections.join(", "))
    }
}

/// [`fence`], but after a leading `---` frontmatter block, so memory and KMS
/// pages still parse.
pub fn fence_body(collections: &[String], text: &str) -> String {
    if let Some(rest) = text.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---\n") {
            let (head, body) = rest.split_at(end + "\n---\n".len());
            return format!("---\n{head}{}", fence(collections, body));
        }
    }
    fence(collections, text)
}

/// A KMS search result that names a page or source holding closed text is
/// fenced too, so the chat that searched is marked like one that read it.
pub fn mark_kms_search(root: &std::path::Path, result: String) -> String {
    let mut colls: Vec<String> = Vec::new();
    let mut hit = false;
    let mut unnamed = false;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let Some(stem) = p.file_stem().and_then(|x| x.to_str()) else {
                continue;
            };
            if !result.contains(stem) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else {
                continue;
            };
            if text.contains(MARK) {
                hit = true;
                unnamed |= !marks_named(&text);
                for c in collections_in(&text) {
                    if !colls.contains(&c) {
                        colls.push(c);
                    }
                }
            }
        }
    }
    if hit {
        cover(&colls, unnamed, result)
    } else {
        result
    }
}

/// `text` with a mark that names all of `collections` (and stays unnamed when
/// `unnamed`). A mark already in it counts only when it covers everything: a
/// text that shows one collection's mark and holds another's text would be
/// freed when only the first is opened.
pub fn cover(collections: &[String], unnamed: bool, text: String) -> String {
    let have = collections_in(&text);
    let missing = collections.iter().any(|c| !have.contains(c));
    let text = if missing {
        fence(collections, &text)
    } else {
        text
    };
    if (unnamed && marks_named(&text)) || !text.contains(MARK) {
        fence(&[], &text)
    } else {
        text
    }
}

/// Part of a text that holds closed text is closed too, even when the part
/// cut out of it (a section, a line, a later page) no longer shows the mark.
pub fn mark_part(whole: &str, part: String) -> String {
    if whole.contains(MARK) {
        cover(&collections_in(whole), !marks_named(whole), part)
    } else {
        part
    }
}

/// Names go into lists every chat sees (knowledge bases, pages, the change
/// log, team members) and cannot carry a mark. In a marked chat a new name is
/// either words the user typed or a neutral one ([`is_neutral_name`]); any
/// other name could restate closed text, paraphrased or not. Returns what the
/// model reads when the call is refused.
pub fn closed_name(messages: &[Message], tool: &str, input: &Value) -> Option<String> {
    let fields: &[&str] = match tool {
        "KmsCreate" | "SpawnTeammate" => &["name", "role"],
        "KmsWrite" | "KmsAppend" => &["page"],
        // the entry's name is its file name and its line in MEMORY.md
        "MemoryWrite" | "MemoryAppend" => &["name"],
        "KmsWriteSource" => &["url"],
        "TeamCreate" => &["name", "description", "agents"],
        _ => return None,
    };
    let mut named = Vec::new();
    for f in fields {
        if let Some(v) = input.get(*f) {
            // a teammate's `prompt` is not listed anywhere; name and role are
            let v = match v {
                Value::Array(a) => Value::Array(
                    a.iter()
                        .map(|m| serde_json::json!([m.get("name"), m.get("role")]))
                        .collect(),
                ),
                other => other.clone(),
            };
            let mut s = Vec::new();
            collect_strings(&v, &mut s);
            named.extend(s.into_iter().map(str::to_string));
        }
    }
    let mut typed = String::new();
    for m in messages
        .iter()
        .filter(|m| m.role == crate::types::Role::User)
    {
        for b in &m.content {
            if let ContentBlock::Text { text, .. } = b {
                if !text.contains(MARK) {
                    typed.push_str(text);
                    typed.push('\n');
                }
            }
        }
    }
    let plain = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && !"-_./:\"'".contains(*c))
            .flat_map(char::to_lowercase)
            .collect()
    };
    let typed = plain(&typed);
    named
        .iter()
        .filter(|n| !n.trim().is_empty())
        .any(|n| !is_neutral_name(n) && !typed.contains(&plain(n)))
        .then(|| {
            "Not done: in this chat a new name, role or description must be words the user \
             typed or a neutral one such as note-1, kb-2, member-1 or researcher, because every \
             chat sees names and this chat holds documents whose owner keeps them away from \
             cloud AI. Use a neutral name, or ask the user to type one."
                .to_string()
        })
}

/// Remembering must keep working in a marked chat, so a memory entry whose
/// name the user did not type gets a neutral one (the same for the same name)
/// instead of a refusal. An entry that is there already keeps its name.
pub fn neutral_entry(tool: &str, input: &mut Value) -> bool {
    if !matches!(tool, "MemoryWrite" | "MemoryAppend") {
        return false;
    }
    let Some(name) = input.get("name").and_then(Value::as_str) else {
        return false;
    };
    let there = crate::memory::MemoryStore::default_path()
        .map(crate::memory::MemoryStore::new)
        .is_some_and(|s| s.get(name).is_some());
    if !there {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut h);
        input["name"] = format!("note-{:04}", h.finish() % 10_000).into();
    }
    true
}

/// A name that says nothing: one generic word, optionally a number.
pub fn is_neutral_name(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "note",
        "notes",
        "page",
        "kb",
        "base",
        "source",
        "doc",
        "draft",
        "summary",
        "task",
        "team",
        "member",
        "agent",
        "worker",
        "helper",
        "assistant",
        "lead",
        "researcher",
        "writer",
        "reviewer",
        "coder",
        "tester",
        "planner",
        "analyst",
        "editor",
    ];
    let n = name.trim().to_lowercase();
    let n = n.strip_suffix(".md").unwrap_or(&n);
    let word = n.trim_end_matches(|c: char| c.is_ascii_digit());
    let word = word.trim_end_matches(['-', '_', ' ']);
    let digits = &n[word.len()..].trim_start_matches(['-', '_', ' ']);
    WORDS.contains(&word) && digits.len() <= 4 && digits.chars().all(|c| c.is_ascii_digit())
}

pub fn collections_in(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, _) in text.match_indices(MARK) {
        let rest = &text[i + MARK.len()..];
        let Some(list) = rest.strip_prefix(" [").and_then(|r| r.split_once(']')) else {
            continue;
        };
        for c in list.0.split(", ").filter(|c| !c.is_empty()) {
            if !out.iter().any(|o| o == c) {
                out.push(c.to_string());
            }
        }
    }
    out
}

pub fn messages_marked(messages: &[Message]) -> bool {
    messages.iter().any(message_marked)
}

pub fn message_marked(m: &Message) -> bool {
    m.content.iter().any(|b| match b {
        ContentBlock::Text { text, .. } => text.contains(MARK),
        ContentBlock::Thinking { content, .. } => content.contains(MARK),
        ContentBlock::ToolResult { content, .. } => content.to_text().contains(MARK),
        ContentBlock::ToolUse { input, .. } => input.to_string().contains(MARK),
        _ => serde_json::to_string(b)
            .map(|s| s.contains(MARK))
            .unwrap_or(false),
    })
}

fn names(collections: &[String]) -> String {
    if collections.is_empty() {
        "ที่ปิดไว้".to_string()
    } else {
        collections
            .iter()
            .map(|c| {
                if crate::closed_folder::is_key(c) {
                    "ในโฟลเดอร์ที่ล็อกไว้".to_string()
                } else {
                    format!("\"{}\"", c.rsplit('/').next().unwrap_or(c))
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// What the user reads when a chat that holds closed text is sent to `model`.
pub fn refusal(model: &str, collections: &[String]) -> String {
    if let Some(m) = unreachable_box(model) {
        return m;
    }
    with_hint(format!(
        "แชตนี้มีข้อมูลจากคลัง {} ซึ่งเจ้าของไม่ให้ส่งไป AI บนคลาวด์ จึงใช้ {} ต่อไม่ได้ \
         ใช้โมเดลในเครื่องต่อ หรือเปิดแชตใหม่",
        names(collections),
        shown_model(model)
    ))
}

fn shown_model(model: &str) -> &str {
    model
        .strip_prefix("litellm/")
        .or_else(|| model.rsplit_once('/').map(|(_, m)| m))
        .unwrap_or(model)
}

/// A box model refused only because the box couldn't say it is local: the
/// usual "choose a local model" would be wrong advice.
fn unreachable_box(model: &str) -> Option<String> {
    (model.starts_with("litellm/") && crate::aiserver::box_unreadable()).then(|| {
        "ติดต่อ AI Server ไม่ได้ จึงยังใช้เอกสารนี้ไม่ได้ ลองใหม่อีกครั้ง หรือแจ้งผู้ดูแล \
         (ส่งไป AI บนคลาวด์ไม่ได้จนกว่าจะยืนยันได้ว่าโมเดลอยู่ในเครื่อง)"
            .to_string()
    })
}

fn with_hint(msg: String) -> String {
    match crate::aiserver::upgrade_hint() {
        Some(h) => format!("{msg} ({h})"),
        None => msg,
    }
}

/// Whether an error text is one of this gate's refusals.
pub fn is_refusal(err: &str) -> bool {
    err.contains("ส่งไป AI บนคลาวด์")
}

/// The chat itself is clean, but saved memory or instructions loaded into
/// every chat hold closed text.
pub fn memory_refusal(model: &str, collections: &[String], system: &str) -> String {
    if let Some(m) = unreachable_box(model) {
        return m;
    }
    let entries = marked_entries(system);
    let what = if entries.is_empty() {
        "ความจำหรือรายการงานที่บันทึกไว้".to_string()
    } else {
        format!("ความจำ {}", entries.join(", "))
    };
    format!(
        "{what} มีข้อมูลจากคลัง {} ซึ่งเจ้าของไม่ให้ส่งไป AI บนคลาวด์ และความจำถูกส่งไปกับทุกแชต \
         จึงใช้ {} ไม่ได้ ใช้โมเดลในเครื่อง หรือลบความจำนี้ในหน้าความจำ",
        names(collections),
        shown_model(model)
    )
}

/// Names of the saved-memory entries in `system` that hold a mark: the
/// nearest `### name` / `## name` heading above each mark.
fn marked_entries(system: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let heading = |l: &str| {
        let t = l.trim_start();
        t.strip_prefix("### ")
            .or_else(|| t.strip_prefix("## "))
            .map(str::trim)
            .filter(|h| !h.is_empty() && *h != "Index" && h.chars().count() <= 60)
            .map(str::to_string)
    };
    for (i, _) in system.match_indices(MARK) {
        // A fenced entry starts right under the mark; otherwise the mark
        // sits inside the entry whose heading is above it.
        let head = system[i..]
            .lines()
            .nth(1)
            .and_then(heading)
            .or_else(|| system[..i].lines().rev().find_map(heading));
        if let Some(h) = head {
            let h = format!("\"{h}\"");
            if !out.contains(&h) {
                out.push(h);
            }
        }
    }
    out
}

/// What a non-local model gets in place of a closed tool result. It names no
/// collection.
pub const MODEL_NOTICE: &str = "This result holds text from a closed collection whose owner keeps \
it away from cloud AI, so it can't be shown to you. Tell the user the answer needs a local model, and do \
not guess what the documents say.";

const NOTICE_PREFIX: &str = "ไม่ได้แสดงผลนี้ให้ ";

/// The user notice [`screen`] put in a tool result event, for surfaces that
/// otherwise show only a tick (terminal, `-p`).
pub fn closed_notice(output: &std::result::Result<String, String>) -> Option<&str> {
    output
        .as_ref()
        .ok()
        .map(String::as_str)
        .filter(|o| o.starts_with(NOTICE_PREFIX))
}

/// Replaces a closed tool result before a non-local `model` can see it.
/// Returns the screened result and, when screened, the notice for the user.
pub fn screen<E: std::fmt::Display>(
    model: &str,
    result: std::result::Result<ToolResultContent, E>,
) -> (std::result::Result<ToolResultContent, E>, Option<String>) {
    let text = match &result {
        Ok(c) => c.to_text(),
        // the tool's own error text can quote a document
        Err(e) => e.to_string(),
    };
    if !text.contains(MARK) || is_local(model) {
        return (result, None);
    }
    let user = with_hint(format!(
        "{NOTICE_PREFIX}{model}: มาจากเอกสารในคลัง {} ซึ่งเจ้าของไม่อนุญาตให้ส่งไป \
         AI บนคลาวด์ เลือกโมเดลที่รันในเครื่องนี้เพื่อให้ตอบจากเอกสารนี้ได้",
        names(&collections_in(&text))
    ));
    (
        Ok(ToolResultContent::Text(MODEL_NOTICE.to_string())),
        Some(user),
    )
}

/// Text an agent in a marked chat hands to another agent carries the mark too.
pub fn mark_handoff(tool: &str, input: &mut Value, collections: &[String]) {
    let fields: &[&str] = match tool {
        crate::subagent::TOOL_NAME | "SpawnTeammate" => &["prompt"],
        "SendMessage" => &["text", "content"],
        "TeamTaskCreate" | "TaskCreate" => &["description"],
        "TaskUpdate" => &["description", "subject"],
        "TeamTaskComplete" => &["summary"],
        "TeamTaskReview" => &["note"],
        "MemoryWrite" | "MemoryAppend" | "KmsWrite" | "KmsAppend" | "KmsWriteSource" => {
            &["content"]
        }
        "KmsEdit" => &["new"],
        "TeamCreate" => &[],
        "Skill" => &["task"],
        // A workflow's arguments, inline script and prompt come from this
        // chat: the run counts as closed from its first worker.
        "TodoWrite" | "WorkflowRun" => {
            if let Some(obj) = input.as_object_mut() {
                obj.insert(TODO_CLOSED_KEY.into(), serde_json::json!(collections));
            }
            return;
        }
        _ => return,
    };
    let Some(obj) = input.as_object_mut() else {
        return;
    };
    // the team file keeps every member's first instructions
    if tool == "TeamCreate" {
        if let Some(Value::Array(a)) = obj.get_mut("agents") {
            for m in a {
                if let Some(Value::String(s)) = m.get_mut("prompt") {
                    *s = cover(collections, false, std::mem::take(s));
                }
            }
        }
        return;
    }
    for f in fields {
        if let Some(Value::String(s)) = obj.get_mut(*f) {
            let have = collections_in(s);
            if !s.contains(MARK) || collections.iter().any(|c| !have.contains(c)) {
                *s = fence_body(collections, s);
            }
        }
    }
}

/// Set on a `TodoWrite` input from a marked chat: the list is shown to every
/// later chat in the folder, so the file carries the mark.
pub const TODO_CLOSED_KEY: &str = "_closed_collections";

/// Times a sub-agent handed back text from a marked history, with the
/// collections: a caller that rewrites results (a workflow script) compares
/// before and after, since the mark may not survive the rewrite.
static HANDBACKS: RwLock<(u64, Vec<String>)> = RwLock::new((0, Vec::new()));

pub fn handbacks() -> u64 {
    HANDBACKS.read().map(|g| g.0).unwrap_or(0)
}

pub fn fence_since(before: u64, text: String) -> String {
    let (n, c) = HANDBACKS.read().map(|g| g.clone()).unwrap_or_default();
    if n == before {
        return text;
    }
    // A script can write the mark itself: it counts only when it names every
    // collection the workers handed back.
    let named = collections_in(&text);
    if text.starts_with(MARK) && !c.is_empty() && c.iter().all(|x| named.contains(x)) {
        return text;
    }
    fence(&c, &text)
}

/// A finished worker's saved answer, replayed when a stopped workflow is
/// resumed: it counts like the live hand-back it stands for.
pub fn note_replayed(text: &str) {
    if text.contains(MARK) {
        note_closed_run(&serde_json::json!({ (TODO_CLOSED_KEY): collections_in(text) }));
    }
}

/// A workflow started from a marked chat (see `mark_handoff`): counts as a
/// hand-back before its first worker, so every worker prompt is fenced.
pub fn note_closed_run(input: &Value) {
    let Some(c) = input.get(TODO_CLOSED_KEY).and_then(Value::as_array) else {
        return;
    };
    if let Ok(mut g) = HANDBACKS.write() {
        g.0 += 1;
        for x in c.iter().filter_map(Value::as_str) {
            if !g.1.iter().any(|y| y == x) {
                g.1.push(x.to_string());
            }
        }
    }
}

pub fn mark_handback(history: &[Message], text: String) -> String {
    if !messages_marked(history) {
        return text;
    }
    let c = collections_in_messages(history);
    if let Ok(mut g) = HANDBACKS.write() {
        g.0 += 1;
        for x in &c {
            if !g.1.contains(x) {
                g.1.push(x.clone());
            }
        }
    }
    fence(&c, &text)
}

pub fn collections_in_messages(messages: &[Message]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in messages.iter().filter(|m| message_marked(m)) {
        let s = serde_json::to_string(m).unwrap_or_default();
        for c in collections_in(&s) {
            if !out.contains(&c) {
                out.push(c);
            }
        }
    }
    out
}

/// Compaction must not drop the mark while keeping text derived from it: if
/// `before` was marked and `after` is not, `after` gets the mark back.
pub fn keep_mark(before: &[Message], after: &mut Vec<Message>) {
    Snapshot::of(before).restore(after);
}

/// Marks a chat whose prompt carried closed text (saved memory, todos). The
/// note goes on this turn's own message, which is not saved yet.
pub fn note_seen(system: &str, messages: &mut [Message]) {
    let have = collections_in_messages(messages);
    if messages_marked(messages) && collections_in(system).iter().all(|c| have.contains(c)) {
        return;
    }
    let note = ContentBlock::Text {
        text: fence(
            &collections_in(system),
            "Saved memory or todos shown to this chat held text from these collections.",
        ),
    };
    if let Some(m) = messages.iter_mut().rev().find(|m| {
        m.role == crate::types::Role::User
            && m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { .. }))
    }) {
        m.content.insert(0, note);
    }
}

pub struct Snapshot(Option<Vec<String>>);

impl Snapshot {
    pub fn of(messages: &[Message]) -> Self {
        Snapshot(messages_marked(messages).then(|| collections_in_messages(messages)))
    }

    pub fn restore(self, messages: &mut Vec<Message>) {
        let Some(c) = self.0 else { return };
        let have = collections_in_messages(messages);
        if messages_marked(messages) && c.iter().all(|x| have.contains(x)) {
            return;
        }
        let note = ContentBlock::Text {
            text: fence(
                &c,
                "Earlier messages in this chat held text from these collections.",
            ),
        };
        match messages.first_mut() {
            Some(m) if m.role == crate::types::Role::User => m.content.insert(0, note),
            _ => messages.insert(
                0,
                Message {
                    role: crate::types::Role::User,
                    content: vec![note],
                },
            ),
        }
    }
}

/// A chat saved before this engine marked closed text, that read documents
/// through a Suite document tool: which collections they came from is lost,
/// so the whole chat counts as closed (an unnamed mark is never freed). The
/// note lives only in memory; it is added again on every load.
pub fn mark_legacy(messages: &mut Vec<Message>) {
    let used_docs = messages.iter().any(|m| {
        m.content.iter().any(|b| match b {
            ContentBlock::ToolUse { name, .. } => is_suite_doc_tool(name),
            _ => false,
        })
    });
    if !used_docs || messages_marked(messages) {
        return;
    }
    let note = ContentBlock::Text {
        text: fence(
            &[],
            "This chat was saved before closed collections were marked and it read \
             documents from the AI Server, so it stays with local models.",
        ),
    };
    match messages.first_mut() {
        Some(m) if m.role == crate::types::Role::User => m.content.insert(0, note),
        _ => messages.insert(
            0,
            Message {
                role: crate::types::Role::User,
                content: vec![note],
            },
        ),
    }
}

/// A saved chat with unreadable lines, where the raw file still shows a mark
/// the readable messages lost: it stays closed.
pub fn mark_damaged(raw: &str, messages: &mut Vec<Message>) {
    if !messages_marked(messages) && raw.contains("closed collection") {
        messages.insert(
            0,
            Message {
                role: crate::types::Role::User,
                content: vec![ContentBlock::Text {
                    text: fence(&[], "Part of this saved chat could not be read."),
                }],
            },
        );
    }
}

fn is_suite_doc_tool(name: &str) -> bool {
    let tool = name.rsplit("__").next().unwrap_or(name);
    name.contains("__") && matches!(tool, "search_knowledge" | "read_document" | "list_sources")
}

/// Collections whose text a model has been given in this process. The Team
/// tab's output logs copy what the model answers, for any later chat to read.
static ANSWERED_FROM: RwLock<Vec<String>> = RwLock::new(Vec::new());
static LOG_MARKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_answering(collections: &[String]) {
    if let Ok(mut g) = ANSWERED_FROM.write() {
        if g.is_empty() {
            g.push(String::new());
        }
        for c in collections {
            if !g.contains(c) {
                g.push(c.clone());
            }
        }
    }
}

/// `s` as it goes into an output log: the mark first, once for every
/// collection that came up since the last write.
pub fn for_log(s: &str) -> std::borrow::Cow<'_, str> {
    let Ok(g) = ANSWERED_FROM.read() else {
        return s.into();
    };
    if LOG_MARKED.swap(g.len(), std::sync::atomic::Ordering::Relaxed) == g.len() {
        return s.into();
    }
    let c: Vec<String> = g.iter().filter(|c| !c.is_empty()).cloned().collect();
    format!("\n{}{s}", fence(&c, "")).into()
}

/// `s` as the engine saves it to a file of its own: marked when this process
/// has answered from closed documents, though `s` itself shows no mark.
pub fn for_file(s: &str) -> std::borrow::Cow<'_, str> {
    let Ok(g) = ANSWERED_FROM.read() else {
        return s.into();
    };
    if g.is_empty() {
        return s.into();
    }
    let c: Vec<String> = g.iter().filter(|c| !c.is_empty()).cloned().collect();
    cover(&c, false, s.to_string()).into()
}

pub struct Gated(pub Arc<dyn Provider>);

pub fn wrap(p: Arc<dyn Provider>) -> Arc<dyn Provider> {
    Arc::new(Gated(p))
}

#[async_trait]
impl Provider for Gated {
    async fn stream(&self, req: StreamRequest) -> Result<EventStream> {
        let in_chat = messages_marked(&req.messages);
        let in_memory = req.system.as_deref().is_some_and(|s| s.contains(MARK));
        if req.model.starts_with("litellm/") {
            crate::aiserver::refresh_local_models(in_chat || in_memory).await;
        }
        if in_chat || in_memory {
            let mut c = collections_in_messages(&req.messages);
            c.extend(collections_in(req.system.as_deref().unwrap_or("")));
            note_answering(&c);
        }
        // The folder rule: closed text sent to a model on this box locks the
        // folder; a cloud model is refused in a locked folder.
        if is_local(&req.model) {
            if in_chat || in_memory {
                let mut c = collections_in_messages(&req.messages);
                c.extend(collections_in(req.system.as_deref().unwrap_or("")));
                let named = marks_named(&serde_json::to_string(&req.messages).unwrap_or_default())
                    && req.system.as_deref().is_none_or(marks_named);
                if !crate::closed_folder::lock(&c, !named) {
                    return Err(Error::Refused(
                        "ใช้แชตนี้ต่อในโฟลเดอร์นี้ไม่ได้ เพราะแชตมีข้อความจากคลังที่เจ้าของไม่ให้ส่งไป AI บนคลาวด์ \
                         แต่เขียนไฟล์ล็อกในโฟลเดอร์นี้ไม่ได้ ตรวจสิทธิ์เขียนของโฟลเดอร์ .thclaws"
                            .into(),
                    ));
                }
            }
        } else if let Some(l) = crate::closed_folder::locked() {
            if !crate::closed_folder::reopened(&l).await {
                let names = crate::closed_folder::shown_names(&l).await;
                return Err(Error::Refused(crate::closed_folder::refusal(
                    &req.model, &names,
                )));
            }
        }
        if (in_chat || in_memory) && !is_local(&req.model) {
            let mut c = collections_in_messages(&req.messages);
            if let Some(s) = &req.system {
                for x in collections_in(s) {
                    if !c.contains(&x) {
                        c.push(x);
                    }
                }
            }
            let named = marks_named(&serde_json::to_string(&req.messages).unwrap_or_default())
                && req.system.as_deref().is_none_or(marks_named);
            if !(named && reopened(&c).await) {
                return Err(Error::Refused(if in_chat {
                    refusal(&req.model, &c)
                } else {
                    memory_refusal(&req.model, &c, req.system.as_deref().unwrap_or(""))
                }));
            }
        }
        self.0.stream(req).await
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        self.0.list_models().await
    }

    fn provider_session_id(&self) -> Option<String> {
        self.0.provider_session_id()
    }

    fn set_provider_session_id(&self, id: Option<String>) {
        self.0.set_provider_session_id(id)
    }
}

/// How a tool call can carry text off this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffBox {
    /// Stays on the box (file tools, the Suite's own MCP server).
    No,
    /// Search, fetch, cloud media, a shell: asks when its arguments repeat
    /// closed text or a telling detail from it.
    Match,
    /// Delivers to somebody (non-Suite MCP tools, a handed-over browser):
    /// asks on every call in a marked chat.
    Always,
}

/// Collections whose text a GUI shell has been handed through a tool call.
/// A shell is a web page that can't be asked to keep a mark, so once it holds
/// closed text it may not send anything off this machine.
static SHELL_SAW: RwLock<Vec<String>> = RwLock::new(Vec::new());

pub fn note_shell_result(text: &str) {
    if !text.contains(MARK) {
        return;
    }
    if let Ok(mut g) = SHELL_SAW.write() {
        if g.is_empty() {
            g.push(String::new());
        }
        for c in collections_in(text) {
            if !g.contains(&c) {
                g.push(c);
            }
        }
    }
}

/// The same for a chat a shell opens.
pub fn note_shell_messages(messages: &[Message]) {
    if messages_marked(messages) {
        note_shell_result(&fence(&collections_in_messages(messages), ""));
    }
}

/// What a shell saves, marked once it holds closed text.
pub fn from_shell(s: String) -> String {
    let c = match SHELL_SAW.read() {
        Ok(g) if !g.is_empty() => g
            .iter()
            .filter(|c| !c.is_empty())
            .cloned()
            .collect::<Vec<_>>(),
        _ => return s,
    };
    cover(&c, false, s)
}

/// What a GUI shell is told when it tries to send something off this machine
/// after it was handed closed text, or `None` when it may.
pub fn shell_refusal() -> Option<String> {
    let g = SHELL_SAW.read().ok()?;
    if g.is_empty() {
        return None;
    }
    let c: Vec<String> = g.iter().filter(|c| !c.is_empty()).cloned().collect();
    Some(format!(
        "ไม่ได้ส่ง: แอปนี้ได้รับข้อมูลจากคลัง {} ซึ่งเจ้าของไม่ให้ส่งไป AI บนคลาวด์ \
         จึงส่งข้อมูลออกนอกเครื่องหรือเรียก AI บนคลาวด์ไม่ได้จนกว่าจะเปิดโปรแกรมใหม่",
        names(&c)
    ))
}

pub fn off_box_kind(tool: &str) -> OffBox {
    if DELIVERING_TOOLS.contains(&tool) {
        OffBox::Always
    } else if OFF_BOX_TOOLS.contains(&tool) {
        OffBox::Match
    } else {
        OffBox::No
    }
}

pub const DELIVERING_TOOLS: &[&str] = &["BrowserHandoff"];

/// Built-in tools whose calls can carry text off this machine. MCP tools
/// answer for themselves: everything except the Suite's own server.
pub const OFF_BOX_TOOLS: &[&str] = &[
    "Bash",
    "FetchImages",
    "FilmGenerate",
    "ImageToImage",
    "ImageToVideo",
    "PaidFetch",
    "RenderSlides",
    "TextToImage",
    "TextToSpeech",
    "TextToVideo",
    "WatchVideo",
    "WebFetch",
    "WebScrape",
    "WebSearch",
    "YouTubeTranscript",
];

static ASK_ALWAYS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `closedCollections.askAlways`: ask before every off-box call in a marked
/// chat, whether or not its arguments match closed text.
pub fn set_ask_always(on: bool) {
    ASK_ALWAYS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Shortest run of closed text that counts as carried by a tool call. Spaces
/// are collapsed first, so it works for Thai, which has none between words.
const SHINGLE: usize = 24;

/// The closed text this chat holds, as hashed runs of [`SHINGLE`] characters.
#[derive(Default)]
pub struct Passages(
    std::collections::HashSet<u64>,
    std::collections::HashSet<String>,
);

fn normalized(s: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.extend(c.to_lowercase());
    }
    out
}

fn shingles(s: &str) -> impl Iterator<Item = u64> {
    use std::hash::{Hash, Hasher};
    let chars = normalized(s);
    let n = chars.len();
    (0..n.saturating_sub(SHINGLE - 1)).map(move |i| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        chars[i..i + SHINGLE].hash(&mut h);
        h.finish()
    })
}

fn closed_text(text: &str) -> Option<&str> {
    let i = text.find(MARK)?;
    let rest = &text[i..];
    Some(rest.split_once('\n').map(|(_, body)| body).unwrap_or(""))
}

impl Passages {
    pub fn from_messages(messages: &[Message]) -> Self {
        let mut set = std::collections::HashSet::new();
        let mut tokens = std::collections::HashSet::new();
        for m in messages {
            for b in &m.content {
                let text = match b {
                    ContentBlock::ToolResult { content, .. } => content.to_text(),
                    ContentBlock::Text { text, .. } if text.contains(MARK) => text.clone(),
                    _ => continue,
                };
                if let Some(body) = closed_text(&text) {
                    set.extend(shingles(body));
                    tokens.extend(telling(body));
                }
            }
        }
        Passages(set, tokens)
    }

    /// The chat plus closed text in its prompt (saved memory, todos).
    pub fn from_chat(messages: &[Message], system: &str) -> Self {
        let mut p = Self::from_messages(messages);
        if let Some(body) = closed_text(system) {
            p.0.extend(shingles(body));
            p.1.extend(telling(body));
        }
        p
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty() && self.1.is_empty()
    }

    /// A short piece of `input` that repeats closed text, for the question.
    pub fn sample(&self, input: &Value) -> Option<String> {
        let mut strings = Vec::new();
        collect_strings(input, &mut strings);
        for s in &strings {
            if let Some(t) = telling(s).find(|t| self.1.contains(t)) {
                return Some(t);
            }
        }
        for s in &strings {
            let chars = normalized(s);
            if let Some(i) = shingles(s).position(|h| self.0.contains(&h)) {
                let end = (i + 40).min(chars.len());
                let mut t: String = chars[i..end].iter().collect();
                if end < chars.len() {
                    t.push('…');
                }
                return Some(t);
            }
        }
        None
    }

    /// Whether any string in `input` repeats a run of closed text.
    pub fn carried_by(&self, input: &Value) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut strings = Vec::new();
        collect_strings(input, &mut strings);
        let decoded: Vec<String> = strings
            .iter()
            .filter(|s| s.contains('%'))
            .map(|s| {
                let s = s.replace('+', " ");
                String::from_utf8_lossy(&urlencoding::decode_binary(s.as_bytes())).into_owned()
            })
            .collect();
        strings.extend(decoded.iter().map(String::as_str));
        strings.iter().any(|s| {
            shingles(s).any(|h| self.0.contains(&h)) || telling(s).any(|t| self.1.contains(&t))
        })
    }
}

fn ascii_digit(c: char) -> Option<char> {
    match c {
        '0'..='9' => Some(c),
        '๐'..='๙' => char::from_digit(c as u32 - '๐' as u32, 10),
        _ => None,
    }
}

/// Short details a rewrite keeps: numbers of four or more digits (separators
/// and Thai digits ignored, plausible years skipped) and e-mail addresses.
fn telling(s: &str) -> impl Iterator<Item = String> + '_ {
    let mut out: Vec<String> = Vec::new();
    let mut run = String::new();
    let mut gap = 0usize;
    let flush = |run: &mut String, out: &mut Vec<String>| {
        let year = run.len() == 4
            && run
                .parse::<u32>()
                .is_ok_and(|y| (1900..2100).contains(&y) || (2443..2643).contains(&y));
        if run.len() >= 4 && !year {
            out.push(format!("#{run}"));
        }
        run.clear();
    };
    for c in s.chars() {
        if let Some(d) = ascii_digit(c) {
            run.push(d);
            gap = 0;
        } else if !run.is_empty() && matches!(c, ',' | '.' | '-' | ' ') && gap == 0 {
            gap = 1;
        } else {
            flush(&mut run, &mut out);
            gap = 0;
        }
    }
    flush(&mut run, &mut out);
    // The same numbers one by one: "7,384,500.00" is also 7384500, and
    // "48,250 61,900" is two amounts, not one long number.
    for w in s.split(|c: char| ascii_digit(c).is_none() && !matches!(c, ',' | '.')) {
        let w = w.trim_matches(|c| c == ',' || c == '.');
        let whole = match w.rsplit_once('.') {
            Some((a, b)) if b.chars().count() <= 2 => a,
            _ => w,
        };
        let digits: String = whole.chars().filter_map(ascii_digit).collect();
        // Round amounts (10,000 baht) are everywhere and tell nothing.
        let telling = digits.trim_end_matches('0').len() >= 3;
        let year = digits.len() == 4
            && digits
                .parse::<u32>()
                .is_ok_and(|y| (1900..2100).contains(&y) || (2443..2643).contains(&y));
        if digits.len() >= 4 && telling && !year {
            out.push(format!("#{digits}"));
        }
    }
    for w in s.split(|c: char| c.is_whitespace() || "<>()[]{},;\"'".contains(c)) {
        let w = w.trim_matches(|c: char| c == '.' || c == ':');
        if let Some((a, b)) = w.split_once('@') {
            if !a.is_empty() && b.contains('.') && !b.starts_with('.') {
                out.push(w.to_lowercase());
            }
        }
    }
    out.into_iter()
}

fn collect_strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

/// Whether this off-box call needs a person's yes in a marked chat.
pub fn needs_ask(kind: OffBox, passages: &Passages, input: &Value) -> bool {
    match kind {
        OffBox::No => false,
        OffBox::Always => true,
        OffBox::Match => {
            ASK_ALWAYS.load(std::sync::atomic::Ordering::Relaxed) || passages.carried_by(input)
        }
    }
}

/// Whether every named collection is open to cloud AI *now*, as the Suite's
/// RAG engine answers for this key (dgx, 27 Dec: `GET /v1/namespaces`). Any
/// doubt — no Suite, no answer, a name missing, no flag — is closed.
pub async fn reopened(collections: &[String]) -> bool {
    if collections.is_empty() {
        return false;
    }
    let Some(rag) = crate::aiserver::rag_url().await else {
        return false;
    };
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return false;
    };
    let mut rq = client.get(format!("{}/v1/namespaces", rag.trim_end_matches('/')));
    if let Some(k) = std::env::var("AISERVER_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
    {
        rq = rq.header("X-API-Key", k.trim());
    }
    let Ok(resp) = rq.send().await else {
        return false;
    };
    let Ok(v) = resp.json::<Value>().await else {
        return false;
    };
    all_open(&v, collections)
}

fn all_open(v: &Value, collections: &[String]) -> bool {
    let list = v
        .as_array()
        .or_else(|| v.get("namespaces").and_then(Value::as_array));
    let Some(list) = list else {
        return false;
    };
    collections.iter().all(|c| {
        list.iter().any(|e| {
            e.get("namespace")
                .and_then(Value::as_str)
                .is_some_and(|ns| {
                    ns == c.as_str()
                        || (crate::closed_folder::is_key(c)
                            && crate::closed_folder::key_of(ns) == *c)
                })
                && e.get("cloud_ok").and_then(Value::as_bool) == Some(true)
        })
    })
}

/// Whether every mark in `text` names its collections; an unnamed mark can
/// never be freed.
pub fn marks_named(text: &str) -> bool {
    text.match_indices(MARK)
        .all(|(i, _)| text[i + MARK.len()..].starts_with(" ["))
}

/// What the person is asked: what would be sent, where, and from which
/// collection.
pub fn ask_reason(
    tool: &str,
    collections: &[String],
    passages: &Passages,
    input: &Value,
) -> String {
    let what = match passages.sample(input) {
        Some(t) => format!("\"{t}\""),
        None => "ข้อมูลในการเรียกนี้".to_string(),
    };
    format!(
        "ส่งข้อความจากเอกสารที่ปิดไว้ออกนอกเครื่องไหม?\nจะส่ง {what} ไปที่ {}\n\
         มาจากคลัง {} ซึ่งเจ้าของไม่ให้ส่งไป AI บนคลาวด์",
        destination(tool, input),
        names(collections)
    )
}

/// Where an off-box call goes, in words a person knows: the web host, the
/// MCP server, or the tool.
fn destination(tool: &str, input: &Value) -> String {
    let mut strings = Vec::new();
    collect_strings(input, &mut strings);
    for s in &strings {
        if let Some(i) = s.find("://") {
            let host: String = s[i + 3..]
                .chars()
                .take_while(|c| !matches!(c, '/' | '?' | '#' | ' ' | '"' | '\'' | ':'))
                .collect();
            let host = host.rsplit('@').next().unwrap_or("").to_string();
            if !host.is_empty() {
                return host;
            }
        }
    }
    match tool.split_once("__") {
        Some((server, _)) => format!("MCP \"{server}\""),
        None => tool.to_string(),
    }
}

/// What the person reads, and what the model reads, when the call did not
/// run.
pub fn off_box_refusal(collections: &[String], denied: bool) -> (String, String) {
    let user = if denied {
        format!("ไม่ได้ส่ง: คุณเลือกไม่ส่งข้อความจากคลัง {}", names(collections))
    } else {
        format!(
            "ไม่ได้ส่ง: ไม่มีใครอนุมัติได้ในตอนนี้ จึงไม่ส่งข้อความจากคลัง {}",
            names(collections)
        )
    };
    let model = format!(
        "{user}\nBlocked: it did not run. Do not send that text off this machine in \
         another form; tell the user."
    );
    (user, model)
}

#[cfg(test)]
pub(crate) static TEST_LIST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn test_list_guard() -> std::sync::MutexGuard<'static, ()> {
    TEST_LIST.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
struct TestCounting;

#[cfg(test)]
#[async_trait]
impl Provider for TestCounting {
    async fn stream(&self, _req: StreamRequest) -> Result<EventStream> {
        use futures::StreamExt;
        Ok(
            futures::stream::iter(vec![Ok(crate::providers::ProviderEvent::MessageStop {
                stop_reason: None,
                usage: None,
            })])
            .boxed(),
        )
    }
}

#[cfg(test)]
pub(crate) fn test_counting() -> Arc<dyn Provider> {
    Arc::new(TestCounting)
}

#[cfg(test)]
pub(crate) fn test_req(model: &str, messages: Vec<Message>) -> StreamRequest {
    StreamRequest {
        model: model.into(),
        system: None,
        messages,
        tools: vec![],
        max_tokens: 100,
        thinking_budget: None,
        stream_chunk_timeout_override: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderEvent;
    use futures::StreamExt;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::TEST_LIST as LIST;

    struct Counting(Arc<AtomicUsize>);

    #[async_trait]
    impl Provider for Counting {
        async fn stream(&self, _req: StreamRequest) -> Result<EventStream> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(futures::stream::iter(vec![Ok(ProviderEvent::MessageStop {
                stop_reason: None,
                usage: None,
            })])
            .boxed())
        }
    }

    fn req(model: &str, messages: Vec<Message>) -> StreamRequest {
        StreamRequest {
            model: model.into(),
            system: None,
            messages,
            tools: vec![],
            max_tokens: 100,
            thinking_budget: None,
            stream_chunk_timeout_override: None,
        }
    }

    #[test]
    fn flags_decide_and_a_suite_without_a_flag_is_closed() {
        let open = json!({"_meta": {"aiserver/cloud_ok": true, "aiserver/collections": ["HR"]}});
        let closed =
            json!({"_meta": {"aiserver/cloud_ok": false, "aiserver/collections": ["HR", "Pay"]}});
        let bare = json!({"content": []});
        assert_eq!(closed_collections(&open, true), None);
        assert_eq!(
            closed_collections(&closed, false),
            Some(vec!["HR".into(), "Pay".into()])
        );
        assert_eq!(closed_collections(&bare, true), Some(vec![]));
        assert_eq!(closed_collections(&bare, false), None);
        let odd = json!({"_meta": {"aiserver/cloud_ok": "true"}});
        assert_eq!(closed_collections(&odd, false), Some(vec![]));
    }

    #[test]
    fn fence_round_trips_collection_names() {
        let t = fence(&["HR".into(), "Pay roll".into()], "secret");
        assert!(t.contains(MARK) && t.ends_with("\nsecret"));
        assert_eq!(
            collections_in(&t),
            vec!["HR".to_string(), "Pay roll".to_string()]
        );
        assert!(collections_in(&fence(&[], "x")).is_empty());
    }

    #[tokio::test]
    async fn a_marked_chat_reaches_only_listed_models() {
        let n = Arc::new(AtomicUsize::new(0));
        let g = wrap(Arc::new(Counting(n.clone())));
        let marked = vec![
            Message::user("q"),
            Message {
                role: crate::types::Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t".into(),
                    content: ToolResultContent::Text(fence(&["HR".into()], "CANARY")),
                    is_error: false,
                }],
            },
        ];
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        set_local_models(&["box/qwen-local".into()]);
        let err = g
            .stream(req("deepseek-flash", marked.clone()))
            .await
            .err()
            .unwrap();
        let msg = format!("{err}");
        assert!(msg.contains("HR") && !msg.contains("CANARY"), "{msg}");
        assert_eq!(n.load(Ordering::SeqCst), 0);
        assert!(g.stream(req("box/qwen-local", marked)).await.is_ok());
        assert!(g
            .stream(req("deepseek-flash", vec![Message::user("hi")]))
            .await
            .is_ok());
        assert_eq!(n.load(Ordering::SeqCst), 2);
        set_local_models(&[]);
    }

    #[test]
    fn a_cloud_model_gets_a_notice_without_names() {
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        set_local_models(&[]);
        let r: std::result::Result<ToolResultContent, String> =
            Ok(ToolResultContent::Text(fence(&["HR".into()], "CANARY")));
        let (out, user) = screen("deepseek-flash", r);
        let t = out.unwrap().to_text();
        assert!(!t.contains("CANARY") && !t.contains("HR") && !t.contains(MARK));
        assert!(user.unwrap().contains("HR"));
    }

    #[test]
    fn compaction_keeps_the_mark_when_it_drops_the_result() {
        let marked = vec![
            Message {
                role: crate::types::Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t".into(),
                    content: ToolResultContent::Text(fence(
                        &["HR".into()],
                        &"CANARY ".repeat(5000),
                    )),
                    is_error: false,
                }],
            },
            Message::assistant("The CANARY says yes."),
            Message::user("and then?"),
            Message::assistant("ok"),
        ];
        let out = crate::compaction::compact(&marked, 50);
        assert!(messages_marked(&out), "{out:?}");
        assert_eq!(collections_in_messages(&out), vec!["HR".to_string()]);
        let mut cleared = marked.clone();
        let _ = crate::compaction::clear_for_step_boundary(&mut cleared);
        assert!(messages_marked(&cleared));
    }

    #[test]
    fn handoffs_carry_the_mark() {
        let mut i = json!({"prompt": "summarise it", "agent": "x"});
        mark_handoff(crate::subagent::TOOL_NAME, &mut i, &["HR".into()]);
        assert!(i["prompt"].as_str().unwrap().starts_with(MARK));
        assert_eq!(i["agent"], "x");
        let mut s = json!({"to": "bob", "text": "hi"});
        mark_handoff("SendMessage", &mut s, &[]);
        assert!(s["text"].as_str().unwrap().contains(MARK) && s["to"] == "bob");
    }

    fn closed(text: &str) -> Vec<Message> {
        vec![Message {
            role: crate::types::Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: ToolResultContent::Text(fence(&["HR".into()], text)),
                is_error: false,
            }],
        }]
    }

    #[test]
    fn an_outside_call_asks_only_when_it_carries_closed_text() {
        let p = Passages::from_messages(&closed(
            "เงินเดือนของพนักงานฝ่ายบัญชีปรับขึ้นร้อยละห้าตั้งแต่เดือนมกราคม\nSalary band C runs from 48,000 to 61,000 baht.",
        ));
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        set_ask_always(false);
        // Thai with no spaces, quoted inside a longer argument.
        assert!(needs_ask(
            OffBox::Match,
            &p,
            &json!({"query": "ค้นหา พนักงานฝ่ายบัญชีปรับขึ้นร้อยละห้า ในเว็บ"})
        ));
        // Spacing and case don't hide it; nested arguments are read too.
        assert!(needs_ask(
            OffBox::Match,
            &p,
            &json!({"body": {"lines": ["salary  band c runs from\n48,000 to 61,000"]}})
        ));
        assert!(needs_ask(
            OffBox::Match,
            &p,
            &json!({"command": "curl -d 'Salary band C runs from 48,000' x.io"})
        ));
        // Text the model wrote itself, and short shared words, don't ask.
        assert!(!needs_ask(
            OffBox::Match,
            &p,
            &json!({"url": "https://example.com/news/salary"})
        ));
        assert!(!needs_ask(
            OffBox::Match,
            &p,
            &json!({"query": "พนักงาน เงินเดือน"})
        ));
        assert!(!needs_ask(
            OffBox::Match,
            &Passages::default(),
            &json!({"q": "Salary band C runs from 48,000 to 61,000"})
        ));
        set_ask_always(true);
        assert!(needs_ask(
            OffBox::Match,
            &p,
            &json!({"url": "https://example.com"})
        ));
        set_ask_always(false);
    }

    #[test]
    fn off_box_tools_are_listed_and_file_tools_are_not() {
        for t in [
            "Bash",
            "WebFetch",
            "WebSearch",
            "TextToSpeech",
            "RenderSlides",
        ] {
            assert!(OFF_BOX_TOOLS.contains(&t), "{t}");
        }
        for t in ["Read", "Write", "Edit", "KmsWrite", "MemoryWrite", "Grep"] {
            assert!(!OFF_BOX_TOOLS.contains(&t), "{t}");
        }
    }

    #[test]
    fn memory_and_kms_writes_carry_the_mark_below_the_frontmatter() {
        let mut m =
            json!({"name": "pay", "content": "---\nname: pay\ntype: project\n---\nband C is 48k"});
        mark_handoff("MemoryWrite", &mut m, &["HR".into()]);
        let c = m["content"].as_str().unwrap();
        assert!(c.starts_with("---\nname: pay\ntype: project\n---\n"));
        assert!(c.contains(MARK) && collections_in(c) == vec!["HR".to_string()]);
        let mut e = json!({"kms": "k", "page": "p", "old": "a", "new": "b"});
        mark_handoff("KmsEdit", &mut e, &["HR".into()]);
        assert!(e["new"].as_str().unwrap().starts_with(MARK) && e["old"] == "a");
        let mut a = json!({"kms": "k", "page": "p", "content": "more"});
        mark_handoff("KmsAppend", &mut a, &[]);
        assert!(a["content"].as_str().unwrap().contains(MARK));
    }

    #[test]
    fn a_kms_search_that_names_a_marked_page_is_fenced() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("pages")).unwrap();
        std::fs::write(
            d.path().join("pages/pay-bands.md"),
            fence(&["HR".into()], "band C"),
        )
        .unwrap();
        std::fs::write(d.path().join("pages/holidays.md"), "open text").unwrap();
        let open = mark_kms_search(d.path(), "pages/holidays.md: open text".into());
        assert!(!open.contains(MARK));
        let hit = mark_kms_search(d.path(), "pages/pay-bands.md: band C".into());
        assert!(hit.starts_with(MARK) && collections_in(&hit) == vec!["HR".to_string()]);
    }

    #[test]
    fn rewritten_text_still_asks_on_its_numbers_and_addresses() {
        let p = Passages::from_messages(&closed(
            "สมชาย ใจดี เงินเดือน 85,000 บาท เลขบัตร 1-2345-67890-12-3 อีเมล somchai@corp.co.th ปี 2026",
        ));
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        set_ask_always(false);
        let ask = |v: Value| needs_ask(OffBox::Match, &p, &v);
        assert!(ask(json!({"query": "Somchai salary 85000 THB"})));
        assert!(ask(json!({"query": "เงินเดือน ๘๕,๐๐๐"})));
        assert!(ask(json!({"command": "echo 1234567890123 | base64"})));
        assert!(ask(json!({"to": "Somchai@Corp.co.th"})));
        // A year and short numbers are not telling on their own.
        assert!(!ask(json!({"query": "salary survey 2026 top 10"})));
        // Delivering tools always ask; on-box tools never do.
        assert!(needs_ask(OffBox::Always, &Passages::default(), &json!({})));
        assert!(!needs_ask(OffBox::No, &p, &json!({"q": "85,000"})));
        assert_eq!(off_box_kind("BrowserHandoff"), OffBox::Always);
        assert_eq!(off_box_kind("WebSearch"), OffBox::Match);
        assert_eq!(off_box_kind("Read"), OffBox::No);
    }

    #[test]
    fn a_page_is_freed_only_when_every_collection_is_open_now() {
        let v = json!([
            {"namespace": "hr/pay", "cloud_ok": true},
            {"namespace": "hr/staff", "cloud_ok": false},
            {"namespace": "ops/manuals"}
        ]);
        assert!(all_open(&v, &["hr/pay".into()]));
        assert!(!all_open(&v, &["hr/pay".into(), "hr/staff".into()]));
        assert!(!all_open(&v, &["ops/manuals".into()]));
        assert!(!all_open(&v, &["gone/x".into()]));
        assert!(all_open(
            &json!({"namespaces": [{"namespace": "a/b", "cloud_ok": true}]}),
            &["a/b".into()]
        ));
        assert!(!all_open(&json!({"error": "no"}), &["a/b".into()]));
        assert!(marks_named(&fence(&["hr/pay".into()], "x")));
        assert!(!marks_named(&format!(
            "{}\n{}",
            fence(&["hr/pay".into()], "x"),
            fence(&[], "y")
        )));
    }

    #[tokio::test]
    async fn memory_with_closed_text_is_named_as_memory() {
        let g = wrap(Arc::new(Counting(Arc::new(AtomicUsize::new(0)))));
        let mut r = req("oai/cloud-x", vec![Message::user("hi")]);
        r.system = Some(format!("memory:\n{}", fence(&["hr/pay".into()], "band C")));
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        set_local_models(&[]);
        let Err(e) = g.stream(r).await else {
            panic!("sent")
        };
        let e = e.to_string();
        assert!(e.contains("ความจำ") && e.contains("\"pay\""), "{e}");
        assert!(!e.starts_with("config error"), "{e}");
    }

    #[test]
    fn a_sub_agent_hands_back_marked_text_fenced() {
        let marked = vec![Message {
            role: crate::types::Role::User,
            content: vec![ContentBlock::Text {
                text: fence(&["hr/pay".into()], "CANARY 85,000"),
            }],
        }];
        let before = handbacks();
        let out = mark_handback(&marked, "summary: 85,000".into());
        assert!(out.starts_with(MARK) && out.contains("hr/pay"), "{out}");
        assert!(fence_since(before, "rewritten by a script".into()).starts_with(MARK));
        let clean = vec![Message {
            role: crate::types::Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }];
        assert_eq!(mark_handback(&clean, "ok".into()), "ok");
    }

    #[test]
    fn a_todo_write_from_a_marked_chat_is_tagged() {
        let mut input = json!({"todos": [{"content": "pay 85,000", "status": "pending"}]});
        mark_handoff("TodoWrite", &mut input, &["hr/pay".into()]);
        assert_eq!(input[TODO_CLOSED_KEY], json!(["hr/pay"]));
    }

    #[test]
    fn an_old_chat_that_read_suite_documents_is_closed() {
        let tool = |name: &str| Message {
            role: crate::types::Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "t1".into(),
                name: name.into(),
                input: json!({}),
                thought_signature: None,
            }],
        };
        let mut docs = vec![tool("aiserver-rag__search_knowledge")];
        mark_legacy(&mut docs);
        assert!(messages_marked(&docs) && !marks_named(&serde_json::to_string(&docs).unwrap()));
        let mut other = vec![tool("Read")];
        mark_legacy(&mut other);
        assert!(!messages_marked(&other));
    }

    #[test]
    fn a_refusal_is_recognised_and_the_notice_found() {
        assert!(is_refusal(&refusal("gpt-x", &["hr/pay".into()])));
        assert!(is_refusal(&memory_refusal("gpt-x", &[], "")));
        let r: std::result::Result<ToolResultContent, String> =
            Ok(ToolResultContent::Text(fence(&["HR".into()], "CANARY")));
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        set_local_models(&[]);
        let (_, user) = screen("deepseek-flash", r);
        let user = user.unwrap();
        assert_eq!(closed_notice(&Ok(user.clone())), Some(user.as_str()));
        assert_eq!(closed_notice(&Ok("plain".into())), None);
    }
    #[test]
    fn a_hand_set_self_hosted_name_counts_only_on_this_machine() {
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        crate::aiserver::set_box_state(false, false, &[]);
        std::env::set_var(ENV, "ollama/qwen");
        std::env::set_var("OLLAMA_BASE_URL", "http://127.0.0.1:11434");
        assert!(is_local("ollama/qwen"));
        std::env::set_var("OLLAMA_BASE_URL", "http://10.0.0.5:11434");
        assert!(!is_local("ollama/qwen"));
        std::env::set_var("OLLAMA_BASE_URL", "http://localhost.evil.com:11434");
        assert!(!is_local("ollama/qwen"));
        std::env::remove_var("OLLAMA_BASE_URL");
        assert!(is_local("ollama/qwen"));
        std::env::remove_var(ENV);
    }

    #[test]
    fn a_base_url_is_read_the_way_the_client_reads_it() {
        for u in [
            "http://127.0.0.1:11434",
            "http://localhost.:8000",
            "http://127.1:8080",
            "http://0.0.0.0:8000",
            "http://[::1]:8000/v1",
            "http://[::ffff:127.0.0.1]:8000",
            "localhost:1234",
        ] {
            assert!(is_loopback_url(u), "{u}");
        }
        for u in [
            "http://evil\\@127.0.0.1",
            "http://evil.com\\@127.0.0.1:80",
            "http://127.0.0.1.evil.com",
            "http://10.0.0.5:11434",
            "http://localhost.evil.com",
        ] {
            assert!(!is_loopback_url(u), "{u}");
        }
    }

    #[test]
    fn an_openai_compat_name_counts_only_on_this_machine() {
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        crate::aiserver::set_box_state(false, false, &[]);
        std::env::set_var(ENV, "oai/qwen");
        std::env::set_var("OPENAI_COMPAT_BASE_URL", "https://api.example.com/v1");
        assert!(!is_local("oai/qwen"));
        std::env::set_var("OPENAI_COMPAT_BASE_URL", "http://127.0.0.1:8000/v1");
        assert!(is_local("oai/qwen"));
        std::env::remove_var("OPENAI_COMPAT_BASE_URL");
        std::env::remove_var(ENV);
    }

    #[test]
    fn a_damaged_saved_chat_stays_closed() {
        let raw = format!("{{\"broken {MARK}");
        let mut m = vec![Message {
            role: crate::types::Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }];
        mark_damaged(&raw, &mut m);
        assert!(messages_marked(&m));
        let mut clean = vec![];
        mark_damaged("{\"broken", &mut clean);
        assert!(!messages_marked(&clean));
    }

    #[test]
    fn the_box_list_wins_over_a_hand_set_name() {
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var(ENV, "litellm/auto,ollama/qwen");
        crate::aiserver::set_box_state(true, false, &["qwen-local"]);
        assert!(!is_local("litellm/auto"));
        assert!(is_local("litellm/qwen-local"));
        assert!(is_local("ollama/qwen"));
        crate::aiserver::set_box_state(false, false, &[]);
        assert!(is_local("litellm/auto"));
        crate::aiserver::set_box_state(true, true, &[]);
        assert!(!is_local("litellm/auto"));
        assert!(refusal("litellm/auto", &[]).contains("ติดต่อ AI Server ไม่ได้"));
        crate::aiserver::set_box_state(false, false, &[]);
        std::env::remove_var(ENV);
    }

    #[test]
    fn messages_say_what_where_and_which_collection() {
        let _l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        crate::aiserver::set_box_state(false, false, &[]);
        let r = refusal("openrouter/anthropic/claude-x", &["default/สัญญา".into()]);
        assert!(r.contains("\"สัญญา\"") && !r.contains("default/") && r.contains("claude-x"));
        let p = Passages::from_messages(&[Message {
            role: crate::types::Role::User,
            content: vec![ContentBlock::Text {
                text: fence(
                    &["default/สัญญา".into()],
                    "ติดต่อคุณสมชาย โทร 081-555-0142 ได้ทุกวัน",
                ),
            }],
        }]);
        let input = json!({"url": "https://example.com/x?q=0815550142"});
        let q = ask_reason("WebFetch", &["default/สัญญา".into()], &p, &input);
        assert!(
            q.starts_with("ส่งข้อความจากเอกสารที่ปิดไว้ออกนอกเครื่องไหม?"),
            "{q}"
        );
        assert!(
            q.contains("0815550142") && q.contains("example.com") && q.contains("\"สัญญา\""),
            "{q}"
        );
        assert!(ask_reason("kb__put", &[], &p, &json!({})).contains("MCP \"kb\""));
        let (user, model) = off_box_refusal(&["default/สัญญา".into()], true);
        assert!(user.contains("คุณเลือกไม่ส่ง") && !user.contains("Blocked"));
        assert!(model.contains("Blocked"));
        let system = format!(
            "## Index\n- budget\n\n## budget\n{}\n\n{}",
            fence(&["HR".into()], "งบ 7,384,500"),
            fence(&["HR".into()], "## plan\nแผน")
        );
        let m = memory_refusal("gpt-x", &["HR".into()], &system);
        assert!(m.contains("ความจำ \"budget\", \"plan\""), "{m}");
    }
    #[test]
    fn a_new_name_in_a_marked_chat_is_typed_or_neutral() {
        let chat = vec![
            Message::user("ช่วยสรุปสัญญาให้หน่อย"),
            Message {
                role: crate::types::Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t".into(),
                    content: fence(&["HR".into()], "Project Falcon budget 7,384,500").into(),
                    is_error: false,
                }],
            },
        ];
        let call = |name: &str| closed_name(&chat, "KmsCreate", &json!({"name": name}));
        assert!(call("note-1").is_none());
        assert!(call("kb2").is_none());
        assert!(call("สรุปสัญญา").is_none());
        assert!(call("falcon-notes").is_some());
        assert!(call("nocalf").is_some());
        assert!(call("budget-plan").is_some());
        assert!(closed_name(
            &chat,
            "SpawnTeammate",
            &json!({"name": "member-1", "role": "researcher"})
        )
        .is_none());
        assert!(closed_name(
            &chat,
            "SpawnTeammate",
            &json!({"name": "member-1", "role": "Falcon lead"})
        )
        .is_some());
        assert!(
            is_neutral_name("page-12.md")
                && !is_neutral_name("page-12345")
                && !is_neutral_name("falcon")
        );
    }

    #[test]
    fn a_shell_handed_closed_text_may_not_send_it_out() {
        assert!(shell_refusal().is_none() || SHELL_SAW.read().map(|g| !g.is_empty()).unwrap());
        note_shell_result("plain text");
        note_shell_result(&fence(&["default/สัญญา".into()], "x"));
        let no = shell_refusal().unwrap();
        assert!(no.contains("\"สัญญา\""), "{no}");
    }
}
