//! dev-plan/77 M2 + M3: memory that expires and can be forgotten.
//!
//! **Retention.** A KMS keeps pages for `retention_days` (its manifest),
//! after which a sweep moves them to the trash, where the usual
//! [`crate::kms_trash::KEEP_DAYS`] window purges them. Unset means the
//! default: the auto-learn KMS on a hosted engine keeps 180 days, anything
//! else forever; `0` means forever. An EE policy `memory.retention_days`
//! is a ceiling on every KMS. A page's age is its `updated:`, else its
//! `created:`, else the file's mtime.
//!
//! **Forget.** `/kms forget <term>` lists every page and source in every
//! writable KMS that mentions the term, and `--yes` moves them to the
//! trash (restorable for the trash window); `--purge` also destroys them
//! there, with any older kept version that mentions it. The KMS log and the
//! audit log record a count and the term's digest, never the term.

use crate::error::{Error, Result};
use crate::kms::KmsRef;
use crate::kms_trash::Why;
use std::path::Path;

/// `self_learn` on cloud and EE when nothing else is set (Jimmy, 2026-12-07).
pub const HOSTED_MEMORY_DAYS: u32 = 180;

/// Days a KMS keeps a page, `None` for forever.
pub fn effective_days(kref: &KmsRef) -> Option<u32> {
    let own = kref.read_manifest().and_then(|m| m.retention_days);
    let default = (crate::kms::is_memory_kms(&kref.name) && crate::config::trust::hosted())
        .then_some(HOSTED_MEMORY_DAYS);
    let days = match own {
        Some(0) => None,
        Some(d) => Some(d),
        None => default,
    };
    combine(days, policy_ceiling())
}

fn policy_ceiling() -> Option<u32> {
    crate::policy::memory()
        .and_then(|m| m.retention_days)
        .filter(|d| *d > 0)
}

fn combine(days: Option<u32>, ceiling: Option<u32>) -> Option<u32> {
    match (days, ceiling) {
        (Some(d), Some(c)) => Some(d.min(c)),
        (d, c) => d.or(c),
    }
}

fn page_date(path: &Path) -> Option<chrono::NaiveDate> {
    let raw = std::fs::read_to_string(path).ok()?;
    let (fm, _) = crate::kms::parse_frontmatter(&raw);
    let from_fm = ["updated", "created"].iter().find_map(|k| {
        let v = fm.get(*k)?;
        let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
        chrono::NaiveDate::parse_from_str(v.get(..10)?, "%Y-%m-%d").ok()
    });
    from_fm.or_else(|| {
        let t: chrono::DateTime<chrono::Utc> =
            std::fs::metadata(path).ok()?.modified().ok()?.into();
        Some(t.date_naive())
    })
}

