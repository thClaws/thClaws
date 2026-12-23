//! dev-plan/78 C3b: the agent asks a person to take over the browser.
//!
//! A 2FA code, a CAPTCHA, a login the agent must not see: the agent calls
//! `BrowserHandoff` with the reason and its turn waits here. The person is
//! told in the app (a `browser_handoff` frame, and `browser_status` for a
//! tab that opens later) and on LINE when the folder is paired, with a link
//! straight to this agent's Browser tab. They take over the live view, then
//! hand back from that tab or by replying "done" on LINE. Only one hand-off
//! is open at a time; the agent never solves the step itself.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

pub const TIMEOUT: Duration = Duration::from_secs(20 * 60);

struct Pending {
    id: u64,
    reason: String,
    tx: oneshot::Sender<String>,
}

type Sink = Arc<dyn Fn(String) + Send + Sync>;

static PENDING: LazyLock<Mutex<Option<Pending>>> = LazyLock::new(Default::default);
static SINKS: LazyLock<Mutex<Vec<Sink>>> = LazyLock::new(Default::default);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Somewhere to send `browser_handoff` frames (the desktop window, a
/// `--serve` broadcast). Every sink gets every frame.
pub fn add_frame_sink(f: impl Fn(String) + Send + Sync + 'static) {
    SINKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Arc::new(f));
}

fn emit(frame: Value) {
    let sinks = SINKS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let s = frame.to_string();
    for f in sinks {
        f(s.clone());
    }
}

/// The open hand-off, as the Browser tab shows it.
pub fn status() -> Value {
    match &*PENDING.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(p) => json!({"id": p.id, "reason": p.reason}),
        None => Value::Null,
    }
}

pub fn is_pending() -> bool {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// The person is done. Returns false when nothing was waiting.
pub fn hand_back(note: &str) -> bool {
    let p = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    match p {
        Some(p) => {
            let _ = p.tx.send(note.trim().to_string());
            emit(json!({"type": "browser_handoff", "active": false, "id": p.id}));
            true
        }
        None => false,
    }
}

/// A chat reply that hands control back.
pub fn is_done_text(text: &str) -> bool {
    let t = text.trim().to_lowercase();
    let t = t.trim_end_matches(['.', '!', ' ']);
    [
        "done",
        "handback",
        "hand back",
        "back to you",
        "เสร็จ",
        "เสร็จแล้ว",
        "เรียบร้อย",
        "เรียบร้อยแล้ว",
        "ส่งคืน",
        "คืนให้",
        "ทำต่อได้",
        "ทำต่อได้เลย",
    ]
    .contains(&t)
}

/// The agent folder's slug when this engine runs one agent of a multi-agent
/// workspace (`<root>/.thclaws/bots/<slug>`).
fn agent_slug(cwd: &Path) -> Option<String> {
    crate::schedule::agent_workspace_root(cwd)?;
    cwd.file_name()?.to_str().map(str::to_string)
}

/// A link to this agent's Browser tab, when the engine knows its public URL
/// (`THCLAWS_PUBLIC_URL`, set by the cloud).
pub fn live_view_link(cwd: &Path) -> Option<String> {
    let base = std::env::var("THCLAWS_PUBLIC_URL").ok()?;
    let base = base.trim();
    if !(base.starts_with("https://") || base.starts_with("http://")) {
        return None;
    }
    let base = base.trim_end_matches('/');
    Some(match agent_slug(cwd) {
        Some(s) => format!("{base}/?agent={s}&tab=browser"),
        None => format!("{base}/?tab=browser"),
    })
}

pub fn message(reason: &str, link: Option<&str>) -> String {
    let where_ = match link {
        Some(l) => format!("เปิดหน้าจอ browser ของ agent: {l}"),
        None => "เปิดแท็บ Browser ใน thClaws".to_string(),
    };
    format!(
        "🖐 agent ขอให้คุณช่วยใน browser\n{reason}\n\n{where_}\nกด Take over ทำขั้นนี้เอง แล้วกด Hand back (หรือตอบ \"เสร็จแล้ว\" ที่นี่) ให้ agent ทำต่อ"
    )
}

fn notify_line(cwd: PathBuf, text: String) {
    let cfg = match crate::line::LineConfig::load_in(&cwd, crate::bridge::folder_trusted(&cwd)) {
        Ok(Some(c)) => c,
        _ => return,
    };
    tokio::spawn(async move {
        if let Err(e) = crate::line::LineClient::new(cfg).push(text).await {
            eprintln!("[browser-handoff] LINE push failed: {e}");
        }
    });
}

pub enum Outcome {
    Back(String),
    TimedOut,
    Busy,
}

/// Open a hand-off and wait for the person.
pub async fn request(reason: &str, timeout: Duration) -> Outcome {
    let (tx, rx) = oneshot::channel();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut g = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|p| !p.tx.is_closed()) {
            return Outcome::Busy;
        }
        *g = Some(Pending {
            id,
            reason: reason.to_string(),
            tx,
        });
    }
    // A turn stopped while it waits drops this future: close the hand-off
    // with it, or it would hold the slot (and the banner) until the timeout.
    let _open = CloseOnDrop(id);
    let cwd = std::env::current_dir().unwrap_or_default();
    let link = live_view_link(&cwd);
    emit(json!({
        "type": "browser_handoff",
        "active": true,
        "id": id,
        "reason": reason,
        "link": link,
    }));
    if tokio::runtime::Handle::try_current().is_ok() {
        notify_line(cwd, message(reason, link.as_deref()));
    }
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(note)) => Outcome::Back(note),
        Ok(Err(_)) => Outcome::Back(String::new()),
        Err(_) => Outcome::TimedOut,
    }
}

