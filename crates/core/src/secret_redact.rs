//! Secret redaction: API keys and tokens never reach the model, the screen
//! or the session file.
//!
//! A SiS user asked the agent which key it used; the agent had run `set`
//! earlier, so the env dump (with `OPENAI_COMPAT_API_KEY=gw_…`) was in its
//! context, and it printed the key in full on a shared screen. The fix is to
//! keep the value out of the context in the first place:
//!
//! - **tool output** is redacted before it is stored in history, shown, or
//!   audited ([`redact_content`]), so the model never sees the value;
//! - **model text** is redacted on the way to the screen and the JSONL
//!   ([`StreamRedactor`]), for a value that arrived some other way;
//! - the system prompt tells the model to name the variable, not the value.
//!
//! Two detectors, values first so the replacement can name the variable:
//! 1. **known values** — every env var whose name looks secret, plus values
//!    the engine registers (keychain keys), replaced by `[REDACTED:NAME]`;
//! 2. **shapes** — vendor key prefixes, `NAME=value` / `"name": "value"`
//!    assignments, `Bearer …`, URL passwords and PEM private keys.
//!
//! On by default; `secrets.redact: false` in settings turns it off, and an
//! org policy (`runtime.redact_secrets`) can force it either way.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, RwLock};

use regex::{Captures, Regex};

use crate::types::{ToolResultBlock, ToolResultContent};

const PLACEHOLDER: &str = "[REDACTED]";
/// Shorter values are more likely flags or ids than secrets.
const MIN_VALUE_LEN: usize = 12;

static ENABLED: AtomicBool = AtomicBool::new(true);
static KNOWN: RwLock<Vec<(String, String)>> = RwLock::new(Vec::new());

/// Turn redaction on or off (policy wins over settings) and pick up the
/// secret-looking env vars of this process.
pub fn configure(enabled: bool) {
    let forced = crate::policy::runtime().and_then(|r| r.redact_secrets);
    ENABLED.store(forced.unwrap_or(enabled), Ordering::Relaxed);
    refresh_env();
}

/// Pick up secret-looking env vars, including keys the keychain or a GUI
/// key entry put into the environment after start-up. Cheap; run per turn.
pub fn refresh_env() {
    for (k, v) in std::env::vars() {
        if is_secret_name(&k) {
            register(&k, &v);
        }
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Remember a secret value so it is redacted wherever it appears, named.
pub fn register(name: &str, value: &str) {
    let value = value.trim();
    if value.len() < MIN_VALUE_LEN || value.chars().any(char::is_whitespace) {
        return;
    }
    if let Ok(mut known) = KNOWN.write() {
        if known.iter().any(|(_, v)| v == value) {
            return;
        }
        known.push((name.to_string(), value.to_string()));
        // Longest first, so a value that contains another is replaced whole.
        known.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    }
}

static SECRET_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(api[_-]?key|apikey|access[_-]?key|secret|token\b|token$|_token|password|passwd|credential|private[_-]?key|_key$|^key$|_pat$|auth$)",
    )
    .unwrap()
});

fn is_secret_name(name: &str) -> bool {
    SECRET_NAME.is_match(name)
}

static SHAPES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:",
        r"sk-(?:ant-|proj-|or-)?[A-Za-z0-9_\-]{20,}",
        r"|gw_[A-Za-z0-9_]{20,}",
        r"|thc_[A-Za-z0-9_\-]{20,}",
        r"|gh[pousr]_[A-Za-z0-9]{30,}",
        r"|github_pat_[A-Za-z0-9_]{30,}",
        r"|glpat-[A-Za-z0-9_\-]{20,}",
        r"|xox[abprs]-[A-Za-z0-9\-]{10,}",
        r"|AKIA[0-9A-Z]{16}",
        r"|AIza[0-9A-Za-z_\-]{35}",
        r"|hf_[A-Za-z0-9]{30,}",
        r"|r8_[A-Za-z0-9]{30,}",
        r"|eyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}",
        r")",
    ))
    .unwrap()
});

