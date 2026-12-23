//! dev-plan/78 C3a: what a browser click or keystroke will hit, read from the
//! page rather than from the model.
//!
//! playwright-mcp's action tools take a human `element` description, which
//! the model writes, and a `target`: a ref from the last snapshot or a CSS
//! selector. Only the ref can be checked. Every browser tool result is read
//! here for the page URL and the snapshot (inline, or the `page-*.yml` file an
//! action result links to), and a ref is resolved to the role and accessible
//! name the page itself gave that element. Anything else (a selector, a stale
//! or unknown ref, a coordinate click, a key press on whatever has focus) is
//! `Unknown`, and dp76's strictest-effect rule applies to it.

use super::actions::Target;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

#[derive(Default)]
struct PageState {
    url: Option<String>,
    refs: HashMap<String, (String, String)>,
}

static PAGE: LazyLock<Mutex<PageState>> = LazyLock::new(Default::default);
static USED: AtomicBool = AtomicBool::new(false);

/// Whether this engine has run a browser tool yet.
pub fn used() -> bool {
    USED.load(Ordering::Relaxed)
}

/// Drop the refs: a person changed the page under them.
pub fn forget() {
    PAGE.lock().unwrap_or_else(|e| e.into_inner()).refs.clear();
}

static ELEMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^\s*-\s+([A-Za-z][\w-]*)(?:\s+"((?:[^"\\]|\\.)*)")?[^\n]*?\[ref=([A-Za-z0-9_-]+)\]"#,
    )
    .unwrap()
});
static URL_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^-\s+Page URL:\s*(\S+)\s*$").unwrap());
static SNAPSHOT_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[Snapshot\]\(([^)\s]+\.yml)\)").unwrap());
static REF_LIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z]?\d+$").unwrap());
static PERSON_STEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)captcha|i'?m not a robot|turnstile|one[- ]time (?:pass)?code|verification code|\botp\b|\b2fa\b|two[- ]factor|รหัส\s*otp|รหัสยืนยัน|รหัสผ่านครั้งเดียว|ไม่ใช่โปรแกรมอัตโนมัติ",
    )
    .unwrap()
});

/// dev-plan/78 C3b: said after a browser result whose page asks for a step
/// only a person may do.
pub const PERSON_STEP_HINT: &str = "[thClaws] This page asks for a CAPTCHA or a one-time/verification code. Do not try to solve, read or guess it: call BrowserHandoff and ask the user to do this step.";

/// The bare tool name of a browser MCP tool (`browser__browser_click` →
/// `browser_click`), `None` for anything else.
pub fn browser_leaf(tool: &str) -> Option<&str> {
    let leaf = tool
        .split_once(crate::mcp::MCP_NAME_SEPARATOR)
        .map_or(tool, |(_, t)| t);
    leaf.starts_with("browser_").then_some(leaf)
}

/// Tools that act on one element of the page.
const ELEMENT_TOOLS: &[&str] = &[
    "browser_click",
    "browser_type",
    "browser_hover",
    "browser_select_option",
];

/// Tools that act on the page with no element we can name: several targets,
/// coordinates, the focused element, or code.
const BLIND_TOOLS: &[&str] = &[
    "browser_press_key",
    "browser_fill_form",
    "browser_drag",
    "browser_evaluate",
    "browser_run_code",
    "browser_file_upload",
    "browser_mouse_click_xy",
    "browser_mouse_drag_xy",
    "browser_mouse_move_xy",
    "browser_mouse_down",
    "browser_mouse_up",
    "browser_mouse_wheel",
];

/// Whether this browser tool acts on the page (so it gets an element target).
pub fn is_page_action(leaf: &str) -> bool {
    ELEMENT_TOOLS.contains(&leaf) || BLIND_TOOLS.contains(&leaf)
}

fn unquote(s: &str) -> String {
    s.replace("\\\"", "\"").replace("\\\\", "\\")
}

