//! dev-plan/78 phase 10a: open rooms from the desktop.
//!
//! The person signed in to the cloud (the `thc_` CLI token) reads and posts in
//! their rooms through the engine, so the token never reaches the webview.
//! This agent folder can also join a room as a `poll` agent: its `rk_` token is
//! kept like the cloud token (keychain, else the user `.env`), and while the
//! window is open a watcher long-polls the room and runs each work item through
//! [`crate::room::run`], the same turn a cloud runner takes.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Joined {
    pub base: String,
    pub room_id: String,
    pub room_name: String,
    pub member_id: String,
    pub handle: String,
}

fn joined_path(agent_root: &Path) -> PathBuf {
    agent_root
        .join(".thclaws")
        .join("state")
        .join("rooms")
        .join("joined.json")
}

pub fn joined(agent_root: &Path) -> Vec<Joined> {
    std::fs::read_to_string(joined_path(agent_root))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_joined(agent_root: &Path, list: &[Joined]) -> Result<()> {
    let p = joined_path(agent_root);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(list)?)?;
    Ok(())
}

/// Only the rooms api and the prompt library (dev-plan/79 phase 3), and
/// nothing that climbs out of them.
pub fn allowed_path(path: &str) -> bool {
    ["/api/rooms", "/api/prompts"].iter().any(|root| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
    }) && !path.contains("..")
        && !path.contains('#')
}

fn token_slot(member_id: &str) -> (String, String) {
    let id: String = member_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    (
        format!("room-{id}"),
        format!("THCLAWS_ROOM_TOKEN_{}", id.to_uppercase()),
    )
}

fn store_token(member_id: &str, token: &str) -> Result<()> {
    let (key, env) = token_slot(member_id);
    match crate::secrets::resolved_backend() {
        crate::secrets::Backend::Keychain => crate::secrets::set(&key, token)?,
        crate::secrets::Backend::Dotenv => {
            crate::dotenv::upsert_user_env(&env, token)?;
        }
    }
    std::env::set_var(&env, token);
    Ok(())
}

fn load_token(member_id: &str) -> Option<String> {
    let (key, env) = token_slot(member_id);
    std::env::var(&env)
        .ok()
        .or_else(|| crate::secrets::get(&key))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

fn drop_token(member_id: &str) {
    let (key, env) = token_slot(member_id);
    match crate::secrets::resolved_backend() {
        crate::secrets::Backend::Keychain => {
            let _ = crate::secrets::clear(&key);
        }
        crate::secrets::Backend::Dotenv => {
            let _ = crate::dotenv::upsert_user_env(&env, "");
        }
    }
    std::env::remove_var(&env);
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

async fn body_of(resp: reqwest::Response) -> (u16, Value) {
    let code = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let v = serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text));
    (code, v)
}

/// One rooms-api call as the signed-in person.
pub async fn api(
    base: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<(u16, Value)> {
    if !allowed_path(path) {
        return Err(Error::Config(format!("path not allowed: {path}")));
    }
    let token =
        crate::cloud::token().ok_or_else(|| Error::Config("not signed in to the cloud".into()))?;
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let c = client();
    let req = match method {
        "GET" => c.get(&url),
        "POST" => c.post(&url),
        "PATCH" => c.patch(&url),
        "DELETE" => c.delete(&url),
        m => return Err(Error::Config(format!("method {m} not allowed"))),
    };
    let req = match body {
        Some(b) => req.json(&b),
        None => req,
    };
    let resp = req
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| Error::Tool(format!("rooms: {e}")))?;
    Ok(body_of(resp).await)
}

/// Attach a file as the signed-in person; returns the file id.
pub async fn upload(base: &str, room_id: &str, name: &str, data: Vec<u8>) -> Result<String> {
    let token =
        crate::cloud::token().ok_or_else(|| Error::Config("not signed in to the cloud".into()))?;
    let path = format!("/api/rooms/{room_id}/files");
    if !allowed_path(&path) {
        return Err(Error::Config("bad room id".into()));
    }
    let resp = client()
        .post(format!("{}{path}", base.trim_end_matches('/')))
        .bearer_auth(token)
        .header("X-Filename", urlencoding::encode(name).to_string())
        .header("Content-Type", "application/octet-stream")
        .body(data)
        .send()
        .await
        .map_err(|e| Error::Tool(format!("upload: {e}")))?;
    let (code, v) = body_of(resp).await;
    match v.get("id").and_then(Value::as_str) {
        Some(id) if code < 300 => Ok(id.to_string()),
        _ => Err(Error::Tool(format!(
            "upload refused ({code}): {}",
            detail(&v)
        ))),
    }
}