struct CloseOnDrop(u64);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let mut g = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|p| p.id == self.0) {
            *g = None;
            drop(g);
            emit(json!({"type": "browser_handoff", "active": false, "id": self.0}));
        }
    }
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_turn_waits_until_the_person_hands_back() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let s2 = seen.clone();
        add_frame_sink(move |f| s2.lock().unwrap().push(f));
        let waiter = tokio::spawn(async {
            request("ต้องใช้รหัส OTP", Duration::from_secs(5)).await
        });
        for _ in 0..50 {
            if is_pending() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(status()["reason"], "ต้องใช้รหัส OTP");
        assert!(matches!(
            request("second", Duration::from_secs(1)).await,
            Outcome::Busy
        ));
        assert!(hand_back(" ใส่รหัสแล้ว "));
        match waiter.await.unwrap() {
            Outcome::Back(n) => assert_eq!(n, "ใส่รหัสแล้ว"),
            _ => panic!("expected a hand-back"),
        }
        assert!(!is_pending());
        assert!(!hand_back("again"));
        let frames = seen.lock().unwrap().join("\n");
        assert!(frames.contains("\"active\":true") && frames.contains("\"active\":false"));
    }

    #[tokio::test]
    async fn a_hand_off_nobody_answers_times_out_and_closes() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(matches!(
            request("captcha", Duration::from_millis(50)).await,
            Outcome::TimedOut
        ));
        assert!(!is_pending());
    }

    #[tokio::test]
    async fn a_stopped_turn_closes_its_hand_off() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let waiter = tokio::spawn(async { request("captcha", Duration::from_secs(30)).await });
        for _ in 0..50 {
            if is_pending() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(is_pending());
        waiter.abort();
        let _ = waiter.await;
        assert!(!is_pending(), "a dropped wait must not hold the slot");
        let next = tokio::spawn(async { request("otp", Duration::from_secs(5)).await });
        for _ in 0..50 {
            if is_pending() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(status()["reason"], "otp");
        assert!(hand_back(""));
        assert!(matches!(next.await.unwrap(), Outcome::Back(_)));
    }

    #[test]
    fn done_words_and_links() {
        for t in ["done", "Done.", "เสร็จแล้ว", "ทำต่อได้เลย", " เรียบร้อย "]
        {
            assert!(is_done_text(t), "{t}");
        }
        for t in ["approve", "not done yet", "ยังไม่เสร็จ"] {
            assert!(!is_done_text(t), "{t}");
        }
        assert_eq!(
            agent_slug(Path::new("/workspace/.thclaws/bots/main")).as_deref(),
            Some("main")
        );
        assert_eq!(agent_slug(Path::new("/workspace")), None);
        let m = message(
            "ขั้น 2FA",
            Some("https://x.example/u/a/b/?agent=main&tab=browser"),
        );
        assert!(m.contains("ขั้น 2FA") && m.contains("tab=browser"));
    }
}