fn page_stems(kref: &KmsRef) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(kref.pages_dir())
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let stem = name.strip_suffix(".md")?;
                    (!name.starts_with('.') && e.file_type().ok()?.is_file())
                        .then(|| stem.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Pages of `kref` older than `days`, oldest first.
pub fn expired_pages(kref: &KmsRef, days: u32, today: chrono::NaiveDate) -> Vec<String> {
    let mut hits: Vec<(chrono::NaiveDate, String)> = page_stems(kref)
        .into_iter()
        .filter_map(|stem| {
            let d = page_date(&kref.pages_dir().join(format!("{stem}.md")))?;
            ((today - d).num_days() > i64::from(days)).then_some((d, stem))
        })
        .collect();
    hits.sort();
    hits.into_iter().map(|(_, s)| s).collect()
}

/// Move one page out the way `delete_page` does, under its own reason,
/// without naming it in the log (`forget`'s pages are named after people).
fn trash_page(kref: &KmsRef, stem: &str, why: Why) -> Result<()> {
    crate::kms_trash::move_to_trash_as(kref, &format!("pages/{stem}.md"), why)?;
    // A recorded entry page that is gone is ignored by `entry_page`, so
    // the manifest is left alone (rewriting it here would take the lock twice).
    crate::kms::fire_index_delete(kref, stem);
    Ok(())
}

/// Trash the pages of `kref` that are past its retention. Returns their names.
pub fn sweep(kref: &KmsRef) -> Result<Vec<String>> {
    if kref.read_only() {
        return Ok(Vec::new());
    }
    let Some(days) = effective_days(kref) else {
        return Ok(Vec::new());
    };
    let stems = expired_pages(kref, days, chrono::Utc::now().date_naive());
    if stems.is_empty() {
        return Ok(stems);
    }
    crate::kms::with_kms_lock(kref, || -> Result<()> {
        for s in &stems {
            trash_page(kref, s, Why::Expire)?;
            crate::kms::append_log_header(kref, "expired", s)?;
        }
        crate::kms::remove_index_bullet(kref, "")
    })?;
    Ok(stems)
}

/// [`sweep`] over every KMS. Best effort; returns one line per KMS that lost pages.
pub fn sweep_all() -> Vec<String> {
    let mut out = Vec::new();
    for k in crate::kms::list_all() {
        match sweep(&k) {
            Ok(s) if !s.is_empty() => out.push(format!(
                "[kms] {}: {} page(s) past {} days moved to the trash",
                k.name,
                s.len(),
                effective_days(&k).unwrap_or_default()
            )),
            Ok(_) => {}
            Err(e) => out.push(format!("[kms] {}: retention sweep failed: {e}", k.name)),
        }
    }
    out
}

/// Set a KMS's own retention: `Some(0)` = forever, `None` = back to the default.
pub fn set_days(kref: &KmsRef, days: Option<u32>) -> Result<()> {
    crate::kms::ensure_writable(kref)?;
    crate::kms::with_kms_lock(kref, || {
        let path = kref.manifest_path();
        let mut doc = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(
                || serde_json::json!({"schema_version": crate::kms::KMS_SCHEMA_VERSION}),
            );
        let obj = doc.as_object_mut().expect("object");
        match days {
            Some(d) => obj.insert("retention_days".into(), serde_json::json!(d)),
            None => obj.remove("retention_days"),
        };
        crate::kms::write_file(
            &path,
            serde_json::to_string_pretty(&doc).unwrap_or_default(),
        )
        .map_err(|e| Error::Tool(format!("write {}: {e}", path.display())))
    })
}

fn describe(kref: &KmsRef) -> String {
    let own = kref.read_manifest().and_then(|m| m.retention_days);
    let eff = effective_days(kref);
    let why = match (own, policy_ceiling()) {
        (_, Some(c)) if eff == Some(c) && own.is_none_or(|d| d == 0 || d > c) => {
            " (your organisation's ceiling)"
        }
        (Some(_), _) => "",
        (None, _) if eff.is_some() => " (default for memory on a hosted workspace)",
        (None, _) => " (default)",
    };
    match eff {
        Some(d) => format!("'{}' keeps pages for {d} days{why}.", kref.name),
        None => format!("'{}' keeps pages until they are deleted{why}.", kref.name),
    }
}

/// `/kms retention <name> [<days> | off | default]`.
pub fn apply_retention(name: &str, set: Option<&str>) -> Result<String> {
    let kref =
        crate::kms::resolve(name).ok_or_else(|| Error::Tool(format!("no KMS named '{name}'")))?;
    let Some(arg) = set.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(describe(&kref));
    };
    let days = match arg {
        "off" | "never" | "0" => Some(0),
        "default" => None,
        n => Some(
            n.trim_end_matches('d')
                .parse::<u32>()
                .ok()
                .filter(|d| *d > 0)
                .ok_or_else(|| {
                    Error::Tool(format!("'{n}' is not a number of days, `off` or `default`"))
                })?,
        ),
    };
    set_days(&kref, days)?;
    let swept = sweep(&kref)?;
    let mut out = describe(&kref);
    if !swept.is_empty() {
        out.push_str(&format!(
            " {} older page(s) moved to the trash (`/kms trash {}`).",
            swept.len(),
            crate::repl::quote_slash_arg(&kref.name)
        ));
    }
    Ok(out)
}

