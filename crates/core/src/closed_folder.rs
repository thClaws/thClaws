//! The folder rule. Once text from a collection closed to cloud AI was used
//! in a folder, that folder answers only with models that run on this box,
//! until every such collection is opened by its owner or a person releases
//! the folder in Settings.
//!
//! The lock lives in `<workspace>/.thclaws/closed.json`, outside the
//! gitignored `state/`, so a clone or a copy carries it. It stores a digest
//! of each collection's name and a neutral label, never the name: the file
//! travels with git, the name stays on the box.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const FILE: &str = ".thclaws/closed.json";
/// Where the round-4 trial put it; still read.
const OLD_FILE: &str = ".thclaws/state/closed.json";
const KEY_PREFIX: &str = "sha256:";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Lock {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub locked: Vec<Entry>,
    /// A mark that named no collection was used: nothing can free it but a
    /// release in Settings.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unnamed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub key: String,
    pub label: String,
}

impl Lock {
    pub fn is_empty(&self) -> bool {
        self.locked.is_empty() && !self.unnamed
    }

    pub fn keys(&self) -> Vec<String> {
        self.locked.iter().map(|e| e.key.clone()).collect()
    }

    /// A lock nobody can read: only a release frees it.
    fn unknown() -> Self {
        Lock {
            version: 1,
            locked: Vec::new(),
            unnamed: true,
        }
    }

    fn merge(&mut self, other: Lock) {
        self.unnamed |= other.unnamed;
        for e in other.locked {
            if !self.locked.iter().any(|x| x.key == e.key) {
                self.locked.push(e);
            }
        }
    }

    /// Adds `collections`; true when anything was new.
    fn add(&mut self, collections: &[String], unnamed: bool) -> bool {
        let mut changed = unnamed && !self.unnamed;
        self.unnamed |= unnamed;
        for c in collections.iter().filter(|c| !c.is_empty()) {
            let key = key_of(c);
            if !self.locked.iter().any(|e| e.key == key) {
                let label = format!("คลัง {}", self.locked.len() + 1);
                self.locked.push(Entry { key, label });
                changed = true;
            }
        }
        changed
    }
}

/// A collection's digest; a mark may already carry one (from a lock below).
pub fn key_of(collection: &str) -> String {
    if collection.starts_with(KEY_PREFIX) {
        return collection.to_string();
    }
    let d = Sha256::digest(collection.as_bytes());
    let hex: String = d.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("{KEY_PREFIX}{hex}")
}

pub fn is_key(c: &str) -> bool {
    c.starts_with(KEY_PREFIX)
}

#[cfg(test)]
thread_local! {
    /// Tests turn the rule on per thread, with a folder of their own, so
    /// they neither lock the crate's folder nor each other.
    static TEST_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static TEST_CLOUD: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_cloud(v: Option<bool>) {
    TEST_CLOUD.with(|c| c.set(v));
}

#[cfg(test)]
pub(crate) fn set_test_root(dir: Option<PathBuf>) {
    TEST_ROOT.with(|r| *r.borrow_mut() = dir);
}

/// Whether the rule runs: always, except in tests that did not ask for it.
pub fn active() -> bool {
    #[cfg(test)]
    {
        TEST_ROOT.with(|r| r.borrow().is_some())
    }
    #[cfg(not(test))]
    {
        true
    }
}

/// The folder the person opened: the member's folder in a shared pod, the
/// workspace root under a host, else the process folder.
pub fn root() -> PathBuf {
    #[cfg(test)]
    if let Some(r) = TEST_ROOT.with(|r| r.borrow().clone()) {
        return r;
    }
    if crate::workdir::workdir_is_scoped() {
        return crate::workdir::current_workdir();
    }
    crate::workdir::workspace_root()
}

/// `None` only when nothing is there. Whatever stands in the lock's place and
/// can't be read as a whole lock of a version we know (damaged, emptied, newer,
/// no permission, a folder, a dead link) counts as locked, unnamed.
fn read_file(p: &Path) -> Option<Lock> {
    if let Err(e) = std::fs::symlink_metadata(p) {
        return match e.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => None,
            _ => Some(Lock::unknown()),
        };
    }
    let Ok(raw) = std::fs::read(p) else {
        return Some(Lock::unknown());
    };
    let Ok(s) = std::str::from_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw)) else {
        return Some(Lock::unknown());
    };
    if let Ok(mut l) = serde_json::from_str::<Lock>(s) {
        if l.is_empty() || l.version > 1 {
            l.unnamed = true;
        }
        return Some(l);
    }
    // the trial's form: a list of names, "" for an unnamed mark
    match serde_json::from_str::<Vec<String>>(s) {
        Ok(names) if !names.is_empty() => {
            let mut l = Lock::default();
            l.add(&names, names.iter().any(String::is_empty));
            Some(l)
        }
        _ => Some(Lock::unknown()),
    }
}

/// Every file that can hold a lock of `dir`: its own, the trial's, and those
/// of the agents kept in it (the v2→v3 upgrade moves `.thclaws` into
/// `.thclaws/bots/main/` while the work files stay in `dir`).
fn lock_files(dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![dir.join(FILE), dir.join(OLD_FILE)];
    if let Ok(rd) = std::fs::read_dir(dir.join(".thclaws/bots")) {
        for e in rd.flatten() {
            v.push(e.path().join(FILE));
            v.push(e.path().join(OLD_FILE));
        }
    }
    v
}

/// The lock kept in `dir` itself, if any.
pub fn read_at(dir: &Path) -> Option<Lock> {
    let mut out: Option<Lock> = None;
    for f in lock_files(dir) {
        if let Some(l) = read_file(&f) {
            out.get_or_insert_default().merge(l);
        }
    }
    out
}

/// The locks of `dir` and of every folder above it, merged.
fn read_up(dir: &Path) -> Option<Lock> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mut out: Option<Lock> = None;
    for d in dir.ancestors() {
        if let Some(l) = read_at(d) {
            out.get_or_insert_default().merge(l);
        }
    }
    out
}

