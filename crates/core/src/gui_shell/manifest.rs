//! Manifest schema for GUI Shells.
//!
//! Every shell — built-in, user-installed, project-installed — ships a
//! manifest with these fields. The picker (Tier 2) reads them for
//! display; the bridge (Tier 3) reads `permissions` for gating.
//!
//! ## Two filenames, one schema
//!
//! The runtime registry discovers shells by `manifest.json`; the
//! authoring CLI (`shell new` / `check` / `pack` / `publish`) writes and
//! reads `shell.json`. Both parse [`ShellManifest`] — only the name
//! differed, which meant a folder scaffolded by `shell new` linted clean
//! and then never appeared in the picker, with nothing erroring
//! anywhere. [`find_manifest`] is the shared resolver: either name
//! works on either side.

use serde::{Deserialize, Serialize};

/// Accepted manifest filenames, in preference order.
pub const MANIFEST_NAMES: [&str; 2] = ["manifest.json", "shell.json"];

/// The manifest inside `dir`, whichever of [`MANIFEST_NAMES`] is
/// present. `None` when neither is.
pub fn find_manifest(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    MANIFEST_NAMES
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub entry: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Bridge ABI version the shell was written against. Tier 1 ships
    /// version "1"; bumps happen if a method is ever removed (we plan
    /// to keep the surface additive — semver-minor for new methods,
    /// semver-major only for removals).
    #[serde(default = "default_bridge_version")]
    pub min_bridge_version: String,
    /// Coarse permission strings. Examples: `"agent.run"`,
    /// `"tools.invoke:image_gen"`, `"session.read"`,
    /// `"fs.shell-scoped"`, `"network.outbound:example.com"`. Tier 1
    /// stores but does not enforce; Tier 3 enforces.
    #[serde(default)]
    pub permissions: Vec<String>,
}

fn default_bridge_version() -> String {
    "1".to_string()
}

/// Permission strings the authoring tools accept. `tools.invoke:<t>` and
/// `network.outbound:<host>` are prefix forms (any suffix allowed).
const ALLOWED_PERMISSION_PREFIXES: &[&str] = &[
    "agent.run",
    "session.read",
    "session.list",
    // Sessions bridge (thclaws.sessions.*): write = new/rename/delete a
    // session. read/list gate the read side.
    "session.write",
    // Memory bridge (thclaws.memory.*): read = view core memory (MEMORY.md);
    // write = overwrite it.
    "memory.read",
    "memory.write",
    // Schedule bridge (thclaws.schedule.* + thclaws.heartbeat.*): read =
    // list; write = create/delete/toggle + heartbeat interval.
    "schedule.read",
    "schedule.write",
    // Skills bridge (thclaws.skills.*): read = list/view; write =
    // save/delete PROJECT skills.
    "skills.read",
    "skills.write",
    // KMS write side (thclaws.knowledge.*): create a KMS + ingest docs.
    // (Read side is the existing `kms.read`.)
    "kms.write",
    // Composer mode selector (thclaws.mode.*): switch auto/ask.
    "mode.write",
    // Profile panel (thclaws.profile.*): engine-side identity facts.
    "profile.read",
    "fs.shell-scoped",
    "tools.invoke:",
    "network.outbound:",
    // Model widget (thclaws.model.*): read = view current + list;
    // write = switch the active model. Absent ⇒ the bridge rejects the
    // call and <thc-model> renders nothing.
    "model.read",
    "model.write",
    // Deterministic data APIs (no LLM): thclaws.kms.* / thclaws.research.*
    // let a shell read the knowledge base + research-job registry directly
    // instead of prompting the model for it.
    "kms.read",
    "research.read",
    // BYOK from a shell's settings surface (thclaws.keys.set): store a
    // provider API key. Write-only — there is no getter, so a shell can
    // set a key it was given but never read back one already stored.
    "keys.write",
    // Connectors = MCP servers (thclaws.connectors.*): read = list them
    // with live status; write = add an HTTP connector / remove one.
    // stdio connectors are never addable from a shell (that names a
    // command the engine spawns) — desktop `/mcp add` only.
    "connectors.read",
    "connectors.write",
    // One-shot completion on the active model (thclaws.llm.complete):
    // a language-model step in service of the shell's own UI, not the
    // user's conversation. Spends credits, hence its own permission.
    "llm.complete",
    // Plugins (thclaws.plugins.*): read = list installed bundles with
    // what they contribute; write = enable/disable/uninstall. Installing
    // is deliberately absent — it fetches and unpacks code.
    "plugins.read",
    "plugins.write",
    // dev-plan/39 Tier 3: the shell hosts its own approve/deny widget
    // (thclaws.approvals.*) for mutating tool calls instead of the
    // full-screen system modal. Declarative signal for the marketplace
    // install screen; the functional route is driven per-call by the
    // bridge sending `preferInline` once an approval handler is registered.
    "approval.inline",
    // AIServer Suite API v1 (thclaws.aiserver.request): the built-in
    // aiserver-suite shell's nine capabilities, called by the engine.
    "aiserver.use",
];