/// A term as a matcher: case-insensitive, and for a number (an id, a phone)
/// blind to the spaces and dashes it may have been written with.
pub struct Term {
    re: regex::Regex,
    digest: String,
}

impl Term {
    pub fn new(term: &str) -> Result<Self> {
        let t = term.trim();
        let digits: String = t.chars().filter(char::is_ascii_digit).collect();
        let numeric = !digits.is_empty()
            && t.chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '+' | '.'));
        let key = if numeric {
            digits.clone()
        } else {
            t.to_lowercase()
        };
        if key.chars().count() < if numeric { 5 } else { 3 } {
            return Err(Error::Tool(
                "a term to forget needs at least 3 characters (5 digits for a number)".into(),
            ));
        }
        let pattern = if numeric {
            digits
                .chars()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(r"[\s\-.]?")
        } else {
            format!("(?i){}", regex::escape(t))
        };
        let re = regex::Regex::new(&pattern).map_err(|e| Error::Tool(e.to_string()))?;
        Ok(Self {
            re,
            digest: crate::audit::record::sha256_hex(key.as_bytes()),
        })
    }

    pub fn hits(&self, text: &str) -> usize {
        self.re.find_iter(text).count()
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }
}

#[derive(Debug, Clone)]
pub struct Found {
    pub kms: String,
    /// `pages/x.md` or `sources/y.md`.
    pub rel: String,
    pub hits: usize,
}

fn text_files(dir: &Path, layer: &str) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.'))
                .map(|n| format!("{layer}/{n}"))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Every page and source, in every writable KMS, that mentions `term`.
pub fn find(term: &Term, kmss: &[KmsRef]) -> Vec<Found> {
    let mut out = Vec::new();
    for k in kmss.iter().filter(|k| !k.read_only()) {
        let files = text_files(&k.pages_dir(), "pages")
            .into_iter()
            .chain(text_files(&k.sources_dir(), "sources"));
        for rel in files {
            let Ok(bytes) = std::fs::read(k.root.join(&rel)) else {
                continue;
            };
            let hits = term.hits(&String::from_utf8_lossy(&bytes));
            if hits > 0 {
                out.push(Found {
                    kms: k.name.clone(),
                    rel,
                    hits,
                });
            }
        }
    }
    out
}

/// Replace every line of `log.md` that mentions the term: the log names
/// pages, and a page named after a person keeps the name otherwise.
fn scrub_log(kref: &KmsRef, term: &Term) -> Result<()> {
    let path = kref.log_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    if term.hits(&raw) == 0 {
        return Ok(());
    }
    let out: String = raw
        .split_inclusive('\n')
        .map(|l| {
            if term.hits(l) > 0 {
                if l.ends_with('\n') {
                    "(line removed by forget)\n"
                } else {
                    "(line removed by forget)"
                }
            } else {
                l
            }
        })
        .collect();
    crate::kms::write_file(&path, out)
        .map_err(|e| Error::Tool(format!("write {}: {e}", path.display())))
}

pub struct Forgotten {
    pub files: usize,
    pub kmss: usize,
    pub purged: usize,
}