/// The lock that applies here: the workspace's, the agent's own folder's, and
/// those of the folders above (AGENTS.md of a folder above is read too, and the
/// question promised that everything inside is locked).
pub fn locked() -> Option<Lock> {
    if !active() {
        return None;
    }
    let mut dirs = vec![root()];
    if let Ok(cwd) = std::env::current_dir() {
        if !dirs.contains(&cwd) {
            dirs.push(cwd);
        }
    }
    let mut out: Option<Lock> = None;
    for d in dirs {
        if let Some(l) = read_up(&d) {
            out.get_or_insert_default().merge(l);
        }
    }
    out
}

/// Lock the workspace for `collections`. True when the folder holds them all
/// afterwards; false = the file could not be written, so the text must not be
/// used here.
pub fn lock(collections: &[String], unnamed: bool) -> bool {
    if !active() {
        return true;
    }
    let dir = root();
    let path = dir.join(FILE);
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    // two chats may lock at once: one after the other, nobody reads a half file
    use fs2::FileExt;
    let guard = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join("closed.lck"));
    if let Ok(g) = &guard {
        let _ = g.lock_exclusive();
    }
    let mut have = read_at(&dir).unwrap_or_default();
    if !have.add(collections, unnamed) && path.is_file() {
        return true;
    }
    have.version = 1;
    let tmp = parent.join(format!("closed.json.{}.tmp", std::process::id()));
    let ok = std::fs::write(
        &tmp,
        serde_json::to_string_pretty(&have).unwrap_or_default(),
    )
    .and_then(|_| std::fs::rename(&tmp, &path))
    .is_ok();
    if ok {
        crate::audit::record_folder_lock(&have.keys(), have.unnamed);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    ok
}

/// Whether the workspace already holds every one of `collections`.
pub fn covers(collections: &[String], unnamed: bool) -> bool {
    let Some(l) = locked() else {
        return false;
    };
    (!unnamed || l.unnamed)
        && collections
            .iter()
            .filter(|c| !c.is_empty())
            .all(|c| l.locked.iter().any(|e| e.key == key_of(c)))
}

/// Remove the workspace's lock (Settings, a person). Refused when the org
/// policy takes the button away.
pub fn release() -> Result<(), String> {
    release_at(&root())
}

pub fn release_at(dir: &Path) -> Result<(), String> {
    if !release_allowed() {
        return Err("องค์กรของคุณไม่อนุญาตให้ปลดล็อกโฟลเดอร์".into());
    }
    let had = read_at(dir);
    for p in lock_files(dir) {
        if std::fs::symlink_metadata(&p).is_ok() {
            if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            }
            .map_err(|e| e.to_string())?;
        }
    }
    if let Some(l) = had {
        crate::audit::record_folder_release(&l.keys(), l.unnamed);
    }
    let real = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if let Some(up) = real.ancestors().skip(1).find(|d| read_at(d).is_some()) {
        return Err(format!(
            "ยังล็อกอยู่ เพราะโฟลเดอร์ {} ที่อยู่เหนือขึ้นไปถูกล็อก เปิดโฟลเดอร์นั้นแล้วปลดล็อกที่นั่น",
            up.display()
        ));
    }
    Ok(())
}

pub fn release_allowed() -> bool {
    crate::policy::active()
        .and_then(|p| p.policy.policies.closed_collections.as_ref())
        .is_none_or(|c| c.folder_release)
}

/// Whether every collection of `l` is open to cloud AI now. An unnamed lock
/// never is.
pub async fn reopened(l: &Lock) -> bool {
    if l.unnamed || l.locked.is_empty() {
        return false;
    }
    let Some(list) = namespaces().await else {
        return false;
    };
    l.locked.iter().all(|e| {
        list.iter().any(|n| {
            n.get("namespace")
                .and_then(Value::as_str)
                .is_some_and(|ns| key_of(ns) == e.key)
                && n.get("cloud_ok").and_then(Value::as_bool) == Some(true)
        })
    })
}

/// The Suite's list of collections for this key, or `None`.
pub async fn namespaces() -> Option<Vec<Value>> {
    let v = namespaces_raw().await?;
    v.as_array()
        .or_else(|| v.get("namespaces").and_then(Value::as_array))
        .cloned()
}

/// `GET /v1/namespaces` as the RAG engine answers it for this key.
async fn namespaces_raw() -> Option<Value> {
    let rag = crate::aiserver::rag_url().await?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let mut rq = client.get(format!("{}/v1/namespaces", rag.trim_end_matches('/')));
    if let Some(k) = std::env::var("AISERVER_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
    {
        rq = rq.header("X-API-Key", k.trim());
    }
    rq.send().await.ok()?.json::<Value>().await.ok()
}

/// No cloud model can be reached from here: the box says so
/// (`cloud_available: false`) and thClaws itself holds no way off the box.
/// Any doubt = a cloud model is possible.
pub async fn no_cloud() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_CLOUD.with(|c| c.get()) {
        return !v;
    }
    if crate::cloudgate::cloud_reachable() {
        return false;
    }
    let Some(v) = namespaces_raw().await else {
        return false;
    };
    if v.get("cloud_available").and_then(Value::as_bool) != Some(false) {
        return false;
    }
    crate::cloudgate::no_off_box_provider()
}

/// The locked collections this key owns on the Suite (`role: owner`), by
/// their real name: the ones the window may offer to open.
pub async fn owned(l: &Lock) -> Vec<String> {
    let list = namespaces().await.unwrap_or_default();
    l.locked
        .iter()
        .filter_map(|e| {
            list.iter().find_map(|n| {
                let ns = n.get("namespace").and_then(Value::as_str)?;
                (key_of(ns) == e.key
                    && n.get("role").and_then(Value::as_str) == Some("owner")
                    && n.get("cloud_ok").and_then(Value::as_bool) != Some(true))
                .then(|| ns.to_string())
            })
        })
        .collect()
}