/// Save an attachment under `<workspace>/rooms/<room>/files/`.
pub async fn download(
    base: &str,
    room_id: &str,
    file_id: &str,
    name: &str,
    ws_root: &Path,
) -> Result<PathBuf> {
    let token =
        crate::cloud::token().ok_or_else(|| Error::Config("not signed in to the cloud".into()))?;
    let path = format!("/api/rooms/{room_id}/files/{file_id}");
    if !allowed_path(&path) {
        return Err(Error::Config("bad file id".into()));
    }
    let resp = client()
        .get(format!("{}{path}", base.trim_end_matches('/')))
        .bearer_auth(token)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| Error::Tool(format!("download: {e}")))?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| Error::Tool(format!("download: {e}")))?;
    let short: String = room_id.chars().filter(|c| *c != '-').take(8).collect();
    let dir = ws_root.join("rooms").join(short).join("files");
    std::fs::create_dir_all(&dir)?;
    let p = dir.join(crate::email::safe_filename(name));
    std::fs::write(&p, &bytes)?;
    Ok(p)
}

fn detail(v: &Value) -> String {
    v.get("detail")
        .map(|d| {
            d.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| d.to_string())
        })
        .unwrap_or_else(|| v.to_string())
        .chars()
        .take(200)
        .collect()
}