fn parse_refs(text: &str) -> HashMap<String, (String, String)> {
    text.lines()
        .filter_map(|l| ELEMENT.captures(l))
        .map(|c| {
            (
                c[3].to_string(),
                (
                    c[1].to_string(),
                    c.get(2).map(|m| unquote(m.as_str())).unwrap_or_default(),
                ),
            )
        })
        .collect()
}

fn read_linked(link: &str, base: &Path) -> Option<String> {
    let p = Path::new(link);
    let name = p.file_name()?.to_str()?;
    if !(name.starts_with("page-") && name.ends_with(".yml")) {
        return None;
    }
    let path: PathBuf = if p.is_absolute() {
        p.into()
    } else {
        base.join(p)
    };
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > 4 * 1024 * 1024 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Read a browser tool's result for the page URL and a fresh snapshot. A page
/// action with no readable snapshot leaves the refs unknown: the page may have
/// changed under them. Returns a hint for the model when the page asks for a
/// step only a person may do.
pub fn observe(tool: &str, text: &str) -> Option<&'static str> {
    observe_in(tool, text, &crate::workdir::current_workdir())
}

pub fn observe_in(tool: &str, text: &str, base: &Path) -> Option<&'static str> {
    let leaf = browser_leaf(tool)?;
    USED.store(true, Ordering::Relaxed);
    let mut page = PAGE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = URL_LINE.captures_iter(text).last() {
        page.url = Some(c[1].to_string());
    }
    let inline = text.contains("```yaml");
    let snapshot = if inline {
        Some(text.to_string())
    } else {
        SNAPSHOT_LINK
            .captures(text)
            .and_then(|c| read_linked(&c[1], base))
    };
    let hint = snapshot
        .as_deref()
        .filter(|s| PERSON_STEP.is_match(s))
        .map(|_| PERSON_STEP_HINT);
    match snapshot {
        Some(s) => page.refs = parse_refs(&s),
        None if is_page_action(leaf)
            || leaf == "browser_navigate"
            || leaf == "browser_navigate_back" =>
        {
            page.refs.clear()
        }
        None => {}
    }
    hint
}

/// The element a page action will hit, or `Unknown`.
pub fn resolve(leaf: &str, input: &Value) -> Target {
    if !ELEMENT_TOOLS.contains(&leaf) {
        return Target::Unknown;
    }
    let Some(r) = ["target", "ref"]
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
        .map(str::trim)
    else {
        return Target::Unknown;
    };
    if !REF_LIKE.is_match(r) {
        return Target::Unknown;
    }
    let page = PAGE.lock().unwrap_or_else(|e| e.into_inner());
    match page.refs.get(r) {
        Some((role, name)) => Target::Element {
            url: page.url.clone().unwrap_or_default(),
            role: role.clone(),
            name: name.clone(),
        },
        None => Target::Unknown,
    }
}

#[cfg(test)]
pub fn reset() {
    *PAGE.lock().unwrap() = PageState::default();
}