/// The Suite's id for a namespace: its first `/` becomes `:`.
pub fn collection_id(namespace: &str) -> String {
    namespace.replacen('/', ":", 1)
}

/// The owner opens `namespace` to cloud AI on the Suite. Only after a person
/// confirmed in the window; true when the Suite says it is open now.
pub async fn open_collection(namespace: &str) -> Result<(), String> {
    // the Suite's API (:8100), not the engine named in `rag.base_url`: only the
    // API has this route
    let api = std::env::var("THCLAWS_AISERVER_API")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .ok_or("ติดต่อ AI Server ไม่ได้")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let id = urlencoding::encode(&collection_id(namespace)).into_owned();
    let mut rq = client
        .patch(format!(
            "{}/v1/rag/collections/{id}",
            api.trim_end_matches('/')
        ))
        .json(&serde_json::json!({"cloud_ok": true}));
    if let Some(k) = std::env::var("AISERVER_API_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
    {
        rq = rq.header("X-API-Key", k.trim());
    }
    let resp = rq
        .send()
        .await
        .map_err(|_| "ติดต่อ AI Server ไม่ได้".to_string())?;
    match resp.status().as_u16() {
        403 => return Err("เฉพาะเจ้าของคลังเปิดได้".into()),
        404 => return Err("ไม่พบคลังนี้".into()),
        s if !(200..300).contains(&s) => return Err(format!("AI Server ตอบ {s}")),
        _ => {}
    }
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    let open = v
        .get("cloud_ok")
        .or_else(|| v.get("collection").and_then(|c| c.get("cloud_ok")))
        .and_then(Value::as_bool)
        == Some(true);
    if open {
        Ok(())
    } else {
        Err("AI Server ยังไม่เปิดคลังนี้".into())
    }
}

/// The window's own question before an owner opens a collection (dgx's
/// wording, the same as on the Suite's page).
pub fn open_question(namespace: &str) -> String {
    format!(
        "ให้คลัง \"{namespace}\" ใช้ AI บนคลาวด์ได้? ข้อความจากทุกเอกสารในคลังนี้จะส่งออกนอกเครื่องได้ \
         รวมถึงแชตเก่าและไฟล์ที่ AI เขียนจากคลังนี้ไว้แล้ว\n\n\
         โฟลเดอร์นี้จะใช้ AI บนคลาวด์ได้อีกครั้งเมื่อทุกคลังที่ล็อกไว้เปิดแล้ว"
    )
}

/// Names to show: the real name when the box knows it, else the label.
pub async fn shown_names(l: &Lock) -> String {
    let Some(list) = namespaces().await else {
        let n = l.locked.len();
        let mut s = if n > 0 {
            format!("ที่ปิดไว้ {n} คลัง (ดูชื่อไม่ได้ เพราะติดต่อ AI Server ไม่ได้)")
        } else {
            String::new()
        };
        if l.unnamed {
            if !s.is_empty() {
                s.push_str(", ");
            }
            s.push_str("ที่ไม่ระบุชื่อ");
        }
        return s;
    };
    let mut out: Vec<String> = l
        .locked
        .iter()
        .map(|e| {
            list.iter()
                .filter_map(|n| n.get("namespace").and_then(Value::as_str))
                .find(|ns| key_of(ns) == e.key)
                .map(|ns| format!("\"{ns}\""))
                .unwrap_or_else(|| e.label.clone())
        })
        .collect();
    if l.unnamed {
        out.push("ที่ไม่ระบุชื่อ".into());
    }
    out.join(", ")
}

/// The window's own question before a release; a page can't answer it.
pub fn release_question(dir: &Path) -> String {
    format!(
        "ปลดล็อกโฟลเดอร์ {}?\n\nโฟลเดอร์นี้เคยใช้ข้อมูลจากคลังที่เจ้าของไม่ให้ส่งไป AI บนคลาวด์ \
         ถ้าปลดล็อก AI บนคลาวด์จะอ่านแชตและไฟล์ในโฟลเดอร์นี้ได้อีก รวมถึงสิ่งที่ได้มาจากคลังนั้น \
         การปลดล็อกจะถูกบันทึกไว้",
        dir.display()
    )
}

/// What a cloud model is told in a locked folder.
pub fn refusal(model: &str, names: &str) -> String {
    let model = model.rsplit('/').next().unwrap_or(model);
    format!(
        "โฟลเดอร์นี้เคยใช้ข้อมูลจากคลัง {names} ซึ่งเจ้าของไม่ให้ส่งไป AI บนคลาวด์ \
         จึงใช้ {model} ในโฟลเดอร์นี้ไม่ได้ ใช้โมเดลในเครื่องต่อ ให้เจ้าของคลังเปิดให้ใช้บนคลาวด์ \
         หรือเริ่มงานอื่นในโฟลเดอร์ใหม่ (อย่าคัดลอกไฟล์จากโฟลเดอร์นี้ไป)"
    )
}

/// What `/cloud push` and the publish commands say in a locked folder.
pub fn upload_refusal(names: &str) -> String {
    format!(
        "โฟลเดอร์นี้ใช้ข้อมูลจากคลัง {names} ซึ่งเจ้าของไม่ให้ส่งไป AI บนคลาวด์ \
         จึงส่งขึ้นคลาวด์ไม่ได้ ให้เจ้าของคลังเปิดให้ใช้บนคลาวด์ก่อน"
    )
}

/// Every lock at `dir` or in a folder below it (what an upload of `dir`
/// would carry), merged.
pub fn anywhere_under(dir: &Path) -> Option<Lock> {
    let mut out = read_up(dir);
    for d in locked_dirs_under(dir) {
        if let Some(l) = read_at(&d) {
            out.get_or_insert_default().merge(l);
        }
    }
    out
}

/// `Some(reason)` when uploading `dir` must be refused: a lock there or
/// below, or the workspace's own.
pub async fn upload_check(dir: &Path) -> Option<String> {
    if !active() {
        return None;
    }
    let mut l = anywhere_under(dir);
    if let Some(w) = locked() {
        l.get_or_insert_default().merge(w);
    }
    let l = l?;
    if reopened(&l).await {
        return None;
    }
    Some(upload_refusal(&shown_names(&l).await))
}

/// The lock of the nearest locked folder holding `path`, up to the root.
pub fn lock_holding(path: &Path) -> Option<Lock> {
    if !active() {
        return None;
    }
    let dir = if path.is_dir() { path } else { path.parent()? };
    read_up(dir)
}

const WALK_MAX_ENTRIES: usize = 1_000_000;

/// Folders below `dir` (not `dir` itself) that hold a lock, wherever they
/// are: build/ and node_modules/ travel with an upload too.
pub fn locked_dirs_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > WALK_MAX_ENTRIES {
                return out;
            }
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let name = e.file_name();
            if name == ".thclaws" || name == ".git" {
                continue;
            }
            let p = e.path();
            // a look into every folder would cost two stats each: only those
            // with a `.thclaws` can hold a lock
            if p.join(".thclaws").exists() && read_at(&p).is_some() {
                out.push(p.clone());
            }
            stack.push(p);
        }
    }
    out
}

