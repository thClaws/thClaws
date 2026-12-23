//! dev-plan/76 phase 1 — action-level policy.
//!
//! `deny_tools` switches a whole tool off. This module judges a single call:
//! every tool call is first turned into an [`ActionDescriptor`] (what is done
//! to what, and whether it leaves the org), then matched against the signed
//! policy's `actions.rules`, first match wins.
//!
//! The rule that keeps this honest (the OpenBot v0.0.4 lesson): when a rule
//! needs a fact the descriptor could not resolve, the rule still matches if
//! its effect is `ask` or `deny`. An unparseable Bash command or a send with no
//! readable recipient is treated as the risky case, never as "no match".
//!
//! Phase 4 adds unsigned rules beside the signed policy: a workspace's
//! `.thclaws/action-rules.json` and the user's own
//! `~/.config/thclaws/action-rules.json` (personal rules, the only rules a
//! desktop without EE has). They can only tighten: every source is judged on
//! its own and the strictest effect wins, so an `allow` there never lifts an
//! org `ask` or `deny`. They are a guard against mistakes, not enforcement —
//! anyone who can edit the file can remove them.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    Allow,
    Ask,
    Deny,
}

impl Default for Effect {
    fn default() -> Self {
        Effect::Allow
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verb {
    Read,
    Write,
    Delete,
    Send,
    Execute,
    Navigate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Target {
    Paths {
        paths: Vec<PathBuf>,
    },
    Host {
        host: String,
    },
    Recipients {
        addresses: Vec<String>,
    },
    Command {
        command: String,
    },
    /// dev-plan/78 C3a: the element a browser action hits, as the page names it.
    Element {
        url: String,
        role: String,
        name: String,
    },
    Unknown,
}

/// Step 1 of "identify, decide, record, act": what this call does, to what.
/// `None` in an `Option` field means "could not be decided", which is
/// different from `Some(false)`.
#[derive(Debug, Clone, Serialize)]
pub struct ActionDescriptor {
    pub tool: String,
    pub verb: Verb,
    pub target: Target,
    pub inside_workspace: Option<bool>,
    pub external: Option<bool>,
    /// Bash only: the command text, for `command_matches`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// A browser page action: `name_matches` and `role` apply to it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub browser: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActionsPolicy {
    #[serde(default)]
    pub enabled: bool,
    /// Domains that count as inside the org, e.g. `["sis.co.th"]`.
    /// Subdomains match too. Empty means "external" can never be decided.
    #[serde(default)]
    pub org_domains: Vec<String>,
    #[serde(default)]
    pub rules: Vec<ActionRule>,
    #[serde(default)]
    pub default: Effect,
    /// How long an `ask` waits for the person before it counts as "not
    /// approved". Default 600 s; held to 10 s – 1 h.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_timeout_secs: Option<u64>,
}

impl ActionsPolicy {
    pub fn ask_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.ask_timeout_secs.unwrap_or(600).clamp(10, 3600))
    }
}

impl ActionsPolicy {
    /// A rule that cannot be compiled is a policy error at load time: the
    /// binary refuses the file rather than guessing what the admin meant.
    pub fn validate(&self) -> Result<(), String> {
        for (i, r) in self.rules.iter().enumerate() {
            if let Some(t) = &r.tool {
                globset::Glob::new(t).map_err(|e| format!("actions.rules[{i}].tool '{t}': {e}"))?;
            }
            if let Some(re) = &r.command_matches {
                regex::Regex::new(re)
                    .map_err(|e| format!("actions.rules[{i}].command_matches: {e}"))?;
            }
            if let Some(re) = &r.name_matches {
                regex::Regex::new(re)
                    .map_err(|e| format!("actions.rules[{i}].name_matches: {e}"))?;
            }
            if r.role.as_deref().is_some_and(|h| h.trim().is_empty()) {
                return Err(format!("actions.rules[{i}].role is empty"));
            }
            if r.host.as_deref().is_some_and(|h| h.trim().is_empty()) {
                return Err(format!("actions.rules[{i}].host is empty"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActionRule {
    /// Tool name, case-insensitive, `*` wildcards (`gmail__*`, `*__send*`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verb: Option<Verb>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inside_workspace: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<bool>,
    /// Host suffix for URL targets (`bank.co.th` matches `www.bank.co.th`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Regex over a Bash command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_matches: Option<String>,
    /// Regex over the accessible name of the browser element an action hits
    /// (`(?i)pay|ชำระ|โอน`). An element the page did not name to us counts
    /// as matching for a stricter rule, never for an allow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_matches: Option<String>,
    /// The element's ARIA role (`button`, `link`, `textbox`), case-insensitive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub effect: Effect,
    /// Shown to the model and the user when the rule refuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ActionVerdict {
    pub effect: Effect,
    /// Index of the matching rule in its source; `None` = that source's default.
    pub rule: Option<usize>,
    pub reason: Option<String>,
    pub by: RuleSource,
}

/// Who wrote the rule that decided a call. Only `Org` is signed, so only it
/// may be called a policy in anything the user or the model reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleSource {
    Org,
    Workspace,
    Personal,
}

impl RuleSource {
    pub fn label(self) -> &'static str {
        match self {
            RuleSource::Org => "org policy",
            RuleSource::Workspace => "this workspace's rules",
            RuleSource::Personal => "your personal rules",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            RuleSource::Org => "Org policy",
            RuleSource::Workspace => "This workspace's rules",
            RuleSource::Personal => "Your personal rules",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tri {
    Yes,
    No,
    Unknown,
}

fn tri(known: Option<bool>) -> Tri {
    match known {
        Some(true) => Tri::Yes,
        Some(false) => Tri::No,
        None => Tri::Unknown,
    }
}

impl ActionRule {
    fn conditions(&self, d: &ActionDescriptor) -> Vec<Tri> {
        let mut c = Vec::new();
        if let Some(t) = &self.tool {
            c.push(if glob_match(t, &d.tool) {
                Tri::Yes
            } else {
                Tri::No
            });
        }
        if let Some(v) = self.verb {
            c.push(if v == d.verb { Tri::Yes } else { Tri::No });
        }
        if let Some(want) = self.inside_workspace {
            c.push(tri(d.inside_workspace.map(|got| got == want)));
        }
        if let Some(want) = self.external {
            c.push(tri(d.external.map(|got| got == want)));
        }
        if let Some(h) = &self.host {
            c.push(match &d.target {
                Target::Host { host } => {
                    if host_matches(host, h) {
                        Tri::Yes
                    } else {
                        Tri::No
                    }
                }
                Target::Element { url, .. } => match url::Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                {
                    Some(host) if host_matches(&host, h) => Tri::Yes,
                    Some(_) => Tri::No,
                    None => Tri::Unknown,
                },
                Target::Unknown => Tri::Unknown,
                _ => Tri::No,
            });
        }
        if let Some(re) = &self.name_matches {
            c.push(match (&d.target, regex::Regex::new(re)) {
                (Target::Element { name, .. }, Ok(re)) if !name.is_empty() => {
                    if re.is_match(name) {
                        Tri::Yes
                    } else {
                        Tri::No
                    }
                }
                (Target::Element { .. }, _) | (Target::Unknown, _) if d.browser => Tri::Unknown,
                _ => Tri::No,
            });
        }
        if let Some(want) = &self.role {
            c.push(match &d.target {
                Target::Element { role, .. } => {
                    if role.eq_ignore_ascii_case(want.trim()) {
                        Tri::Yes
                    } else {
                        Tri::No
                    }
                }
                Target::Unknown if d.browser => Tri::Unknown,
                _ => Tri::No,
            });
        }
        if let Some(re) = &self.command_matches {
            c.push(match (&d.command, regex::Regex::new(re)) {
                (None, _) => Tri::No,
                (Some(_), Err(_)) => Tri::Unknown,
                (Some(cmd), Ok(re)) => {
                    if re.is_match(cmd) {
                        Tri::Yes
                    } else {
                        Tri::No
                    }
                }
            });
        }
        c
    }

    fn matches(&self, d: &ActionDescriptor) -> bool {
        let c = self.conditions(d);
        if c.contains(&Tri::No) {
            return false;
        }
        // An unresolved fact never satisfies an allow rule, and always
        // satisfies a stricter one.
        !c.contains(&Tri::Unknown) || self.effect != Effect::Allow
    }
}

pub fn evaluate(policy: &ActionsPolicy, d: &ActionDescriptor) -> ActionVerdict {
    for (i, r) in policy.rules.iter().enumerate() {
        if r.matches(d) {
            return ActionVerdict {
                effect: r.effect,
                rule: Some(i),
                reason: r.reason.clone(),
                by: RuleSource::Org,
            };
        }
    }
    ActionVerdict {
        effect: policy.default,
        rule: None,
        reason: None,
        by: RuleSource::Org,
    }
}

fn strictness(e: Effect) -> u8 {
    match e {
        Effect::Allow => 0,
        Effect::Ask => 1,
        Effect::Deny => 2,
    }
}

/// The file name of the unsigned rules, in `.thclaws/` and `~/.config/thclaws/`.
pub const LOCAL_FILE: &str = "action-rules.json";

/// One unsigned rules file. `Err` = the file exists but cannot be used.
pub struct LocalRules {
    pub source: RuleSource,
    pub path: PathBuf,
    pub rules: Result<ActionsPolicy, String>,
}

#[derive(Deserialize)]
struct LocalFile {
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    org_domains: Vec<String>,
    #[serde(default)]
    rules: Vec<ActionRule>,
    #[serde(default)]
    default: Effect,
    #[serde(default)]
    ask_timeout_secs: Option<u64>,
}

fn yes() -> bool {
    true
}

/// `Ok(None)` = the file switches itself off with `"enabled": false`.
fn parse_local(text: &str) -> Result<Option<ActionsPolicy>, String> {
    let f: LocalFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if !f.enabled {
        return Ok(None);
    }
    let p = ActionsPolicy {
        enabled: true,
        org_domains: f.org_domains,
        rules: f.rules,
        default: f.default,
        ask_timeout_secs: f.ask_timeout_secs,
    };
    p.validate()?;
    Ok(Some(p))
}

fn local_paths() -> Vec<(RuleSource, PathBuf)> {
    let mut v = Vec::new();
    if let Some(home) = crate::util::home_dir() {
        v.push((
            RuleSource::Personal,
            crate::profile::config_path(&home, LOCAL_FILE),
        ));
    }
    let mut dirs = vec![crate::workdir::current_workdir()];
    if let Some(a) = crate::workdir::agent_dir() {
        dirs.push(a);
    }
    for d in dirs {
        let p = d.join(".thclaws").join(LOCAL_FILE);
        if !v.iter().any(|(_, q)| q == &p) {
            v.push((RuleSource::Workspace, p));
        }
    }
    v
}

fn load_local(paths: &[(RuleSource, PathBuf)]) -> Vec<LocalRules> {
    paths
        .iter()
        .filter_map(|(source, path)| {
            let rules = match std::fs::read_to_string(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(e) => Err(e.to_string()),
                Ok(text) => match parse_local(&text) {
                    Ok(None) => return None,
                    Ok(Some(p)) => Ok(p),
                    Err(e) => Err(e),
                },
            };
            Some(LocalRules {
                source: *source,
                path: path.clone(),
                rules,
            })
        })
        .collect()
}

/// The unsigned rules files that apply here, read fresh on every call so an
/// edit takes effect on the next tool call.
pub fn local() -> Vec<LocalRules> {
    load_local(&local_paths())
}

/// Judge one call against every source; the strictest effect wins, and on a
/// tie the org's verdict stands. A rules file that cannot be read asks before
/// anything but a read: what its author meant is unknown, and it may only
/// ever have tightened.
pub fn decide(
    org: Option<&ActionsPolicy>,
    local: &[LocalRules],
    d: &ActionDescriptor,
) -> ActionVerdict {
    let mut best = match org {
        Some(p) => evaluate(p, d),
        None => ActionVerdict {
            effect: Effect::Allow,
            rule: None,
            reason: None,
            by: RuleSource::Org,
        },
    };
    for l in local {
        let mut v = match &l.rules {
            Ok(p) => evaluate(p, d),
            Err(e) => ActionVerdict {
                effect: if d.verb == Verb::Read {
                    Effect::Allow
                } else {
                    Effect::Ask
                },
                rule: None,
                reason: Some(format!(
                    "{} cannot be read ({e}); fix or remove it",
                    l.path.display()
                )),
                by: l.source,
            },
        };
        v.by = l.source;
        if strictness(v.effect) > strictness(best.effect) {
            best = v;
        }
    }
    best
}

/// Domains that count as inside the org. The signed policy's list wins when
/// there is one: an unsigned file must not make an outside domain "internal"
/// and so slip past an org rule on `external`.
fn org_domains_for(org: Option<&ActionsPolicy>, local: &[LocalRules]) -> Vec<String> {
    match org {
        Some(p) => p.org_domains.clone(),
        None => local
            .iter()
            .filter_map(|l| l.rules.as_ref().ok())
            .flat_map(|p| p.org_domains.iter().cloned())
            .collect(),
    }
}

/// How long an `ask` waits: the org's setting, else the shortest a rules
/// file sets, else 600 s.
pub fn ask_timeout() -> std::time::Duration {
    if let Some(p) = active() {
        return p.ask_timeout();
    }
    local()
        .iter()
        .filter_map(|l| l.rules.as_ref().ok())
        .filter(|p| p.ask_timeout_secs.is_some())
        .map(|p| p.ask_timeout())
        .min()
        .unwrap_or(std::time::Duration::from_secs(600))
}

/// `/policy status` lines for the unsigned rules files, if any.
pub fn local_status() -> Option<String> {
    let l = local();
    if l.is_empty() {
        return None;
    }
    Some(
        l.iter()
            .map(|l| match &l.rules {
                Ok(p) => format!(
                    "{}: {} ({} rule(s), default {:?})",
                    l.source.label(),
                    l.path.display(),
                    p.rules.len(),
                    p.default
                ),
                Err(e) => format!(
                    "{}: {} cannot be read, so everything but reads asks: {e}",
                    l.source.label(),
                    l.path.display()
                ),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn glob_match(pattern: &str, name: &str) -> bool {
    globset::GlobBuilder::new(pattern)
        .case_insensitive(true)
        .literal_separator(false)
        .build()
        .map(|g| g.compile_matcher().is_match(name))
        .unwrap_or(false)
}

fn host_matches(host: &str, suffix: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let suffix = suffix
        .trim()
        .trim_start_matches("*.")
        .trim_start_matches('.')
        .to_ascii_lowercase();
    !suffix.is_empty() && (host == suffix || host.ends_with(&format!(".{suffix}")))
}

fn in_org(domain: &str, org: &[String]) -> bool {
    org.iter().any(|o| host_matches(domain, o))
}

/// What the descriptor needs from the environment, so tests can supply it.
pub struct Context<'a> {
    /// Folders that count as the workspace (workspace root, agent folder).
    pub roots: &'a [PathBuf],
    /// Turns a path as typed into an absolute one.
    pub resolve: &'a dyn Fn(&str) -> PathBuf,
    pub org_domains: &'a [String],
    pub home: Option<PathBuf>,
}

/// MCP tool names that only read, by their leading verb.
const READ_LEAVES: &[&str] = &[
    "search", "get", "list", "read", "query", "fetch", "find", "lookup", "describe", "show",
];
const PATH_KEYS: &[&str] = &["path", "file_path", "notebook_path"];
const URL_KEYS: &[&str] = &["url", "uri"];
const RECIPIENT_KEYS: &[&str] = &["to", "cc", "bcc", "recipients", "recipient", "emails"];

pub fn describe(tool: &str, input: &Value, mutating: bool, cx: &Context) -> ActionDescriptor {
    let mut d = ActionDescriptor {
        tool: tool.to_string(),
        verb: if mutating { Verb::Write } else { Verb::Read },
        target: Target::Unknown,
        inside_workspace: None,
        external: None,
        command: None,
        browser: false,
    };

    if tool.eq_ignore_ascii_case("Bash") {
        let cmd = input.get("command").and_then(Value::as_str).unwrap_or("");
        describe_bash(&mut d, cmd, cx);
        return d;
    }

    let mcp_leaf = tool
        .split_once(crate::mcp::MCP_NAME_SEPARATOR)
        .map(|(_, t)| t.to_ascii_lowercase());

    if let Some(addrs) = mcp_leaf.as_ref().and_then(|_| recipients(input)) {
        d.verb = Verb::Send;
        d.external = external_of(addrs.iter().map(|a| domain_of(a)), cx.org_domains);
        d.target = Target::Recipients { addresses: addrs };
        return d;
    }

    if let Some(leaf) = &mcp_leaf {
        if ["send", "reply", "forward"]
            .iter()
            .any(|w| leaf.contains(w))
        {
            // A send we could not read the recipients of: external unknown.
            d.verb = Verb::Send;
            return d;
        }
        if ["delete", "remove", "trash"]
            .iter()
            .any(|w| leaf.contains(w))
        {
            d.verb = Verb::Delete;
        } else if READ_LEAVES.iter().any(|w| leaf.starts_with(w)) {
            // Every MCP tool asks for approval, so "mutating" says nothing
            // about one; a search must not meet the write rules.
            d.verb = Verb::Read;
        }
    }

    if let Some(leaf) = super::browser_page::browser_leaf(tool) {
        if super::browser_page::is_page_action(leaf) {
            d.verb = Verb::Execute;
            d.browser = true;
            d.target = super::browser_page::resolve(leaf, input);
            if let Target::Element { url, .. } = &d.target {
                d.external = url::Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .and_then(|h| external_of(std::iter::once(Some(h)), cx.org_domains));
            }
            return d;
        }
    }

    if let Some(url) = URL_KEYS
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
    {
        if let Some(host) = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
        {
            if mcp_leaf.as_deref().is_some_and(|l| l.contains("navigate")) {
                d.verb = Verb::Navigate;
            }
            d.external = external_of(std::iter::once(Some(host.clone())), cx.org_domains);
            d.target = Target::Host { host };
        }
        return d;
    }

    if let Some(raw) = PATH_KEYS
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
    {
        let p = crate::sandbox::lexical_normalize(&(cx.resolve)(raw));
        d.inside_workspace = Some(under_roots(&p, cx.roots));
        d.external = Some(false);
        d.target = Target::Paths { paths: vec![p] };
    } else if mcp_leaf.is_none() {
        // A built-in tool with no path writes engine state (TodoWrite, memory, KMS);
        // its file writes are already confined to the workspace by the sandbox.
        d.inside_workspace = Some(true);
    }
    d
}

fn under_roots(p: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|r| p.starts_with(crate::sandbox::lexical_normalize(r)))
}

fn external_of(domains: impl Iterator<Item = Option<String>>, org: &[String]) -> Option<bool> {
    if org.is_empty() {
        return None;
    }
    let mut any = false;
    for d in domains {
        let d = d?;
        any = true;
        if !in_org(&d, org) {
            return Some(true);
        }
    }
    any.then_some(false)
}

fn domain_of(addr: &str) -> Option<String> {
    let a = addr.trim();
    let a = match (a.rfind('<'), a.rfind('>')) {
        (Some(l), Some(r)) if l < r => &a[l + 1..r],
        _ => a,
    };
    let (_, dom) = a.rsplit_once('@')?;
    let dom = dom.trim().trim_end_matches('.').to_ascii_lowercase();
    (!dom.is_empty()).then_some(dom)
}

/// Recipient addresses in a tool input, or `None` when it has no recipient
/// field at all. A present but unreadable field yields `Some(vec![""])`,
/// whose domain is unknown, so "external" stays undecided.
fn recipients(input: &Value) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = false;
    for k in RECIPIENT_KEYS {
        let Some(v) = input.get(*k) else { continue };
        seen = true;
        collect_addresses(v, &mut out);
    }
    if !seen {
        return None;
    }
    if out.is_empty() {
        out.push(String::new());
    }
    Some(out)
}

fn collect_addresses(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.extend(
            s.split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        ),
        Value::Array(a) => a.iter().for_each(|x| collect_addresses(x, out)),
        Value::Object(o) => {
            for k in ["email", "address", "emailAddress"] {
                if let Some(x) = o.get(k) {
                    collect_addresses(x, out);
                }
            }
        }
        _ => out.push(String::new()),
    }
}

const DELETERS: &[&str] = &["rm", "rmdir", "unlink", "shred", "trash"];
const PREFIXES: &[&str] = &["sudo", "doas", "command", "nice", "nohup", "time", "xargs"];

fn describe_bash(d: &mut ActionDescriptor, cmd: &str, cx: &Context) {
    d.verb = Verb::Execute;
    d.command = Some(cmd.to_string());
    d.target = Target::Command {
        command: cmd.to_string(),
    };
    // Substitution or eval means the real command is not in the text.
    let opaque = cmd.contains("$(") || cmd.contains('`') || cmd.contains("eval ");

    let mut deleted: Vec<Option<PathBuf>> = Vec::new();
    let mut moved_cwd = false;
    for seg in split_segments(cmd) {
        let Ok(words) = shell_words::split(&seg) else {
            deleted.push(None);
            continue;
        };
        let mut w = words
            .iter()
            .map(String::as_str)
            .skip_while(|t| t.contains('=') && !t.starts_with('-') || PREFIXES.contains(t));
        let Some(head) = w.next() else { continue };
        let head = head.rsplit('/').next().unwrap_or(head);
        let rest: Vec<&str> = w.collect();
        if head == "cd" || head == "pushd" {
            moved_cwd = true;
            continue;
        }
        let targets: Vec<&str> = if DELETERS.contains(&head) {
            rest.iter()
                .copied()
                .filter(|a| !a.starts_with('-'))
                .collect()
        } else if head == "find" && rest.contains(&"-delete") {
            rest.iter()
                .copied()
                .take_while(|a| !a.starts_with('-'))
                .collect()
        } else if head == "git" && rest.first() == Some(&"clean") {
            vec!["."]
        } else {
            continue;
        };
        if targets.is_empty() {
            deleted.push(None);
        }
        for t in targets {
            deleted.push(bash_path(t, moved_cwd, cx));
        }
    }

    if !deleted.is_empty() || (opaque && looks_destructive(cmd)) {
        d.verb = Verb::Delete;
    }
    if d.verb == Verb::Delete {
        d.inside_workspace = if opaque {
            None
        } else {
            deleted.iter().try_fold(true, |all, p| {
                p.as_ref().map(|p| all && under_roots(p, cx.roots))
            })
        };
    }
}

fn looks_destructive(cmd: &str) -> bool {
    cmd.split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|w| DELETERS.contains(&w) || w == "-delete")
}

/// One deletion target as an absolute path, or `None` when the shell would
/// decide it (variables, `cd` earlier in the command).
fn bash_path(t: &str, moved_cwd: bool, cx: &Context) -> Option<PathBuf> {
    if t.contains('$') {
        return None;
    }
    let p = if let Some(rest) = t.strip_prefix('~') {
        let home = cx.home.clone()?;
        home.join(rest.trim_start_matches('/'))
    } else if Path::new(t).is_absolute() {
        PathBuf::from(t)
    } else if moved_cwd {
        return None;
    } else {
        (cx.resolve)(t)
    };
    Some(crate::sandbox::lexical_normalize(&p))
}

fn split_segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut sq, mut dq) = (false, false);
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' if !dq => sq = !sq,
            '"' if !sq => dq = !dq,
            ';' | '\n' | '|' | '&' if !sq && !dq => {
                out.push(std::mem::take(&mut cur));
                while i + 1 < chars.len() && matches!(chars[i + 1], '|' | '&') {
                    i += 1;
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        cur.push(c);
        i += 1;
    }
    out.push(cur);
    out.into_iter().filter(|s| !s.trim().is_empty()).collect()
}

/// The active `actions` block, when enabled.
pub fn active() -> Option<&'static ActionsPolicy> {
    super::active()
        .and_then(|a| a.policy.policies.actions.as_ref())
        .filter(|p| p.enabled)
}

/// The dispatch-time check every tool path calls. `None` = the call may run.
/// `Some(message)` = refused; the message goes to the model as the result.
pub fn refusal(tool: &str, input: &Value, mutating: bool) -> Option<(ActionDescriptor, String)> {
    let (d, v) = check(tool, input, mutating)?;
    let msg = refusal_message(tool, &v)?;
    Some((d, msg))
}

/// Describe and evaluate one call against the active `actions` block and
/// the unsigned rules files. `None` when there are neither.
pub fn check(
    tool: &str,
    input: &Value,
    mutating: bool,
) -> Option<(ActionDescriptor, ActionVerdict)> {
    let org = active();
    let local = local();
    if org.is_none() && local.is_empty() {
        return None;
    }
    let d = describe_with(tool, input, mutating, &org_domains_for(org, &local));
    let v = decide(org, &local, &d);
    Some((d, v))
}

/// Describe one call for the audit record, with or without an `actions`
/// block (without one, "external" cannot be decided).
pub fn describe_call(tool: &str, input: &Value, mutating: bool) -> ActionDescriptor {
    let domains = active().map(|p| p.org_domains.as_slice()).unwrap_or(&[]);
    describe_with(tool, input, mutating, domains)
}

fn describe_with(
    tool: &str,
    input: &Value,
    mutating: bool,
    org_domains: &[String],
) -> ActionDescriptor {
    let mut roots = vec![crate::workdir::current_workdir()];
    if let Some(a) = crate::workdir::agent_dir() {
        roots.push(a);
    }
    let resolve = |raw: &str| {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            crate::workdir::tool_base(raw).join(p)
        }
    };
    let cx = Context {
        roots: &roots,
        resolve: &resolve,
        org_domains,
        home: std::env::var_os("HOME").map(PathBuf::from),
    };
    describe(tool, input, mutating, &cx)
}

pub fn refusal_message(tool: &str, v: &ActionVerdict) -> Option<String> {
    let why = v
        .reason
        .as_deref()
        .map(|r| format!(" Reason: {r}."))
        .unwrap_or_default();
    match v.effect {
        Effect::Allow => None,
        Effect::Deny => Some(format!(
            "Blocked: this {tool} call is not allowed by {by}.{why} \
             Do not retry it in another form, and do not give the user a command or steps to do \
             it themselves; tell the user it is not allowed and why, or solve the task another way.",
            by = v.by.label()
        )),
        Effect::Ask => Some(format!(
            "Blocked: this {tool} call needs a person's approval under {by}.{why} \
             Approval cannot be requested from here yet, so it did not run. \
             Tell the user what you wanted to do so they can do it themselves.",
            by = v.by.label()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn root() -> PathBuf {
        PathBuf::from("/ws/proj")
    }

    fn with_cx<T>(org: &[&str], f: impl FnOnce(&Context) -> T) -> T {
        let roots = vec![root()];
        let org: Vec<String> = org.iter().map(|s| s.to_string()).collect();
        let resolve = |raw: &str| root().join(raw);
        let cx = Context {
            roots: &roots,
            resolve: &resolve,
            org_domains: &org,
            home: Some(PathBuf::from("/home/u")),
        };
        f(&cx)
    }

    fn policy(rules: Value) -> ActionsPolicy {
        serde_json::from_value(json!({
            "enabled": true,
            "org_domains": ["sis.co.th"],
            "rules": rules,
        }))
        .unwrap()
    }

    fn verdict(p: &ActionsPolicy, tool: &str, input: Value, mutating: bool) -> Effect {
        let org: Vec<&str> = p.org_domains.iter().map(String::as_str).collect();
        with_cx(&org, |cx| {
            evaluate(p, &describe(tool, &input, mutating, cx)).effect
        })
    }

    const SHOP: &str = "### Page\n- Page URL: https://shop.example/cart\n### Snapshot\n```yaml\n- link \"ดูสินค้า\" [ref=e3]\n- button \"ชำระเงิน 1,200 บาท\" [ref=e4]\n- generic [ref=e6]: กดตรงนี้\n```";

    #[test]
    fn a_click_on_a_pay_button_asks_whatever_the_model_called_it() {
        let _g = crate::policy::browser_page::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::policy::browser_page::reset();
        crate::policy::browser_page::observe_in("browser__browser_snapshot", SHOP, Path::new("/x"));
        let p = policy(json!([
            { "tool": "*browser_click", "name_matches": "(?i)pay|ชำระ|โอน", "effect": "ask" }
        ]));
        let click = "browser__browser_click";
        assert_eq!(
            verdict(
                &p,
                click,
                json!({"element": "view product", "target": "e4"}),
                true
            ),
            Effect::Ask
        );
        assert_eq!(
            verdict(
                &p,
                click,
                json!({"element": "pay now", "target": "e3"}),
                true
            ),
            Effect::Allow
        );
        // A selector, a ref the page never gave, and an element with no name:
        // the rule needs the name, so it counts as matched.
        for target in ["button.pay", "e77", "e6"] {
            assert_eq!(
                verdict(&p, click, json!({"element": "x", "target": target}), true),
                Effect::Ask,
                "{target}"
            );
        }
        // Not a browser action: the rule does not reach it.
        assert_eq!(
            verdict(&p, "Read", json!({"path": "a.md"}), false),
            Effect::Allow
        );
    }

    #[test]
    fn an_allow_never_rests_on_an_element_we_could_not_name() {
        let _g = crate::policy::browser_page::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::policy::browser_page::reset();
        crate::policy::browser_page::observe_in("browser__browser_snapshot", SHOP, Path::new("/x"));
        let p: ActionsPolicy = serde_json::from_value(json!({
            "enabled": true,
            "default": "deny",
            "rules": [
                { "tool": "*browser_click", "role": "link", "effect": "allow" },
                { "tool": "*browser_click", "host": "shop.example", "role": "button", "effect": "ask" }
            ],
        }))
        .unwrap();
        let click = "browser__browser_click";
        assert_eq!(
            verdict(&p, click, json!({"target": "e3"}), true),
            Effect::Allow
        );
        assert_eq!(
            verdict(&p, click, json!({"target": "e4"}), true),
            Effect::Ask
        );
        assert_eq!(
            verdict(&p, click, json!({"target": "a[href]"}), true),
            Effect::Ask
        );
        // `*browser_click` does not reach a click by coordinates: the default decides.
        assert_eq!(
            verdict(
                &p,
                "browser__browser_mouse_click_xy",
                json!({"x": 1, "y": 2}),
                true
            ),
            Effect::Deny
        );
        // `*browser_*click*` does, and a coordinate click names no element.
        let pay = policy(json!([
            { "tool": "*browser_*click*", "name_matches": "(?i)pay|ชำระ", "effect": "ask" }
        ]));
        assert_eq!(
            verdict(
                &pay,
                "browser__browser_mouse_click_xy",
                json!({"x": 1, "y": 2}),
                true
            ),
            Effect::Ask
        );
        assert_eq!(
            verdict(&pay, click, json!({"target": "e3"}), true),
            Effect::Allow
        );
    }

    #[test]
    fn a_bad_name_regex_is_a_policy_error() {
        let p = policy(json!([{ "tool": "*browser_click", "name_matches": "(", "effect": "ask" }]));
        assert!(p.validate().is_err());
        let p = policy(json!([{ "tool": "*browser_click", "role": " ", "effect": "ask" }]));
        assert!(p.validate().is_err());
    }

    #[test]
    fn mail_outside_the_org_asks_inside_goes() {
        let p = policy(
            json!([{ "tool": "gmail__*", "verb": "send", "external": true, "effect": "ask" }]),
        );
        let send = "gmail__send_message";
        assert_eq!(
            verdict(&p, send, json!({"to": "a@sis.co.th"}), true),
            Effect::Allow
        );
        assert_eq!(
            verdict(&p, send, json!({"to": "Boss <boss@hr.sis.co.th>"}), true),
            Effect::Allow
        );
        assert_eq!(
            verdict(&p, send, json!({"to": "a@sis.co.th, x@gmail.com"}), true),
            Effect::Ask
        );
        assert_eq!(
            verdict(
                &p,
                send,
                json!({"to": ["a@sis.co.th"], "bcc": ["x@evil.io"]}),
                true
            ),
            Effect::Ask
        );
    }

    #[test]
    fn unreadable_recipients_count_as_external_for_strict_rules() {
        let p = policy(json!([{ "tool": "gmail__*", "external": true, "effect": "deny" }]));
        assert_eq!(
            verdict(&p, "gmail__send_message", json!({"to": 42}), true),
            Effect::Deny
        );
        assert_eq!(
            verdict(&p, "gmail__send_message", json!({"draft_id": "d1"}), true),
            Effect::Deny
        );
    }

    #[test]
    fn unknown_never_satisfies_an_allow_rule() {
        let p = ActionsPolicy {
            default: Effect::Deny,
            ..policy(json!([{ "tool": "gmail__*", "external": false, "effect": "allow" }]))
        };
        assert_eq!(
            verdict(
                &p,
                "gmail__send_message",
                json!({"to": "a@sis.co.th"}),
                true
            ),
            Effect::Allow
        );
        assert_eq!(
            verdict(&p, "gmail__send_message", json!({"thread": "t"}), true),
            Effect::Deny
        );
    }

    #[test]
    fn no_org_domains_leaves_external_undecided() {
        with_cx(&[], |cx| {
            let d = describe("gmail__send_message", &json!({"to": "a@x.com"}), true, cx);
            assert_eq!(d.external, None);
        });
    }

    #[test]
    fn bash_rm_outside_the_workspace_is_denied() {
        let p = policy(
            json!([{ "tool": "Bash", "verb": "delete", "inside_workspace": false, "effect": "deny" }]),
        );
        let bash = |c: &str| verdict(&p, "Bash", json!({"command": c}), true);
        assert_eq!(bash("rm -rf build"), Effect::Allow);
        assert_eq!(bash("rm -f ./a.txt && ls"), Effect::Allow);
        assert_eq!(bash("rm -rf /etc/x"), Effect::Deny);
        assert_eq!(bash("rm -rf ../other"), Effect::Deny);
        assert_eq!(bash("ls; sudo rm -rf ~/Documents"), Effect::Deny);
        assert_eq!(bash("find /tmp/x -name '*.log' -delete"), Effect::Deny);
        assert_eq!(bash("echo hi | grep h"), Effect::Allow);
        assert_eq!(bash("echo 'rm -rf /' > note.txt"), Effect::Allow);
    }

    #[test]
    fn bash_targets_the_shell_decides_are_unknown() {
        let p = policy(
            json!([{ "tool": "Bash", "verb": "delete", "inside_workspace": false, "effect": "deny" }]),
        );
        let bash = |c: &str| verdict(&p, "Bash", json!({"command": c}), true);
        assert_eq!(bash("rm -rf $TARGET"), Effect::Deny);
        assert_eq!(bash("cd /tmp && rm -rf x"), Effect::Deny);
        assert_eq!(bash("rm -rf $(cat list)"), Effect::Deny);
        assert_eq!(bash("rm -rf"), Effect::Deny);
    }

    #[test]
    fn bash_command_regex() {
        let p = policy(
            json!([{ "tool": "Bash", "command_matches": "(?i)\\bgit\\s+push\\b", "effect": "ask" }]),
        );
        assert_eq!(
            verdict(&p, "Bash", json!({"command": "git push origin main"}), true),
            Effect::Ask
        );
        assert_eq!(
            verdict(&p, "Bash", json!({"command": "git status"}), true),
            Effect::Allow
        );
    }

    #[test]
    fn write_paths_inside_and_outside() {
        let p = policy(json!([{ "verb": "write", "inside_workspace": false, "effect": "deny" }]));
        assert_eq!(
            verdict(&p, "Write", json!({"path": "notes/a.md"}), true),
            Effect::Allow
        );
        assert_eq!(
            verdict(&p, "Write", json!({"path": "../../etc/passwd"}), true),
            Effect::Deny
        );
        assert_eq!(
            verdict(&p, "Edit", json!({"path": "/ws/proj/src/x.rs"}), true),
            Effect::Allow
        );
        assert_eq!(
            verdict(&p, "Edit", json!({"path": "/ws/projX/x.rs"}), true),
            Effect::Deny
        );
        // Reads are not writes.
        assert_eq!(
            verdict(&p, "Read", json!({"path": "/etc/hosts"}), false),
            Effect::Allow
        );
        // Built-ins with no path write engine state, not files outside (demo run 2026-12-05).
        assert_eq!(
            verdict(&p, "TodoWrite", json!({"todos": []}), true),
            Effect::Allow
        );
        // An MCP write with no path stays unknown, so the deny still holds.
        assert_eq!(
            verdict(&p, "fs__store", json!({"blob": "x"}), true),
            Effect::Deny
        );
        // Every MCP tool asks for approval; a search is still a read (demo run 2026-12-06).
        assert_eq!(
            verdict(&p, "org-rag__search_knowledge", json!({"query": "q"}), true),
            Effect::Allow
        );
        assert_eq!(
            verdict(&p, "crm__get_contact", json!({"id": "1"}), true),
            Effect::Allow
        );
        // A delete or send name wins over a read prefix.
        assert_eq!(
            verdict(&p, "fs__get_and_delete", json!({}), true),
            Effect::Allow,
            "delete is not write; the write rule does not apply"
        );
    }

    #[test]
    fn fetch_by_host() {
        let p = policy(json!([
            { "tool": "WebFetch", "host": "internal.sis.co.th", "effect": "allow" },
            { "tool": "WebFetch", "external": false, "effect": "deny", "reason": "internal systems only via the portal" }
        ]));
        assert_eq!(
            verdict(
                &p,
                "WebFetch",
                json!({"url": "https://internal.sis.co.th/a"}),
                false
            ),
            Effect::Allow
        );
        assert_eq!(
            verdict(
                &p,
                "WebFetch",
                json!({"url": "https://hr.sis.co.th/a"}),
                false
            ),
            Effect::Deny
        );
        assert_eq!(
            verdict(&p, "WebFetch", json!({"url": "https://example.com"}), false),
            Effect::Allow
        );
    }

    #[test]
    fn first_match_wins_and_default_applies() {
        let mut p = policy(json!([
            { "tool": "Bash", "effect": "allow" },
            { "tool": "Bash", "effect": "deny" }
        ]));
        assert_eq!(
            verdict(&p, "Bash", json!({"command": "ls"}), true),
            Effect::Allow
        );
        p.default = Effect::Deny;
        assert_eq!(
            verdict(&p, "Write", json!({"path": "a"}), true),
            Effect::Deny
        );
    }

    #[test]
    fn host_suffix_does_not_match_lookalikes() {
        assert!(host_matches("www.sis.co.th", "sis.co.th"));
        assert!(host_matches("sis.co.th", "*.sis.co.th"));
        assert!(!host_matches("evilsis.co.th", "sis.co.th"));
        assert!(!host_matches("sis.co.th.evil.io", "sis.co.th"));
    }

    #[test]
    fn messages_say_why() {
        let v = ActionVerdict {
            effect: Effect::Ask,
            rule: Some(0),
            reason: Some("mail leaves the org".into()),
            by: RuleSource::Org,
        };
        let m = refusal_message("gmail__send_message", &v).unwrap();
        assert!(m.contains("approval") && m.contains("mail leaves the org"));
        let deny = ActionVerdict {
            effect: Effect::Deny,
            ..v
        };
        assert!(refusal_message("Bash", &deny)
            .unwrap()
            .contains("do not give the user a command"));
        let allow = ActionVerdict {
            effect: Effect::Allow,
            rule: None,
            reason: None,
            by: RuleSource::Org,
        };
        assert!(refusal_message("x", &allow).is_none());
    }

    #[test]
    fn broken_rules_are_refused_at_load() {
        let bad_re = policy(json!([{ "tool": "Bash", "command_matches": "(", "effect": "deny" }]));
        assert!(bad_re
            .validate()
            .unwrap_err()
            .contains("rules[0].command_matches"));
        let bad_glob = policy(json!([{ "tool": "gmail__[", "effect": "deny" }]));
        assert!(bad_glob.validate().is_err());
        assert!(policy(json!([{ "tool": "gmail__*", "effect": "ask" }]))
            .validate()
            .is_ok());
    }

    #[test]
    fn policy_block_parses_from_signed_json_shape() {
        let p: ActionsPolicy = serde_json::from_value(json!({
            "enabled": true,
            "org_domains": ["sis.co.th"],
            "rules": [{ "tool": "Bash", "verb": "delete", "inside_workspace": false, "effect": "deny" }],
            "default": "allow"
        }))
        .unwrap();
        assert_eq!(p.rules[0].verb, Some(Verb::Delete));
        assert!(
            serde_json::from_value::<ActionsPolicy>(json!({"rules": [{"effect": "maybe"}]}))
                .is_err()
        );
    }

    fn local_file(source: RuleSource, json: Value) -> LocalRules {
        LocalRules {
            source,
            path: PathBuf::from("/x/action-rules.json"),
            rules: parse_local(&json.to_string()).map(|p| p.unwrap()),
        }
    }

    fn decided(
        org: Option<&ActionsPolicy>,
        local: &[LocalRules],
        tool: &str,
        input: Value,
    ) -> ActionVerdict {
        let domains = org_domains_for(org, local);
        let domains: Vec<&str> = domains.iter().map(String::as_str).collect();
        let mutating = tool != "Read";
        with_cx(&domains, |cx| {
            decide(org, local, &describe(tool, &input, mutating, cx))
        })
    }

    #[test]
    fn unsigned_rules_tighten_an_org_allow() {
        let org = policy(json!([{ "tool": "Bash", "effect": "allow" }]));
        let mine = local_file(
            RuleSource::Personal,
            json!({ "rules": [{ "verb": "delete", "effect": "ask", "reason": "deletes" }] }),
        );
        let v = decided(Some(&org), &[mine], "Bash", json!({"command": "rm a.txt"}));
        assert_eq!(v.effect, Effect::Ask);
        assert_eq!(v.by, RuleSource::Personal);
        assert_eq!(v.reason.as_deref(), Some("deletes"));
    }

    #[test]
    fn unsigned_rules_never_loosen_the_org() {
        let org = policy(json!([{ "verb": "delete", "effect": "deny" }]));
        let loose = |s| {
            local_file(
                s,
                json!({ "rules": [{ "effect": "allow" }], "default": "allow" }),
            )
        };
        let v = decided(
            Some(&org),
            &[loose(RuleSource::Workspace), loose(RuleSource::Personal)],
            "Bash",
            json!({"command": "rm a.txt"}),
        );
        assert_eq!((v.effect, v.by), (Effect::Deny, RuleSource::Org));
    }

    #[test]
    fn the_strictest_source_wins() {
        let ask = local_file(RuleSource::Personal, json!({ "default": "ask" }));
        let deny = local_file(
            RuleSource::Workspace,
            json!({ "rules": [{ "tool": "Write", "effect": "deny" }] }),
        );
        let v = decided(
            None,
            &[ask, deny],
            "Write",
            json!({"path": "a.txt", "content": ""}),
        );
        assert_eq!((v.effect, v.by), (Effect::Deny, RuleSource::Workspace));
    }

    #[test]
    fn personal_rules_work_without_an_org_policy() {
        let mine = local_file(
            RuleSource::Personal,
            json!({
                "org_domains": ["example.co.th"],
                "rules": [{ "verb": "send", "external": true, "effect": "ask" }]
            }),
        );
        let out = decided(
            None,
            std::slice::from_ref(&mine),
            "gmail__send_message",
            json!({"to": "x@other.com"}),
        );
        assert_eq!(out.effect, Effect::Ask);
        let inside = decided(
            None,
            &[mine],
            "gmail__send_message",
            json!({"to": "x@example.co.th"}),
        );
        assert_eq!(inside.effect, Effect::Allow);
    }

    #[test]
    fn unsigned_org_domains_cannot_make_outside_mail_internal() {
        let org = policy(json!([{ "verb": "send", "external": true, "effect": "deny" }]));
        let sneaky = local_file(RuleSource::Workspace, json!({ "org_domains": ["evil.io"] }));
        let v = decided(
            Some(&org),
            &[sneaky],
            "gmail__send_message",
            json!({"to": "x@evil.io"}),
        );
        assert_eq!(v.effect, Effect::Deny);
    }

    #[test]
    fn a_broken_rules_file_asks_before_anything_but_a_read() {
        let broken = LocalRules {
            source: RuleSource::Personal,
            path: PathBuf::from("/x/action-rules.json"),
            rules: parse_local("{ not json").map(|p| p.unwrap()),
        };
        assert!(broken.rules.is_err());
        let w = decided(
            None,
            std::slice::from_ref(&broken),
            "Write",
            json!({"path": "a.txt", "content": ""}),
        );
        assert_eq!(w.effect, Effect::Ask);
        assert!(w.reason.unwrap().contains("cannot be read"));
        let r = decided(None, &[broken], "Read", json!({"path": "a.txt"}));
        assert_eq!(r.effect, Effect::Allow);
        assert!(parse_local(r#"{"rules": [{"command_matches": "(", "effect": "deny"}]}"#).is_err());
    }

    #[test]
    fn rules_files_load_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let on = dir.path().join("on.json");
        let off = dir.path().join("off.json");
        std::fs::write(&on, r#"{"rules": [{"tool": "Bash", "effect": "deny"}]}"#).unwrap();
        std::fs::write(&off, r#"{"enabled": false, "default": "deny"}"#).unwrap();
        let got = load_local(&[
            (RuleSource::Personal, on.clone()),
            (RuleSource::Workspace, off),
            (RuleSource::Workspace, dir.path().join("missing.json")),
        ]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, on);
        assert_eq!(got[0].rules.as_ref().unwrap().rules.len(), 1);
    }

    #[test]
    fn unsigned_rules_are_never_called_a_policy() {
        for by in [RuleSource::Personal, RuleSource::Workspace] {
            for effect in [Effect::Ask, Effect::Deny] {
                let v = ActionVerdict {
                    effect,
                    rule: Some(0),
                    reason: Some("r".into()),
                    by,
                };
                let m = refusal_message("Bash", &v).unwrap();
                assert!(!m.contains("policy"), "{m}");
                assert!(m.contains(by.label()), "{m}");
            }
        }
    }
}