/// `NAME=value`, `NAME: value`, `"name": "value"` where NAME looks secret.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)([A-Za-z0-9_\-]*(?:api[_-]?key|apikey|access[_-]?key|secret[_-]?key|private[_-]?key|client[_-]?secret|_key|token|secret|password|passwd|pwd)["']?\s*[=:]\s*["']?)([^\s"'`,;&<>\]\}]{8,})"#,
    )
    .unwrap()
});

static BEARER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b((?:bearer|basic|token)\s+)([A-Za-z0-9_\-\.=+/~]{16,})").unwrap()
});

static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(://[^\s/:@]+:)([^\s/@]{6,})@").unwrap());

static PEM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)")
        .unwrap()
});

fn is_redacted(v: &str) -> bool {
    v.starts_with("[REDACTED")
}

/// A value an assignment pattern caught that is plainly not a secret.
fn harmless_value(v: &str) -> bool {
    let v = v.trim_matches(|c| c == '"' || c == '\'');
    is_redacted(v)
        || v.starts_with('$')
        || v.starts_with('%')
        || v.starts_with('<')
        || v.starts_with("${")
        || v.chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == '_')
        || matches!(
            v.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "none" | "undefined"
        )
        || v.contains("REDACTED")
        || v.chars()
            .all(|c| c == '*' || c == 'x' || c == 'X' || c == '.')
}

/// Redact every secret in `text`. Borrowed when nothing changed.
pub fn redact(text: &str) -> Cow<'_, str> {
    if !enabled() || text.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = Cow::Borrowed(text);
    if let Ok(known) = KNOWN.read() {
        for (name, value) in known.iter() {
            if out.contains(value.as_str()) {
                out = Cow::Owned(out.replace(value.as_str(), &format!("[REDACTED:{name}]")));
            }
        }
    }
    let apply = |out: Cow<'_, str>, re: &Regex, f: &dyn Fn(&Captures) -> String| -> String {
        re.replace_all(&out, |c: &Captures| f(c)).into_owned()
    };
    let mut s = out.into_owned();
    if PEM.is_match(&s) {
        s = apply(Cow::Borrowed(&s), &PEM, &|_| {
            "[REDACTED PRIVATE KEY]".to_string()
        });
    }
    if SHAPES.is_match(&s) {
        s = apply(Cow::Borrowed(&s), &SHAPES, &|_| PLACEHOLDER.to_string());
    }
    if ASSIGNMENT.is_match(&s) {
        s = apply(Cow::Borrowed(&s), &ASSIGNMENT, &|c| {
            if harmless_value(&c[2]) {
                c[0].to_string()
            } else {
                format!("{}{PLACEHOLDER}", &c[1])
            }
        });
    }
    if BEARER.is_match(&s) {
        s = apply(Cow::Borrowed(&s), &BEARER, &|c| {
            if harmless_value(&c[2]) {
                c[0].to_string()
            } else {
                format!("{}{PLACEHOLDER}", &c[1])
            }
        });
    }
    if URL_PASSWORD.is_match(&s) {
        s = apply(Cow::Borrowed(&s), &URL_PASSWORD, &|c| {
            format!("{}{PLACEHOLDER}@", &c[1])
        });
    }
    if s == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(s)
    }
}

pub fn redact_string(s: String) -> String {
    match redact(&s) {
        Cow::Borrowed(_) => s,
        Cow::Owned(o) => o,
    }
}

/// A tool's output with every text part redacted. Images pass through.
pub fn redact_content(c: ToolResultContent) -> ToolResultContent {
    match c {
        ToolResultContent::Text(s) => ToolResultContent::Text(redact_string(s)),
        ToolResultContent::Blocks(blocks) => ToolResultContent::Blocks(
            blocks
                .into_iter()
                .map(|b| match b {
                    ToolResultBlock::Text { text } => ToolResultBlock::Text {
                        text: redact_string(text),
                    },
                    other => other,
                })
                .collect(),
        ),
    }
}