/// Add this agent folder to a room as a poll agent and start answering.
pub async fn join(
    base: &str,
    agent_root: &Path,
    room_id: &str,
    handle: &str,
    binary: PathBuf,
) -> Result<Joined> {
    let (code, v) = api(
        base,
        "POST",
        &format!("/api/rooms/{room_id}/agents"),
        Some(serde_json::json!({ "handle": handle, "adapter": "poll" })),
    )
    .await?;
    if code >= 300 {
        return Err(Error::Tool(detail(&v)));
    }
    let token = v.get("token").and_then(Value::as_str).unwrap_or_default();
    let member_id = v
        .pointer("/agent/id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if token.is_empty() || member_id.is_empty() {
        return Err(Error::Tool("the room gave no agent token".into()));
    }
    store_token(&member_id, token)?;
    let (_, room) = api(base, "GET", &format!("/api/rooms/{room_id}"), None).await?;
    let j = Joined {
        base: base.trim_end_matches('/').to_string(),
        room_id: room_id.to_string(),
        room_name: room
            .pointer("/room/name")
            .or_else(|| room.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        member_id,
        handle: handle.to_string(),
    };
    let mut list = joined(agent_root);
    list.retain(|x| x.room_id != j.room_id);
    list.push(j.clone());
    save_joined(agent_root, &list)?;
    start(agent_root, &j, binary);
    Ok(j)
}

/// Take this agent folder out of a room.
pub async fn leave(agent_root: &Path, room_id: &str) -> Result<()> {
    let mut list = joined(agent_root);
    let Some(j) = list.iter().find(|x| x.room_id == room_id).cloned() else {
        return Ok(());
    };
    stop(agent_root, room_id);
    let _ = api(
        &j.base,
        "DELETE",
        &format!("/api/rooms/{}/members/{}", j.room_id, j.member_id),
        None,
    )
    .await;
    drop_token(&j.member_id);
    list.retain(|x| x.room_id != room_id);
    save_joined(agent_root, &list)
}

type Watchers = Mutex<HashMap<String, Arc<AtomicBool>>>;

fn watchers() -> &'static Watchers {
    static W: OnceLock<Watchers> = OnceLock::new();
    W.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(agent_root: &Path, room_id: &str) -> String {
    format!("{}#{room_id}", agent_root.display())
}

pub fn watching(agent_root: &Path, room_id: &str) -> bool {
    watchers()
        .lock()
        .map(|w| w.contains_key(&key(agent_root, room_id)))
        .unwrap_or(false)
}

fn stop(agent_root: &Path, room_id: &str) {
    if let Ok(mut w) = watchers().lock() {
        if let Some(flag) = w.remove(&key(agent_root, room_id)) {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

/// Start a watcher for every room this folder joined. Idempotent.
pub fn resume(agent_root: &Path, binary: PathBuf) {
    for j in joined(agent_root) {
        start(agent_root, &j, binary.clone());
    }
}

fn start(agent_root: &Path, j: &Joined, binary: PathBuf) {
    let flag = Arc::new(AtomicBool::new(false));
    {
        let Ok(mut w) = watchers().lock() else { return };
        let k = key(agent_root, &j.room_id);
        if w.contains_key(&k) {
            return;
        }
        w.insert(k, flag.clone());
    }
    let root = agent_root.to_path_buf();
    let j = j.clone();
    tokio::spawn(async move {
        watch(root, j, binary, flag).await;
    });
}

/// A work item from `/events`, made ready for [`crate::room::run`].
pub fn work_from_event(v: &Value, j: &Joined, token: &str) -> Option<crate::room::Work> {
    let mut v = v.clone();
    let o = v.as_object_mut()?;
    o.insert("token".into(), Value::String(token.to_string()));
    o.insert(
        "reply_url".into(),
        Value::String(format!("/api/rooms/{}/messages", j.room_id)),
    );
    o.insert("base".into(), Value::String(j.base.clone()));
    serde_json::from_value(v).ok()
}

async fn watch(root: PathBuf, j: Joined, binary: PathBuf, stop_flag: Arc<AtomicBool>) {
    let c = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let mut after: Option<i64> = None;
    let mut backoff = 2u64;
    eprintln!("[room] watching {} as @{}", j.room_name, j.handle);
    while !stop_flag.load(Ordering::Relaxed) {
        let Some(token) = load_token(&j.member_id) else {
            eprintln!(
                "[room] no token for @{} in {}; stopped",
                j.handle, j.room_name
            );
            break;
        };
        let wait = if after.is_some() { 20 } else { 0 };
        let mut url = format!("{}/api/rooms/{}/events?wait={wait}", j.base, j.room_id);
        if let Some(a) = after {
            url.push_str(&format!("&after={a}"));
        }
        let resp = c.get(&url).bearer_auth(&token).send().await;
        let (code, v) = match resp {
            Ok(r) => body_of(r).await,
            Err(e) => {
                eprintln!("[room] {}: {e}", j.room_name);
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(60);
                continue;
            }
        };
        if code == 401 || code == 404 {
            eprintln!(
                "[room] @{} is no longer in {}; stopped",
                j.handle, j.room_name
            );
            break;
        }
        if code >= 300 {
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(60);
            continue;
        }
        backoff = 2;
        if let Some(a) = v.get("after").and_then(Value::as_i64) {
            after = Some(a);
        }
        let Some(w) = v
            .get("work")
            .filter(|w| !w.is_null())
            .and_then(|w| work_from_event(w, &j, &token))
        else {
            continue;
        };
        let (root2, bin2) = (root.clone(), binary.clone());
        let id = w.work_id.clone();
        let done = tokio::task::spawn_blocking(move || crate::room::run(&root2, &w, &bin2)).await;
        match done {
            Ok(Ok(())) => eprintln!("[room] {id} answered"),
            Ok(Err(e)) => eprintln!("[room] {id} failed: {e}"),
            Err(e) => eprintln!("[room] {id} panicked: {e}"),
        }
    }
    if let Ok(mut w) = watchers().lock() {
        w.remove(&key(&root, &j.room_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j() -> Joined {
        Joined {
            base: "https://demo.thclaws.ai".into(),
            room_id: "r1".into(),
            room_name: "ทีมขาย".into(),
            member_id: "m1".into(),
            handle: "เดสก์".into(),
        }
    }

    #[test]
    fn only_rooms_paths_reach_the_cloud() {
        assert!(allowed_path("/api/rooms"));
        assert!(allowed_path("/api/rooms/abc/events?after=3&wait=20"));
        assert!(allowed_path("/api/prompts"));
        assert!(allowed_path("/api/prompts/abc/use"));
        assert!(!allowed_path("/api/promptsx"));
        assert!(!allowed_path("/api/prompts/../me"));
        assert!(!allowed_path("/api/me/quota"));
        assert!(!allowed_path("/api/rooms/../me"));
        assert!(!allowed_path("/api/roomsx"));
    }

    #[test]
    fn an_event_work_item_answers_to_its_site_with_the_agent_token() {
        let ev = serde_json::json!({
            "work_id": "w1",
            "room": {"id": "r1", "name": "ทีมขาย"},
            "agent": {"id": "m1", "handle": "เดสก์"},
            "instruction": {"from": "สมชาย", "text": "@เดสก์ สรุป", "route": "mention"},
            "history": []
        });
        let w = work_from_event(&ev, &j(), "rk_x").unwrap();
        assert_eq!(w.token, "rk_x");
        assert_eq!(w.reply_url, "/api/rooms/r1/messages");
        assert_eq!(w.base.as_deref(), Some("https://demo.thclaws.ai"));
        assert!(!crate::room::build_prompt(
            &w,
            &crate::room::Files {
                rel: "rooms/r1/w1".into(),
                got: vec![]
            }
        )
        .contains("rk_x"));
    }

    #[test]
    fn joined_rooms_round_trip() {
        let d = tempfile::tempdir().unwrap();
        save_joined(d.path(), &[j()]).unwrap();
        assert_eq!(joined(d.path()), vec![j()]);
        assert!(joined(&d.path().join("none")).is_empty());
    }
}