/// A `network.outbound:<host>` value usable as one CSP source: an optional
/// `http(s)://` or `ws(s)://` scheme, a host (`*.` allowed as its first
/// label) and an optional port, nothing else. Anything with a space, quote,
/// `;` or path could add directives to the shell's policy, so it is refused.
pub fn is_outbound_source(v: &str) -> bool {
    if v == "*" {
        return true;
    }
    let rest = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .find_map(|p| v.strip_prefix(p))
        .unwrap_or(v);
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    if let Some(p) = port {
        if !(p == "*" || (!p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))) {
            return false;
        }
    }
    let host = host.strip_prefix("*.").unwrap_or(host);
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl ShellManifest {
    /// The hosts this shell declared with `network.outbound:<host>`, as CSP
    /// sources. A value that isn't a plain host is dropped: a manifest on
    /// disk was not necessarily written through [`Self::validate`].
    ///
    /// A host given without a scheme is listed once per scheme: a bare
    /// host-source takes its scheme from the page, and a shell page has an
    /// opaque origin (sandboxed), which WebKit treats as matching no scheme
    /// at all — so `api.example.com` alone would block it on the Mac.
    pub fn outbound_sources(&self) -> Vec<String> {
        let mut out = Vec::new();
        for h in self
            .permissions
            .iter()
            .filter_map(|p| p.strip_prefix("network.outbound:"))
            .filter(|h| is_outbound_source(h))
        {
            let h = h.to_ascii_lowercase();
            if h == "*" || h.contains("://") {
                out.push(h);
            } else {
                for scheme in ["https", "http", "wss", "ws"] {
                    out.push(format!("{scheme}://{h}"));
                }
            }
        }
        out
    }

    /// Validate a manifest built from tool input before it's written to
    /// disk. Returns a human-readable error on the first problem so the
    /// model can fix and retry, rather than producing a shell that fails
    /// silently at load time.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if !is_kebab_id(&self.id) {
            return Err(format!(
                "invalid id '{}': must be lowercase kebab-case (a-z, 0-9, '-'), no slashes",
                self.id
            ));
        }
        for (field, val) in [
            ("name", &self.name),
            ("version", &self.version),
            ("entry", &self.entry),
        ] {
            if val.trim().is_empty() {
                return Err(format!("'{field}' must not be empty"));
            }
        }
        if self.entry.contains('/') || self.entry.contains("..") {
            return Err(format!(
                "entry '{}' must be a bare filename inside the shell folder",
                self.entry
            ));
        }
        for p in &self.permissions {
            let ok = ALLOWED_PERMISSION_PREFIXES.iter().any(|prefix| {
                if prefix.ends_with(':') {
                    p.starts_with(prefix) && p.len() > prefix.len()
                } else {
                    p == prefix
                }
            });
            if let Some(host) = p.strip_prefix("network.outbound:") {
                if !is_outbound_source(host) {
                    return Err(format!(
                        "invalid host in '{p}': give a host such as api.example.com, \
                         *.example.com, https://cdn.example.com or localhost:8470 \
                         (no path, spaces or quotes)"
                    ));
                }
            }
            if !ok {
                return Err(format!(
                    "unknown permission '{p}'. Allowed: agent.run, session.read, session.list, \
                     fs.shell-scoped, tools.invoke:<tool>, network.outbound:<host>, model.read, \
                     model.write, kms.read, research.read, keys.write, connectors.read, \
                     connectors.write, plugins.read, plugins.write, llm.complete, \
                     approval.inline, aiserver.use"
                ));
            }
        }
        Ok(())
    }
}

/// Lowercase kebab id: non-empty, no leading/trailing dash, only
/// `[a-z0-9-]`. Keeps ids safe as a single path segment.
fn is_kebab_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && !id.ends_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialises_minimal_manifest() {
        let json = r#"{
            "id": "session-explorer",
            "name": "Session Explorer",
            "version": "0.1.0",
            "description": "Tree-view past sessions.",
            "entry": "index.html",
            "permissions": ["agent.run", "session.read"]
        }"#;
        let m: ShellManifest = serde_json::from_str(json).unwrap();
        assert_eq!(m.id, "session-explorer");
        assert_eq!(m.min_bridge_version, "1");
        assert_eq!(m.permissions.len(), 2);
    }

    fn manifest_with(perms: &[&str]) -> ShellManifest {
        ShellManifest {
            id: "demo".into(),
            name: "Demo".into(),
            version: "0.1.0".into(),
            description: "d".into(),
            entry: "index.html".into(),
            icon: None,
            min_bridge_version: "1".into(),
            permissions: perms.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn validate_accepts_model_flags() {
        assert!(manifest_with(&["model.read", "model.write"])
            .validate()
            .is_ok());
    }

    #[test]
    fn validate_accepts_data_api_flags() {
        assert!(manifest_with(&["kms.read", "research.read"])
            .validate()
            .is_ok());
    }

    #[test]
    fn outbound_hosts_are_plain_csp_sources_only() {
        for ok in [
            "api.example.com",
            "*.example.com",
            "https://cdn.example.com",
            "localhost:8470",
            "wss://x.io:443",
            "*",
        ] {
            assert!(is_outbound_source(ok), "{ok}");
        }
        for bad in [
            "",
            "a b.com",
            "x.com; script-src *",
            "'unsafe-eval'",
            "x.com/path",
            "-x.com",
            "x..com",
            "x.com:abc",
            "javascript:x",
        ] {
            assert!(!is_outbound_source(bad), "{bad}");
        }
        let m = manifest_with(&[
            "network.outbound:API.Example.com",
            "network.outbound:x.com; default-src *",
            "agent.run",
        ]);
        assert_eq!(
            m.outbound_sources(),
            ["https", "http", "wss", "ws"]
                .map(|s| format!("{s}://api.example.com"))
                .to_vec()
        );
        assert!(m.validate().is_err());
        let m = manifest_with(&["network.outbound:https://cdn.example.com"]);
        assert_eq!(
            m.outbound_sources(),
            vec!["https://cdn.example.com".to_string()]
        );
        assert!(manifest_with(&["network.outbound:cdn.example.com"])
            .validate()
            .is_ok());
    }

    #[test]
    fn validate_rejects_unknown_permission() {
        assert!(manifest_with(&["model.delete"]).validate().is_err());
    }
}