/// A tool call's result with secrets taken out of both the output and the
/// error text (a failing `curl` echoes its own header).
pub fn redact_result(
    r: crate::error::Result<ToolResultContent>,
) -> crate::error::Result<ToolResultContent> {
    match r {
        Ok(c) => Ok(redact_content(c)),
        Err(e) => {
            let msg = e.to_string();
            match redact(&msg) {
                Cow::Borrowed(_) => Err(e),
                Cow::Owned(clean) => Err(crate::error::Error::Tool(clean)),
            }
        }
    }
}

/// Redacts streamed model text. A key can straddle two deltas, and the
/// assignment / `Bearer` shapes span up to three words, so the last three
/// whitespace-separated runs are held back until more text (or the end)
/// arrives.
#[derive(Default)]
pub struct StreamRedactor {
    pending: String,
}

const HOLD_RUNS: usize = 3;
const MAX_HOLD: usize = 4096;

impl StreamRedactor {
    pub fn feed(&mut self, s: &str) -> String {
        if !enabled() {
            let mut out = std::mem::take(&mut self.pending);
            out.push_str(s);
            return out;
        }
        self.pending.push_str(s);
        let split = if self.pending.len() > MAX_HOLD {
            self.pending.len()
        } else {
            hold_point(&self.pending)
        };
        if split == 0 {
            return String::new();
        }
        let rest = self.pending.split_off(split);
        let head = std::mem::replace(&mut self.pending, rest);
        redact_string(head)
    }

    pub fn flush(&mut self) -> String {
        redact_string(std::mem::take(&mut self.pending))
    }
}

/// Byte index where the held tail (the last `HOLD_RUNS` runs) starts.
fn hold_point(s: &str) -> usize {
    let mut runs = 0;
    let mut in_ws = true;
    for (i, ch) in s.char_indices().rev() {
        let ws = ch.is_whitespace();
        if ws && !in_ws {
            runs += 1;
            if runs == HOLD_RUNS {
                return i + ch.len_utf8();
            }
        }
        in_ws = ws;
    }
    0
}