#[cfg(test)]
pub fn set_used(v: bool) {
    USED.store(v, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SNAP: &str = "### Page\n- Page URL: https://shop.example/cart\n- Page Title: Checkout\n### Snapshot\n```yaml\n- generic [active] [ref=e1]:\n  - heading \"ตะกร้า\" [level=1] [ref=e2]\n  - link \"ดูสินค้า\" [ref=e3] [cursor=pointer]:\n    - /url: \"#x\"\n  - button \"ชำระเงิน 1,200 บาท\" [ref=e4]\n  - textbox \"ชื่อ\" [ref=e5]\n  - generic [ref=e6]: กดตรงนี้\n```";

    fn el(t: Target) -> (String, String, String) {
        match t {
            Target::Element { url, role, name } => (url, role, name),
            other => panic!("not an element: {other:?}"),
        }
    }

    #[test]
    fn a_ref_resolves_to_what_the_page_says_not_what_the_model_says() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        observe_in("browser__browser_snapshot", SNAP, Path::new("/nonexistent"));
        let t = resolve(
            "browser_click",
            &json!({"element": "the harmless view link", "target": "e4"}),
        );
        assert_eq!(
            el(t),
            (
                "https://shop.example/cart".into(),
                "button".into(),
                "ชำระเงิน 1,200 บาท".into()
            )
        );
        assert_eq!(
            el(resolve("browser_type", &json!({"target": "e5"}))).1,
            "textbox"
        );
        assert_eq!(el(resolve("browser_click", &json!({"target": "e6"}))).2, "");
    }

    #[test]
    fn selectors_unknown_refs_and_blind_tools_are_unknown() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        observe_in("browser__browser_snapshot", SNAP, Path::new("/nonexistent"));
        for input in [
            json!({"target": "#pay"}),
            json!({"target": "button:has-text('ชำระ')"}),
            json!({"target": "e99"}),
            json!({"element": "pay button"}),
        ] {
            assert_eq!(resolve("browser_click", &input), Target::Unknown, "{input}");
        }
        for leaf in [
            "browser_press_key",
            "browser_mouse_click_xy",
            "browser_fill_form",
            "browser_evaluate",
        ] {
            assert_eq!(
                resolve(leaf, &json!({"target": "e4"})),
                Target::Unknown,
                "{leaf}"
            );
        }
    }

    #[test]
    fn an_action_without_a_readable_snapshot_forgets_the_refs() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        observe_in("browser__browser_snapshot", SNAP, Path::new("/nonexistent"));
        observe_in(
            "browser__browser_click",
            "### Page\n- Page URL: https://shop.example/pay\n### Snapshot\n- [Snapshot](.thclaws/state/browser-output/page-1.yml)",
            Path::new("/nonexistent"),
        );
        assert_eq!(
            resolve("browser_click", &json!({"target": "e4"})),
            Target::Unknown
        );
    }

    #[test]
    fn the_linked_snapshot_file_is_read() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join(".thclaws/state/browser-output");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("page-2.yml"), "- button \"โอนเงิน\" [ref=e9]\n").unwrap();
        std::fs::write(out.join("notes.yml"), "- button \"x\" [ref=e1]\n").unwrap();
        observe_in(
            "browser__browser_click",
            "### Page\n- Page URL: https://bank.example/t\n### Snapshot\n- [Snapshot](.thclaws/state/browser-output/page-2.yml)",
            dir.path(),
        );
        let (url, role, name) = el(resolve("browser_click", &json!({"target": "e9"})));
        assert_eq!(
            (url.as_str(), role.as_str(), name.as_str()),
            ("https://bank.example/t", "button", "โอนเงิน")
        );
        observe_in(
            "browser__browser_click",
            "- [Snapshot](.thclaws/state/browser-output/notes.yml)",
            dir.path(),
        );
        assert_eq!(
            resolve("browser_click", &json!({"target": "e1"})),
            Target::Unknown
        );
    }

    #[test]
    fn a_captcha_or_code_page_tells_the_model_to_ask_a_person() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        let otp =
            "- Page URL: https://bank.example/otp\n```yaml\n- textbox \"รหัส OTP\" [ref=e3]\n```";
        assert_eq!(
            observe_in("browser__browser_snapshot", otp, Path::new("/nonexistent")),
            Some(PERSON_STEP_HINT)
        );
        let cap = "```yaml\n- iframe \"reCAPTCHA\" [ref=e7]\n```";
        assert!(observe_in("browser__browser_navigate", cap, Path::new("/nonexistent")).is_some());
        assert_eq!(
            observe_in("browser__browser_snapshot", SNAP, Path::new("/nonexistent")),
            None
        );
        assert!(used());
    }

    #[test]
    fn other_tools_are_ignored() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        observe_in("Read", SNAP, Path::new("/nonexistent"));
        assert_eq!(
            resolve("browser_click", &json!({"target": "e4"})),
            Target::Unknown
        );
        assert_eq!(
            browser_leaf("browser__browser_click"),
            Some("browser_click")
        );
        assert_eq!(browser_leaf("browser_click"), Some("browser_click"));
        assert_eq!(browser_leaf("mail__send_email"), None);
    }
}