/// Move what [`find`] found to the trash (and with `purge`, destroy it and
/// every older kept version that mentions the term).
pub fn forget(term: &Term, kmss: &[KmsRef], purge: bool) -> Result<Forgotten> {
    let found = find(term, kmss);
    let mut touched: Vec<&KmsRef> = Vec::new();
    for k in kmss.iter().filter(|k| !k.read_only()) {
        let mine: Vec<&Found> = found.iter().filter(|f| f.kms == k.name).collect();
        let log_mentions = std::fs::read_to_string(k.log_path()).is_ok_and(|l| term.hits(&l) > 0);
        if mine.is_empty() && !log_mentions && !purge {
            continue;
        }
        crate::kms::with_kms_lock(k, || -> Result<()> {
            for f in &mine {
                match f
                    .rel
                    .strip_prefix("pages/")
                    .and_then(|r| r.strip_suffix(".md"))
                {
                    Some(stem) => trash_page(k, stem, Why::Forget)?,
                    None => {
                        crate::kms_trash::move_to_trash_as(k, &f.rel, Why::Forget)?;
                    }
                }
            }
            scrub_log(k, term)?;
            if !mine.is_empty() {
                crate::kms::append_log_header(
                    k,
                    "forgot",
                    &format!(
                        "{} file(s), term sha256 {}",
                        mine.len(),
                        &term.digest()[..12]
                    ),
                )?;
                crate::kms::remove_index_bullet(k, "")?;
            }
            Ok(())
        })?;
        if !mine.is_empty() {
            touched.push(k);
        }
    }
    let purged = if purge {
        kmss.iter()
            .filter(|k| !k.read_only())
            .map(|k| crate::kms_trash::purge_where(k, |t| term.hits(t) > 0))
            .sum()
    } else {
        0
    };
    crate::audit::record_memory_forget(term.digest(), found.len(), touched.len(), purge);
    Ok(Forgotten {
        files: found.len(),
        kmss: touched.len(),
        purged,
    })
}