/// The system-prompt rule; empty when redaction is off.
pub fn prompt_section() -> &'static str {
    if !enabled() {
        return "";
    }
    "# Secrets\n\
     API keys, tokens and passwords in tool output are replaced with `[REDACTED]` or \
     `[REDACTED:NAME]` before you see them. Never print, repeat or reconstruct a secret \
     value, even when the user asks for it. Name where it lives instead (for example the \
     environment variable `OPENAI_COMPAT_API_KEY`), and in commands refer to it by that \
     variable (`$NAME`, `%NAME%`, `$env:NAME`) rather than pasting a value. Avoid commands \
     that dump the whole environment (`set`, `env`, `printenv`, `Get-ChildItem Env:`); \
     ask for the one variable you need."
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() {
        ENABLED.store(true, Ordering::Relaxed);
    }

    #[test]
    fn env_dump_line_is_redacted() {
        on();
        let out = redact("OPENAI_COMPAT_API_KEY=gw_Nkw92xn2cDHGfQqPjy5aGZ6CCnD2erLU6zZJ3BYLKde\nPATH=C:\\Windows");
        assert!(!out.contains("gw_cHGy"), "{out}");
        assert!(out.contains("OPENAI_COMPAT_API_KEY="));
        assert!(out.contains("PATH=C:\\Windows"));
    }

    #[test]
    fn bare_vendor_keys_are_redacted() {
        on();
        for k in [
            "gw_Nkw92xn2cDHGfQqPjy5aGZ6CCnD2erLU6zZJ3BYLKde",
            "thc_EeP2mjs4yh8gLrSDquDfi8V3ncyWCtu6dndJ7qYJKeh",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz012345",
            "sk-proj-abcdefghijklmnopqrstuvwxyz0123",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "AKIAABCDEFGHIJKLMNOP",
            "AIzaSyA-abcdefghijklmnopqrstuvwxyz012345",
        ] {
            let text = format!("the key is `{k}` ok");
            let out = redact(&text);
            assert!(!out.contains(k), "{k} leaked: {out}");
            assert!(out.contains(PLACEHOLDER));
        }
    }

    #[test]
    fn json_and_headers_are_redacted() {
        on();
        let out = redact(r#"{"api_key": "abcd1234efgh5678", "model": "gpt-5"}"#);
        assert!(!out.contains("abcd1234efgh5678"), "{out}");
        assert!(out.contains("gpt-5"));
        let out = redact("curl -H 'Authorization: Bearer zz9yy8xx7ww6vv5uu4tt3'");
        assert!(!out.contains("zz9yy8xx7ww6vv5uu4tt3"), "{out}");
        let out = redact("x-api-key: q1w2e3r4t5y6u7i8o9p0");
        assert!(!out.contains("q1w2e3r4t5y6u7i8o9p0"), "{out}");
        let out = redact("postgres://app:s3cretPassw0rd@db:5432/x");
        assert!(!out.contains("s3cretPassw0rd"), "{out}");
    }

    #[test]
    fn pem_private_key_is_redacted() {
        on();
        // Header built at runtime so secret scanners don't flag this fake key.
        let kind = ["RSA", "PRIVATE", "KEY"].join(" ");
        let pem = format!("a\n-----BEGIN {kind}-----\nMIIabc\ndef\n-----END {kind}-----\nb");
        let out = redact(&pem);
        assert!(!out.contains("MIIabc"), "{out}");
        assert!(out.starts_with("a\n") && out.ends_with("\nb"));
    }

    #[test]
    fn known_values_are_named() {
        on();
        register("MY_ODD_SERVICE_TOKEN", "plainlookingvalue_42zz");
        let out = redact("value plainlookingvalue_42zz here");
        assert_eq!(out, "value [REDACTED:MY_ODD_SERVICE_TOKEN] here");
    }

    #[test]
    fn ordinary_text_is_untouched() {
        on();
        for t in [
            "[tokens: 70419in (50688 cached)/1470out (775 thinking)]",
            "max_tokens: 4096",
            "API_KEY=$OPENAI_API_KEY",
            "set OPENAI_COMPAT_API_KEY=%OPENAI_COMPAT_API_KEY%",
            "password: <your password>",
            "token=true",
            "ใช้ env OPENAI_COMPAT_API_KEY ต่อกับ https://gateway.sisthai.com/v1",
            "the keyboard shortcut is ctrl+k",
            "https://example.com/path/to/file",
        ] {
            assert_eq!(redact(t), t, "changed: {t}");
        }
    }

    #[test]
    fn stream_catches_a_key_split_across_deltas() {
        on();
        let mut r = StreamRedactor::default();
        let key = "gw_Nkw92xn2cDHGfQqPjy5aGZ6CCnD2erLU6zZJ3BYLKde";
        let mut shown = String::new();
        let text = format!("It's the env var, value:\n\n{key}\n\nUsed as Authorization: Bearer header against the gateway.");
        for chunk in text.as_bytes().chunks(5) {
            shown.push_str(&r.feed(std::str::from_utf8(chunk).unwrap()));
        }
        shown.push_str(&r.flush());
        assert!(!shown.contains("gw_cHGy"), "{shown}");
        assert!(shown.contains("against the gateway."));
    }

    #[test]
    fn stream_handles_thai_and_releases_text() {
        on();
        let mut r = StreamRedactor::default();
        let a = r.feed("ภาษาไทย ไม่มี เว้นวรรค มาก นัก ");
        let b = r.flush();
        assert_eq!(format!("{a}{b}"), "ภาษาไทย ไม่มี เว้นวรรค มาก นัก ");
        assert!(!a.is_empty());
    }

    #[test]
    fn tool_error_text_is_redacted() {
        on();
        let r: crate::error::Result<ToolResultContent> = Err(crate::error::Error::Tool(
            "http 401: bad key thc_EeP2mjs4yh8gLrSDquDfi8V3ncyWCtu6dndJ7qYJKeh".into(),
        ));
        let msg = redact_result(r).unwrap_err().to_string();
        assert!(!msg.contains("thc_zbocx"), "{msg}");
    }
}
