//! `BrowserHandoff`: the agent asks a person to do one step in the browser
//! (dev-plan/78 C3b). See [`crate::browser_handoff`].

use super::{req_str, Tool};
use crate::browser_handoff::{self, Outcome};
use crate::error::Result;
use async_trait::async_trait;
use serde_json::{json, Value};

pub const BROWSER_GATE: &str = "browser-used";

pub struct BrowserHandoffTool;

#[async_trait]
impl Tool for BrowserHandoffTool {
    fn name(&self) -> &'static str {
        "BrowserHandoff"
    }

    fn description(&self) -> &'static str {
        "Ask a person to take over the browser for one step you must not or cannot do: a CAPTCHA, a \
         2FA or one-time code, a password or login, a payment confirmation. Never try to solve a \
         CAPTCHA or guess a code. The person is notified (in the app, and on LINE when it is \
         connected) with a link to the live view; your turn waits until they hand control back. \
         Say in `reason` exactly what they need to do, in the user's language. After it returns, \
         take a fresh browser_snapshot: the page will have changed."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "reason": {
                    "type": "string",
                    "description": "What the person should do, e.g. \"กรอกรหัส OTP ที่ส่งไปที่มือถือของคุณ แล้วกดยืนยัน\""
                }
            },
            "required": ["reason"]
        })
    }

    fn requires_gate(&self) -> Option<&'static str> {
        Some(BROWSER_GATE)
    }

    async fn call(&self, input: Value) -> Result<String> {
        let reason = req_str(&input, "reason")?.trim().to_string();
        let out = browser_handoff::request(&reason, browser_handoff::TIMEOUT).await;
        crate::policy::browser_page::forget();
        Ok(match out {
            Outcome::Back(note) if note.is_empty() || browser_handoff::is_done_text(&note) => {
                "The person handed control back. Take a browser_snapshot before you continue."
                    .to_string()
            }
            Outcome::Back(note) => format!(
                "The person handed control back with a note: {note}\nTake a browser_snapshot before you continue."
            ),
            Outcome::TimedOut => format!(
                "No one took over within {} minutes. Stop here and tell the user what is waiting for them in the browser.",
                browser_handoff::TIMEOUT.as_secs() / 60
            ),
            Outcome::Busy => {
                "A hand-off is already open; wait for it instead of opening another.".to_string()
            }
        })
    }
}