/// `/kms forget <term> [--yes] [--purge]`. Without `--yes` it only lists.
pub fn apply_forget(args: &str) -> Result<String> {
    let mut yes = false;
    let mut purge = false;
    let mut words = Vec::new();
    for w in crate::repl::split_slash_args(args) {
        match w.as_str() {
            "--yes" | "-y" => yes = true,
            "--purge" => purge = true,
            _ => words.push(w),
        }
    }
    let raw = words.join(" ");
    if raw.trim().is_empty() {
        return Err(Error::Tool(
            "usage: /kms forget <term> [--yes] [--purge]".into(),
        ));
    }
    let term = Term::new(&raw)?;
    let kmss = crate::kms::list_all();
    if !yes {
        let found = find(&term, &kmss);
        if found.is_empty() {
            return Ok(
                "No page or source in this workspace's knowledge bases mentions that term.".into(),
            );
        }
        let mut out = format!(
            "{} file(s) mention it — these would be forgotten:\n",
            found.len()
        );
        for f in &found {
            out.push_str(&format!("  {}/{}  ({} mention(s))\n", f.kms, f.rel, f.hits));
        }
        out.push_str(&format!(
            "Run `/kms forget {} --yes` to move them to the trash (restorable for {} days), \
             or add `--purge` to delete them for good, with any older kept version.",
            crate::repl::quote_slash_arg(raw.trim()),
            crate::kms_trash::KEEP_DAYS
        ));
        return Ok(out);
    }
    let r = forget(&term, &kmss, purge)?;
    if r.files == 0 && r.purged == 0 {
        return Ok("Nothing mentions that term; nothing was changed.".into());
    }
    Ok(if purge {
        format!(
            "Forgot {} file(s) in {} knowledge base(s) and deleted {} kept version(s) for good. \
             The log records a count and the term's digest only.",
            r.files, r.kmss, r.purged
        )
    } else {
        format!(
            "Moved {} file(s) in {} knowledge base(s) to the trash; they are deleted for good after {} days \
             (`--purge` does it now). The log records a count and the term's digest only.",
            r.files,
            r.kmss,
            crate::kms_trash::KEEP_DAYS
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kms::{KmsRef, KmsScope};

    fn kms(dir: &Path, name: &str) -> KmsRef {
        let root = dir.join(name);
        std::fs::create_dir_all(root.join("pages")).unwrap();
        std::fs::create_dir_all(root.join("sources")).unwrap();
        KmsRef {
            name: name.into(),
            scope: KmsScope::Project,
            root,
        }
    }

    fn page(k: &KmsRef, stem: &str, updated: &str, body: &str) {
        std::fs::write(
            k.pages_dir().join(format!("{stem}.md")),
            format!("---\ntitle: {stem}\nupdated: {updated}\n---\n{body}\n"),
        )
        .unwrap();
    }

    fn d(s: &str) -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn a_page_expires_after_its_days_by_updated_then_created() {
        let t = tempfile::tempdir().unwrap();
        let k = kms(t.path(), "self_learn");
        page(&k, "old", "2026-05-01", "x");
        page(&k, "new", "2026-11-30", "x");
        std::fs::write(
            k.pages_dir().join("made.md"),
            "---\ntitle: made\ncreated: 2026-01-02\n---\nx\n",
        )
        .unwrap();
        assert_eq!(expired_pages(&k, 180, d("2026-12-09")), vec!["made", "old"]);
        assert!(expired_pages(&k, 400, d("2026-12-09")).is_empty());
    }

    #[test]
    fn the_policy_ceiling_caps_a_longer_or_missing_retention() {
        assert_eq!(combine(Some(365), Some(90)), Some(90));
        assert_eq!(combine(Some(30), Some(90)), Some(30));
        assert_eq!(combine(None, Some(90)), Some(90));
        assert_eq!(combine(Some(30), None), Some(30));
        assert_eq!(combine(None, None), None);
    }

    #[test]
    fn a_number_matches_however_it_was_written_and_a_name_in_any_case() {
        let phone = Term::new("081-234-5678").unwrap();
        assert_eq!(phone.hits("โทร 0812345678 หรือ 081 234 5678"), 2);
        assert_eq!(phone.hits("0812345679"), 0);
        assert_eq!(phone.digest(), Term::new("0812345678").unwrap().digest());
        let name = Term::new("Fasai").unwrap();
        assert_eq!(name.hits("FASAI and fasai"), 2);
        assert_eq!(Term::new("ฟ้าใส").unwrap().hits("บริษัทฟ้าใสชอบ"), 1);
        assert!(Term::new("ab").is_err());
    }

    #[test]
    fn forget_moves_every_mention_to_the_trash_and_keeps_the_term_out_of_the_log() {
        let t = tempfile::tempdir().unwrap();
        let a = kms(t.path(), "self_learn");
        let b = kms(t.path(), "notes");
        page(&a, "customer-fasai", "2026-12-01", "บริษัทฟ้าใส ชอบนัดวันพฤหัส");
        page(&a, "other", "2026-12-01", "nothing here");
        page(&b, "meeting", "2026-12-01", "ประชุมกับฟ้าใส");
        std::fs::write(b.sources_dir().join("call.md"), "ฟ้าใส โทรมา").unwrap();
        std::fs::write(
            a.log_path(),
            "## [2026-12-01] ingested | customer-fasai ฟ้าใส\n",
        )
        .unwrap();
        let term = Term::new("ฟ้าใส").unwrap();
        let kmss = vec![a.clone(), b.clone()];
        assert_eq!(find(&term, &kmss).len(), 3);

        let r = forget(&term, &kmss, false).unwrap();
        assert_eq!((r.files, r.kmss, r.purged), (3, 2, 0));
        assert!(find(&term, &kmss).is_empty());
        assert!(a.pages_dir().join("other.md").is_file());
        let log = std::fs::read_to_string(a.log_path()).unwrap();
        assert!(
            !log.contains("ฟ้าใส") && log.contains("forgot | 1 file(s)"),
            "{log}"
        );
        let rows = crate::kms_trash::list_rows(&a);
        assert!(rows
            .iter()
            .any(|r| r.why == "forget" && r.name == "customer-fasai"));

        let r = forget(&term, &kmss, true).unwrap();
        assert_eq!((r.files, r.purged), (0, 3));
        assert!(crate::kms_trash::list(&b).is_empty());
    }

    #[test]
    fn a_retention_value_round_trips_through_the_manifest() {
        let t = tempfile::tempdir().unwrap();
        let k = kms(t.path(), "notes");
        set_days(&k, Some(30)).unwrap();
        assert_eq!(k.read_manifest().unwrap().retention_days, Some(30));
        set_days(&k, Some(0)).unwrap();
        assert_eq!(effective_days(&k), None);
        set_days(&k, None).unwrap();
        assert_eq!(k.read_manifest().unwrap().retention_days, None);
    }
}