/// The locks a path lies in, below or beside the workspace (its own and the
/// ones above are [`locked`]'s). The path is resolved first: `a//b`, `./`,
/// `..`, links and other-case names all name the same folder.
struct Reach {
    own: Vec<PathBuf>,
    seen: std::collections::HashMap<PathBuf, Option<Lock>>,
    out: Option<Lock>,
}

impl Reach {
    fn path(&mut self, p: &Path) {
        // a file that is gone (moved, deleted) still names its folder
        let Some(p) = p.ancestors().find_map(|a| a.canonicalize().ok()) else {
            return;
        };
        let dir = if p.is_dir() {
            p
        } else {
            match p.parent() {
                Some(d) => d.to_path_buf(),
                None => return,
            }
        };
        if let Some(l) = self.dir(&dir) {
            self.out.get_or_insert_default().merge(l);
        }
    }

    fn dir(&mut self, d: &Path) -> Option<Lock> {
        if self.own.iter().any(|o| o.starts_with(d)) {
            return None;
        }
        if let Some(l) = self.seen.get(d) {
            return l.clone();
        }
        let mut l = read_at(d);
        if let Some(up) = d.parent().and_then(|u| self.dir(u)) {
            l.get_or_insert_default().merge(up);
        }
        self.seen.insert(d.to_path_buf(), l.clone());
        l
    }
}

/// `Some(reason)` when `path` lies in a locked folder other than the one that
/// is open: a copy of it here would leave its lock behind.
pub fn other_folder_locked(path: &Path) -> Option<String> {
    reached(&serde_json::json!({ "path": path.to_string_lossy() }), "").map(|_| {
        "ไฟล์นี้อยู่ในโฟลเดอร์ที่ล็อกให้ใช้ได้เฉพาะโมเดลในเครื่อง จึงนำมาเก็บในโฟลเดอร์นี้ไม่ได้ \
         ให้เปิดโฟลเดอร์นั้นแล้วทำงานที่นั่น"
            .to_string()
    })
}

fn path_strings(v: &Value, key: &str, paths: &mut Vec<String>, commands: &mut Vec<String>) {
    match v {
        Value::String(s) if matches!(key, "command" | "cmd") => commands.push(s.clone()),
        Value::String(s) if s.len() <= 4096 && !s.contains('\n') && !s.is_empty() => {
            paths.push(s.strip_prefix("file://").unwrap_or(s).to_string())
        }
        Value::Array(a) => a.iter().for_each(|x| path_strings(x, key, paths, commands)),
        Value::Object(o) => o
            .iter()
            .for_each(|(k, x)| path_strings(x, k, paths, commands)),
        _ => {}
    }
}

/// The words of a shell command, quotes and backslashes taken off; separators
/// come back as empty words. Quoted code also yields the pieces inside it.
fn words(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut w = String::new();
    let mut q: Option<char> = None;
    let mut it = cmd.chars().peekable();
    let flush = |w: &mut String, out: &mut Vec<String>| {
        if !w.is_empty() {
            out.push(std::mem::take(w));
        }
    };
    while let Some(c) = it.next() {
        match (q, c) {
            (Some(k), c) if c == k => q = None,
            (Some('"') | None, '\\') if !cfg!(windows) => w.extend(it.next()),
            (Some(_), c) => w.push(c),
            (None, '"' | '\'') => q = Some(c),
            (None, c) if c.is_whitespace() && c != '\n' => flush(&mut w, &mut out),
            (None, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '`' | '\n') => {
                flush(&mut w, &mut out);
                out.push(String::new());
            }
            (None, c) => w.push(c),
        }
    }
    flush(&mut w, &mut out);
    let mut inner = Vec::new();
    for w in &out {
        if w.contains(['\'', '"', '(', '=', ',']) {
            inner.extend(
                w.split(['\'', '"', '(', ')', '=', ',', ' ', ';'])
                    .filter(|p| p.contains(['/', '\\']))
                    .map(str::to_string),
            );
        }
    }
    out.extend(inner);
    out
}

/// Paths a word with wildcards stands for, resolved in `base`.
fn expand(base: &Path, word: &str) -> Vec<PathBuf> {
    let mut at = vec![if Path::new(word).is_absolute() {
        PathBuf::from("/")
    } else {
        base.to_path_buf()
    }];
    let mut budget = 20_000usize;
    for part in word.split('/').filter(|p| !p.is_empty()) {
        if !part.contains(['*', '?', '[', '{']) {
            at.iter_mut().for_each(|p| p.push(part));
            continue;
        }
        let Ok(g) = globset::Glob::new(part).map(|g| g.compile_matcher()) else {
            return Vec::new();
        };
        let mut next = Vec::new();
        for p in at {
            for e in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                budget = budget.saturating_sub(1);
                if budget == 0 {
                    return next;
                }
                if g.is_match(e.file_name()) {
                    next.push(e.path());
                }
            }
        }
        at = next;
    }
    at
}

fn reads_whole_trees(cmd: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?x) \b[ef]?grep\b [^;|&\n]* \s-(-recursive|[a-zA-Z]*[rR]) | (^|[\s;|&(])(rg|ag|ack|xargs|tar|zip|rsync)\s
              | \bfind\b [^;\n]* (-exec|-ok|\|) | \$\(\s*(find|ls)\b | `\s*(find|ls)\b | \bcp\s [^;|&\n]*-[a-zA-Z]*[rRa] | \*\*",
        )
        .expect("static regex")
    });
    RE.is_match(cmd)
}

/// The locks of other folders that a tool call reached: a path in its input,
/// or at the head of a line of its output, lies in one. For a shell command
/// also wildcards, `cd`, and commands that read whole trees. A command that
/// builds a path itself (`python -c …`) is not seen.
pub fn reached(input: &Value, output: &str) -> Option<Lock> {
    if !active() {
        return None;
    }
    let real = |p: PathBuf| p.canonicalize().unwrap_or(p);
    let r = real(root());
    let mut bases = vec![r.clone()];
    if let Ok(c) = std::env::current_dir().map(real) {
        #[cfg(not(test))]
        if !bases.contains(&c) {
            bases.push(c);
        }
        #[cfg(test)]
        let _ = c;
    }
    let mut x = Reach {
        own: bases.clone(),
        seen: Default::default(),
        out: None,
    };
    if let Some(c) = input.get("cwd").and_then(Value::as_str) {
        let c = r.join(c);
        x.path(&c);
        bases.insert(0, c);
    }
    let (mut paths, mut commands) = (Vec::new(), Vec::new());
    path_strings(input, "", &mut paths, &mut commands);
    for p in paths {
        for b in bases.clone() {
            x.path(&b.join(&p));
        }
    }
    for c in &commands {
        let mut at = bases.clone();
        let ws = words(c);
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut says = false; // the words after echo/printf are text, not paths
        for (i, w) in ws.iter().enumerate() {
            if w.is_empty() {
                says = false;
                continue;
            }
            if i == 0 || ws[i - 1].is_empty() {
                says = matches!(w.as_str(), "echo" | "printf");
            }
            let w = match w.strip_prefix("~/") {
                Some(rest) => match dirs_home() {
                    Some(h) => h.join(rest).to_string_lossy().into_owned(),
                    None => w.clone(),
                },
                None => w.clone(),
            };
            let bare = says && !w.contains(['/', '\\']);
            for b in at.clone() {
                if w.contains(['*', '?', '[', '{']) {
                    expand(&b, &w).iter().for_each(|p| x.path(p));
                    continue;
                }
                let p = b.join(&w);
                if !bare && w.len() <= 4096 {
                    x.path(&p);
                    if p.is_dir() {
                        dirs.push(p.clone());
                        if i > 0 && matches!(ws[i - 1].as_str(), "cd" | "pushd") {
                            at.push(p);
                        }
                    }
                }
            }
        }
        if x.out.is_none() && reads_whole_trees(c) {
            if dirs.is_empty() {
                dirs = at;
            }
            for d in dirs {
                for l in locked_dirs_under(&d) {
                    x.path(&l);
                }
            }
        }
    }
    let mut heads = std::collections::HashSet::new();
    for line in output.lines().take(50_000) {
        let line = line.trim();
        let skip = if line.get(1..2) == Some(":") { 2 } else { 0 };
        let end = line
            .get(skip..)
            .and_then(|l| l.find([':', '\t']))
            .map_or(line.len(), |i| i + skip);
        let head = &line[..end];
        if !head.contains(['/', '\\']) || head.len() > 4096 {
            continue;
        }
        let dir = head.rsplit_once(['/', '\\']).map_or(head, |(d, _)| d);
        if heads.insert(dir.to_string()) {
            for b in &bases {
                x.path(&b.join(dir));
                x.path(&b.join(head));
            }
        }
    }
    x.out
}

/// Home, a folder directly in it (Documents, Desktop, Downloads), a drive or
/// volume root, or a network mount: locking one of these locks far more
/// than the work at hand.
pub fn is_high_folder(dir: &Path) -> bool {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if dir.parent().is_none() {
        return true;
    }
    if let Some(home) = dirs_home() {
        if dir == home || dir.parent() == Some(home.as_path()) {
            return true;
        }
    }
    let s = dir.to_string_lossy();
    let parts: Vec<&str> = s.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    // /Volumes/X, /mnt/X, /media/X, /media/user/X, /net/..., \\server\share
    matches!(
        parts.first().copied(),
        Some("Volumes") | Some("mnt") | Some("media") | Some("net") | Some("Network")
    ) && parts.len() <= 3
        || s.starts_with("\\\\")
        || (cfg!(windows) && parts.len() == 1)
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .and_then(|p| p.canonicalize().ok())
}

/// The question at the first closed document in a folder.
pub fn first_use_question(names: &str, dir: &Path) -> String {
    let mut q = format!(
        "เอกสารนี้มาจากคลัง {names} ซึ่งเจ้าของไม่ให้ส่งไป AI บนคลาวด์\n\
         ถ้าใช้ โฟลเดอร์ {} จะใช้ได้เฉพาะโมเดลในเครื่องนี้ จนกว่าเจ้าของคลังจะเปิดให้ใช้บนคลาวด์",
        dir.display()
    );
    if is_high_folder(dir) {
        q.push_str(
            "\nโฟลเดอร์นี้กว้างมาก การล็อกจะมีผลกับงานทุกอย่างข้างใน \
             แนะนำให้สร้างโฟลเดอร์ใหม่สำหรับงานนี้ แล้วถามใหม่ที่นั่น",
        );
    }
    q
}

/// What the model gets for a closed document the person chose not to use.
pub const NOT_USED: &str = "The person chose not to use this document here, because it comes \
from a collection whose owner keeps it off cloud AI and using it would lock this folder to \
local models. Answer without it, and say so if it matters.";

/// The lock file can't be written: the text must not enter this folder.
const NOT_USED_NO_LOCK: &str = "This document was not used: it comes from a collection kept off \
cloud AI, and this folder could not be marked for local models only. Tell the person so.";
const NO_LOCK_NOTE: &str = "ไม่ได้ใช้เอกสารนี้ เพราะเขียนไฟล์ล็อกในโฟลเดอร์นี้ไม่ได้ \
ตรวจสิทธิ์เขียนของโฟลเดอร์ .thclaws หรือเปิดงานในโฟลเดอร์อื่น";

/// What the person sees then.
pub fn not_used_note(names: &str) -> String {
    if crate::workdir::workdir_is_scoped() {
        format!("ไม่ได้ใช้เอกสารจากคลัง {names} ในโฟลเดอร์นี้ ให้ผู้ดูแลเปิดใช้เอกสารในโฟลเดอร์นี้ก่อน")
    } else {
        format!("ไม่ได้ใช้เอกสารจากคลัง {names} ในโฟลเดอร์นี้ ถามใหม่แล้วเลือก \"ใช้เอกสารนี้\" ถ้าต้องการใช้")
    }
}

fn names_lock_file(input: &Value) -> bool {
    let (mut paths, mut commands) = (Vec::new(), Vec::new());
    path_strings(input, "", &mut paths, &mut commands);
    let hit = |s: &str| s.contains("closed.json") || s.contains("closed.lck");
    commands
        .iter()
        .any(|c| hit(c) || c.contains("git clean") || c.contains("git stash -u"))
        || paths.iter().any(|p| hit(p))
}

/// Runs a tool call, unless a cloud model names a path in a locked folder: the
/// result would be withheld, but `cp client/x.md .` would already have carried
/// the text out of the lock.
pub async fn guarded(
    model: &str,
    input: &Value,
    call: impl std::future::Future<Output = crate::error::Result<crate::types::ToolResultContent>>,
) -> crate::error::Result<crate::types::ToolResultContent> {
    // the lock itself: a command that names it is not run, whoever asks
    if active() && names_lock_file(input) && locked().is_some() {
        return Ok(crate::types::ToolResultContent::Text(
            "Not run: it names this folder's lock file (.thclaws/closed.json). Only a person \
             can release the folder, in Settings."
                .into(),
        ));
    }
    if active() && !crate::cloudgate::is_local(model) {
        if let Some(l) = reached(input, "") {
            if !reopened(&l).await {
                return Ok(crate::types::ToolResultContent::Text(
                    crate::cloudgate::cover(
                        &l.keys(),
                        l.unnamed,
                        "Not run: it names a folder that is locked to local models.".into(),
                    ),
                ));
            }
        }
    }
    call.await
}

/// A tool result on its way into the chat. A result that reached a locked
/// folder below gets that folder's mark. A marked result in a folder not yet
/// locked for it, read by a model on this box, waits for a person: use it
/// (the folder locks) or not (the model gets [`NOT_USED`]). The second value
/// is a note for the person.
pub async fn on_result<E: std::fmt::Display>(
    model: &str,
    input: &Value,
    result: std::result::Result<crate::types::ToolResultContent, E>,
    approver: &dyn crate::permissions::ApprovalSink,
    req: crate::permissions::ApprovalRequest,
) -> (
    std::result::Result<crate::types::ToolResultContent, E>,
    Option<String>,
) {
    use crate::cloudgate::{collections_in, cover, is_local, marks_named, MARK};
    use crate::types::{ToolResultBlock, ToolResultContent};
    if !active() {
        return (result, None);
    }
    let Ok(content) = result else {
        return (result, None);
    };
    let text = content.to_text();
    let content = if text.contains(MARK) {
        content
    } else {
        match reached(input, &text) {
            None => return (Ok(content), None),
            Some(l) => {
                let keys = l.keys();
                match content {
                    ToolResultContent::Text(t) => {
                        ToolResultContent::Text(cover(&keys, l.unnamed, t))
                    }
                    ToolResultContent::Blocks(mut b) => {
                        b.insert(
                            0,
                            ToolResultBlock::Text {
                                text: cover(&keys, l.unnamed, String::new()),
                            },
                        );
                        ToolResultContent::Blocks(b)
                    }
                }
            }
        }
    };
    if !is_local(model) {
        return (Ok(content), None);
    }
    let text = content.to_text();
    let colls = collections_in(&text);
    let unnamed = !marks_named(&text);
    // The folder is local-only already, or no cloud model can be reached from
    // this box: nothing a person could decide. Keep the lock and go on.
    if covers(&colls, unnamed) || locked().is_some() || no_cloud().await {
        return if lock(&colls, unnamed) {
            (Ok(content), None)
        } else {
            (
                Ok(ToolResultContent::Text(NOT_USED_NO_LOCK.to_string())),
                Some(NO_LOCK_NOTE.to_string()),
            )
        };
    }
    let pending = Lock {
        version: 1,
        locked: colls
            .iter()
            .filter(|c| !c.is_empty())
            .map(|c| Entry {
                key: key_of(c),
                label: c.clone(),
            })
            .collect(),
        unnamed,
    };
    // "ไม่ใช้" holds until the person writes again: one question per message,
    // however many tools the model tries
    let keys: Vec<String> = colls
        .iter()
        .filter(|c| !c.is_empty())
        .map(|c| key_of(c))
        .chain(unnamed.then(String::new))
        .collect();
    if declined_all(&keys) {
        return (Ok(ToolResultContent::Text(NOT_USED.to_string())), None);
    }
    let names = shown_names(&pending).await;
    let question = first_use_question(&names, &root());
    let wait = crate::policy::actions::ask_timeout();
    let d = tokio::time::timeout(
        wait + Duration::from_secs(5),
        approver.approve_folder_lock(&req, &question, wait),
    )
    .await;
    if matches!(
        d,
        Ok(crate::permissions::ApprovalDecision::Allow)
            | Ok(crate::permissions::ApprovalDecision::AllowForSession)
    ) {
        if lock(&colls, unnamed) {
            (Ok(content), None)
        } else {
            (
                Ok(ToolResultContent::Text(NOT_USED_NO_LOCK.to_string())),
                Some(NO_LOCK_NOTE.to_string()),
            )
        }
    } else {
        decline(&keys);
        (
            Ok(ToolResultContent::Text(NOT_USED.to_string())),
            Some(not_used_note(&names)),
        )
    }
}

/// Collections a person declined in this folder since their last message.
static DECLINED: std::sync::Mutex<Vec<(PathBuf, String)>> = std::sync::Mutex::new(Vec::new());

fn decline(keys: &[String]) {
    let r = root();
    if let Ok(mut g) = DECLINED.lock() {
        for k in keys {
            if !g.iter().any(|(d, x)| d == &r && x == k) {
                g.push((r.clone(), k.clone()));
            }
        }
    }
}

fn declined_all(keys: &[String]) -> bool {
    let r = root();
    !keys.is_empty()
        && DECLINED.lock().is_ok_and(|g| {
            keys.iter()
                .all(|k| g.iter().any(|(d, x)| d == &r && x == k))
        })
}

/// A person's new message: they may choose again.
pub fn begin_turn(main: bool) {
    if !main {
        return;
    }
    let r = root();
    if let Ok(mut g) = DECLINED.lock() {
        g.retain(|(d, _)| d != &r);
    }
}

#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn in_dir<T>(f: impl FnOnce(&Path) -> T) -> T {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        set_test_root(Some(t.path().to_path_buf()));
        let out = f(t.path());
        set_test_root(None);
        out
    }

    #[test]
    fn the_lock_keeps_digests_and_labels_not_names() {
        in_dir(|d| {
            assert!(lock(&["hr/pay".into()], false));
            assert!(lock(&["hr/pay".into()], false)); // true = the lock stands
            let raw = std::fs::read_to_string(d.join(FILE)).unwrap();
            assert!(!raw.contains("hr/pay"));
            assert!(raw.contains("คลัง 1"));
            assert!(covers(&["hr/pay".into()], false));
            assert!(!covers(&["hr/staff".into()], false));
            assert!(!covers(&["hr/pay".into()], true));
        });
    }

    #[test]
    fn the_trial_file_still_locks() {
        in_dir(|d| {
            std::fs::create_dir_all(d.join(".thclaws/state")).unwrap();
            std::fs::write(d.join(OLD_FILE), r#"["hr/pay",""]"#).unwrap();
            let l = locked().unwrap();
            assert!(l.unnamed);
            assert_eq!(l.locked[0].key, key_of("hr/pay"));
            std::fs::write(d.join(OLD_FILE), "not json").unwrap();
            assert!(locked().unwrap().unnamed);
        });
    }

    #[test]
    fn a_locked_folder_below_is_reached_by_its_path() {
        in_dir(|d| {
            let sub = d.join("client/a");
            std::fs::create_dir_all(sub.join(".thclaws")).unwrap();
            std::fs::write(
                sub.join(FILE),
                serde_json::to_string(&Lock {
                    version: 1,
                    locked: vec![Entry {
                        key: key_of("hr/pay"),
                        label: "คลัง 1".into(),
                    }],
                    unnamed: false,
                })
                .unwrap(),
            )
            .unwrap();
            let r = reached(&serde_json::json!({"path": "client/a/notes.md"}), "").unwrap();
            assert_eq!(r.locked[0].key, key_of("hr/pay"));
            assert!(reached(&serde_json::json!({"path": "client/b"}), "x").is_none());
            let abs = format!("{}/x.md:3: pay", sub.display());
            assert!(reached(&serde_json::json!({"pattern": "pay"}), &abs).is_some());
            assert!(anywhere_under(d).is_some());
            assert!(lock_holding(&sub.join("x.md")).is_some());
            assert!(lock_holding(&d.join("client/b/x.md")).is_none());
        });
    }

    #[test]
    fn release_removes_the_lock() {
        in_dir(|_| {
            lock(&["hr/pay".into()], true);
            assert!(locked().is_some());
            release().unwrap();
            assert!(locked().is_none());
        });
    }

    #[test]
    fn high_folders_are_named() {
        assert!(is_high_folder(Path::new("/")));
        if let Some(h) = dirs_home() {
            assert!(is_high_folder(&h));
            assert!(is_high_folder(&h.join("Documents")));
            let deep = h.join("Documents").join("work").join("x");
            assert!(!is_high_folder(&deep));
        }
        assert!(is_high_folder(Path::new("/Volumes/Share")));
        assert!(!is_high_folder(Path::new(
            "/Volumes/Data01/agentic-workspace/x/y"
        )));
    }

    struct Answer(
        crate::permissions::ApprovalDecision,
        std::sync::atomic::AtomicUsize,
    );

    #[async_trait::async_trait]
    impl crate::permissions::ApprovalSink for Answer {
        async fn approve(
            &self,
            _req: &crate::permissions::ApprovalRequest,
        ) -> crate::permissions::ApprovalDecision {
            crate::permissions::ApprovalDecision::Deny
        }
        async fn approve_folder_lock(
            &self,
            _req: &crate::permissions::ApprovalRequest,
            _q: &str,
            _t: Duration,
        ) -> crate::permissions::ApprovalDecision {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.0.clone()
        }
    }

    fn ask() -> crate::permissions::ApprovalRequest {
        crate::permissions::ApprovalRequest {
            tool_name: "aiserver__search_knowledge".into(),
            input: serde_json::json!({}),
            summary: None,
            originator: Default::default(),
        }
    }

    fn closed_doc() -> std::result::Result<crate::types::ToolResultContent, String> {
        Ok(crate::types::ToolResultContent::Text(
            crate::cloudgate::fence(&["hr/pay".into()], "CANARY salary table"),
        ))
    }

    #[tokio::test]
    async fn the_first_closed_document_asks_and_locks_only_on_yes() {
        let t = tempfile::tempdir().unwrap();
        set_test_root(Some(t.path().to_path_buf()));
        let _g = crate::cloudgate::test_list_guard();
        crate::cloudgate::set_local_models(&["box/qwen".into()]);
        set_test_cloud(Some(true));
        let no = Answer(
            crate::permissions::ApprovalDecision::Deny,
            Default::default(),
        );
        let (r, note) =
            on_result("box/qwen", &serde_json::json!({}), closed_doc(), &no, ask()).await;
        let text = r.unwrap().to_text();
        assert!(!text.contains("CANARY") && note.is_some(), "{text}");
        assert!(locked().is_none());
        // the same message: "ไม่ใช้" holds, nobody is asked again
        let (r, note) =
            on_result("box/qwen", &serde_json::json!({}), closed_doc(), &no, ask()).await;
        assert!(!r.unwrap().to_text().contains("CANARY") && note.is_none());
        assert_eq!(no.1.load(std::sync::atomic::Ordering::SeqCst), 1);
        // the person writes again and may choose again
        begin_turn(true);
        let yes = Answer(
            crate::permissions::ApprovalDecision::Allow,
            Default::default(),
        );
        let (r, _) = on_result(
            "box/qwen",
            &serde_json::json!({}),
            closed_doc(),
            &yes,
            ask(),
        )
        .await;
        assert!(r.unwrap().to_text().contains("CANARY"));
        assert!(covers(&["hr/pay".into()], false));
        // locked already: no second question
        let (r, _) = on_result("box/qwen", &serde_json::json!({}), closed_doc(), &no, ask()).await;
        assert!(r.unwrap().to_text().contains("CANARY"));
        assert_eq!(no.1.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(yes.1.load(std::sync::atomic::Ordering::SeqCst), 1);
        crate::cloudgate::set_local_models(&[]);
        set_test_cloud(None);
        set_test_root(None);
    }

    #[tokio::test]
    async fn with_no_cloud_model_reachable_it_locks_and_uses_without_asking() {
        let t = tempfile::tempdir().unwrap();
        set_test_root(Some(t.path().to_path_buf()));
        let _g = crate::cloudgate::test_list_guard();
        crate::cloudgate::set_local_models(&["box/qwen".into()]);
        set_test_cloud(Some(false));
        let nobody = Answer(
            crate::permissions::ApprovalDecision::Deny,
            Default::default(),
        );
        let (r, note) = on_result(
            "box/qwen",
            &serde_json::json!({}),
            closed_doc(),
            &nobody,
            ask(),
        )
        .await;
        assert!(r.unwrap().to_text().contains("CANARY") && note.is_none());
        assert_eq!(nobody.1.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(covers(&["hr/pay".into()], false));
        crate::cloudgate::set_local_models(&[]);
        set_test_cloud(None);
        set_test_root(None);
    }

    #[tokio::test]
    async fn a_locked_folder_refuses_cloud_models_and_uploads() {
        let t = tempfile::tempdir().unwrap();
        set_test_root(Some(t.path().to_path_buf()));
        let _g = crate::cloudgate::test_list_guard();
        crate::cloudgate::set_local_models(&["box/qwen".into()]);
        let g = crate::cloudgate::wrap(crate::cloudgate::test_counting());
        let plain = vec![crate::types::Message::user("สวัสดี")];
        assert!(g
            .stream(crate::cloudgate::test_req("deepseek-flash", plain.clone()))
            .await
            .is_ok());
        assert!(upload_check(t.path()).await.is_none());
        // a marked chat answered on the box locks the folder
        let marked = vec![crate::types::Message::user(&crate::cloudgate::fence(
            &["hr/pay".into()],
            "CANARY",
        ))];
        assert!(g
            .stream(crate::cloudgate::test_req("box/qwen", marked))
            .await
            .is_ok());
        assert!(locked().is_some());
        let err = g
            .stream(crate::cloudgate::test_req("deepseek-flash", plain.clone()))
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("โฟลเดอร์นี้") && !err.contains("hr/pay"), "{err}");
        assert!(g
            .stream(crate::cloudgate::test_req("box/qwen", plain.clone()))
            .await
            .is_ok());
        let why = upload_check(t.path()).await.unwrap();
        assert!(why.contains("ส่งขึ้นคลาวด์ไม่ได้"));
        release().unwrap();
        assert!(g
            .stream(crate::cloudgate::test_req("deepseek-flash", plain))
            .await
            .is_ok());
        crate::cloudgate::set_local_models(&[]);
        set_test_root(None);
    }

    #[test]
    fn a_command_that_names_the_lock_is_seen() {
        let c = |s: &str| names_lock_file(&serde_json::json!({ "command": s }));
        assert!(c("rm .thclaws/closed.json"));
        assert!(c("cd .. && git clean -fdx"));
        assert!(names_lock_file(
            &serde_json::json!({ "path": "/w/.thclaws/closed.json" })
        ));
        assert!(!c("ls -la"));
    }

    #[test]
    fn the_suite_id_turns_the_first_slash() {
        assert_eq!(collection_id("default/สัญญา"), "default:สัญญา");
        assert_eq!(collection_id("hr/pay/2026"), "hr:pay/2026");
    }

    #[test]
    fn keys_are_stable_and_idempotent() {
        let k = key_of("hr/pay");
        assert!(is_key(&k));
        assert_eq!(key_of(&k), k);
        assert_ne!(key_of("hr/staff"), k);
    }
}
