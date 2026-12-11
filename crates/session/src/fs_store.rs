//! Filesystem-backed session store.
//!
//! Each session is stored as a JSON file containing an array of Q&A entries,
//! at `{base_dir}/{user_id}/{session_id}.json`; its trace steps and
//! session-context rows sit beside it as `{session_id}.traces.json` and
//! `{session_id}.context.json`. The JSON entry format matches Python's
//! `SessionQAEntry`, so entries are cross-SDK compatible.
//!
//! Python has no filesystem cache adapter (topoteretes/cognee@351fc3274
//! `cognee/infrastructure/databases/cache/get_cache_engine.py:116-172` offers
//! redis, tapes and sqlite/turso/postgres only), so the file layout is a
//! Rust-only contract. Ids go into file names through [`path_component`],
//! which keeps an ordinary id unchanged and escapes one that could leave the
//! store root or name another session's file.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use chrono::Utc;
use tokio::fs;
use uuid::Uuid;

use crate::context_entry::SessionContextRow;
use crate::error::SessionError;
use crate::session_store::{SessionQAUpdate, SessionStore};
use crate::types::{SessionQAEntry, SessionTraceStep, UsedGraphElementIds, qa_entry_uuid};

/// JSON layout of a single entry on disk — matches the Python `SessionQAEntry`
/// model fields so the serialised form is cross-SDK compatible.
#[derive(serde::Serialize, serde::Deserialize)]
struct FsQAEntry {
    time: String,
    question: String,
    context: String,
    answer: String,
    qa_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback_score: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    used_graph_element_ids: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    used_session_context_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memify_metadata: Option<serde_json::Value>,
}

/// Filesystem-backed session store.
pub struct FsSessionStore {
    base_dir: PathBuf,
    /// How long a session file lives after its last write; `None` never
    /// expires.
    session_ttl: Option<std::time::Duration>,
}

impl FsSessionStore {
    /// Create a new filesystem store rooted at `base_dir`.
    ///
    /// The directory is created on first write if it does not exist.
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
            session_ttl: None,
        }
    }

    /// Expire a session's files (Q&A entries, trace steps, session-context
    /// rows) this many seconds after their last write, mirroring the
    /// `session_ttl_seconds` Python's Redis adapter re-applies to a session
    /// key on every write (topoteretes/cognee@351fc3274
    /// `cognee/infrastructure/databases/cache/redis/RedisAdapter.py:198-201`;
    /// Python has no filesystem adapter). An expired file is deleted when it
    /// is next read. `0` never expires them, the behaviour of a store built
    /// without this call.
    #[must_use]
    pub fn with_session_ttl_seconds(mut self, seconds: u64) -> Self {
        self.session_ttl = (seconds > 0).then(|| std::time::Duration::from_secs(seconds));
        self
    }

    /// Delete `path` if it was last written longer ago than the session TTL,
    /// so the read that follows finds nothing.
    async fn expire(&self, path: &Path) -> Result<(), SessionError> {
        let Some(ttl) = self.session_ttl else {
            return Ok(());
        };
        let modified = match fs::metadata(path).await.and_then(|m| m.modified()) {
            Ok(modified) => modified,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(SessionError::StoreError(format!("fs stat error: {e}"))),
        };
        // A clock that went backwards reads as "just written".
        let age = modified.elapsed().unwrap_or_default();
        if age > ttl {
            match fs::remove_file(path).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(SessionError::StoreError(format!("fs delete error: {e}"))),
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Windows device names, which name a device instead of a file in any
/// directory and with any extension, matched case-insensitively. Win32
/// also treats `COM0`/`LPT0`, the console names `CONIN$`/`CONOUT$` and the
/// superscript digits `COM¹`-`COM³` / `LPT¹`-`LPT³` as devices.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "Windows path check (and tests) only")
)]
const WINDOWS_DEVICE_NAMES: [&str; 32] = [
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM0", "COM1", "COM2", "COM3", "COM4",
    "COM5", "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²", "COM³", "LPT0", "LPT1", "LPT2", "LPT3",
    "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// Whether `id`'s stem (up to the first `.`, trailing spaces ignored) is a
/// Windows device name, case-insensitively (`con`, `aux.x`, `COM1 .txt`).
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "Windows path check (and tests) only")
)]
fn is_windows_device_name(id: &str) -> bool {
    let stem = id.split('.').next().unwrap_or(id).trim_end();
    WINDOWS_DEVICE_NAMES
        .iter()
        .any(|d| stem.eq_ignore_ascii_case(d))
}

/// Suffixes and prefix the per-session file names add to a session id; an id
/// carrying one would name another session's file of another kind (session
/// `s.traces`'s Q&A file would be session `s`'s trace file).
const RESERVED_ID_SUFFIXES: [&str; 2] = [".traces", ".context"];
const RESERVED_ID_PREFIX: &str = "_graph_context_";

/// Whether `id` can be used verbatim as one path component.
///
/// Only what containment and injectivity need is refused everywhere: "",
/// `.`, `..`, a leading `%` (the escape marker), `/`, NUL, and the reserved
/// kind suffixes/prefix (case-insensitively, for case-insensitive
/// filesystems such as macOS's default). Every other id was already a valid
/// file name on Unix and keeps the name it was stored under before this
/// check existed (`chat:42`, `2026-12-08T10:00`, `con`, `a\b`). Windows,
/// where those characters and names are invalid or alias other files,
/// additionally escapes them.
fn is_safe_component(id: &str) -> bool {
    if id.is_empty() || id == "." || id == ".." || id.starts_with('%') {
        return false;
    }
    if id.contains(['/', '\0']) {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    if RESERVED_ID_SUFFIXES.iter().any(|s| lower.ends_with(s))
        || lower.starts_with(RESERVED_ID_PREFIX)
    {
        return false;
    }
    is_safe_on_platform(id)
}

/// Windows-only restrictions: the reserved characters and the rest of the
/// control range, a trailing dot or space (stripped, so `a.` aliases `a`),
/// and device-name stems (`con`, `aux.x`).
#[cfg(windows)]
fn is_safe_on_platform(id: &str) -> bool {
    if id.chars().any(|c| {
        matches!(c, '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*') || c.is_ascii_control()
    }) {
        return false;
    }
    if id.ends_with('.') || id.ends_with(' ') {
        return false;
    }
    !is_windows_device_name(id)
}

#[cfg(not(windows))]
fn is_safe_on_platform(_id: &str) -> bool {
    true
}

/// Map a user or session id to the path component it is stored under.
///
/// A safe id (see [`is_safe_component`]) maps to itself, so the files of
/// existing sessions keep their names. Any other id (empty, `.`, `..`,
/// absolute or containing a separator or NUL, one that would alias another
/// kind's file name, and on Windows one with a reserved character or device
/// name) becomes `%` followed by its bytes, every
/// byte outside `[A-Za-z0-9-]` written as `%XX`. A safe id never starts with
/// `%` and the encoding is reversible, so no two ids share a component, and
/// an encoded component has no `.`, so it cannot carry a reserved suffix.
///
/// Rust-only hardening: Python has no filesystem store (see the module doc),
/// and its stores accept any non-empty id (topoteretes/cognee@351fc3274
/// `cognee/infrastructure/session/session_manager.py:56-79`), as this one
/// still does.
fn path_component(id: &str) -> Cow<'_, str> {
    if is_safe_component(id) {
        return Cow::Borrowed(id);
    }
    let mut out = String::with_capacity(1 + id.len() * 3);
    out.push('%');
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Cow::Owned(out)
}

/// The directory holding a user's session files; `None` is `default`.
fn user_dir(base: &Path, user_id: Option<&str>) -> PathBuf {
    base.join(path_component(user_id.unwrap_or("default")).as_ref())
}

fn session_file(base: &Path, user_id: Option<&str>, session_id: &str) -> PathBuf {
    user_dir(base, user_id).join(format!("{}.json", path_component(session_id)))
}

async fn load_entries(path: &Path) -> Result<Vec<FsQAEntry>, SessionError> {
    match fs::read_to_string(path).await {
        Ok(contents) if !contents.is_empty() => serde_json::from_str(&contents)
            .map_err(|e| SessionError::StoreError(format!("json parse error: {e}"))),
        Ok(_) => Ok(vec![]),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(SessionError::StoreError(format!("fs read error: {e}"))),
    }
}

async fn save_entries(path: &Path, entries: &[FsQAEntry]) -> Result<(), SessionError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .map_err(|e| SessionError::StoreError(format!("fs mkdir error: {e}")))?;
    }
    let json = serde_json::to_string_pretty(entries)
        .map_err(|e| SessionError::StoreError(format!("json error: {e}")))?;
    fs::write(path, json)
        .await
        .map_err(|e| SessionError::StoreError(format!("fs write error: {e}")))?;
    Ok(())
}

fn build_entry(qa_id: &str, question: &str, answer: &str, context: Option<&str>) -> FsQAEntry {
    FsQAEntry {
        time: Utc::now().to_rfc3339(),
        question: question.to_string(),
        context: context.unwrap_or("").to_string(),
        answer: answer.to_string(),
        qa_id: qa_id.to_string(),
        feedback_text: None,
        feedback_score: None,
        used_graph_element_ids: None,
        used_session_context_ids: None,
        memify_metadata: None,
    }
}

fn fs_entry_to_domain(e: &FsQAEntry, session_id: &str) -> SessionQAEntry {
    let used_graph_element_ids = e
        .used_graph_element_ids
        .as_ref()
        .and_then(|v| serde_json::from_value::<UsedGraphElementIds>(v.clone()).ok());
    let memify_metadata = e
        .memify_metadata
        .as_ref()
        .and_then(|v| serde_json::from_value::<HashMap<String, serde_json::Value>>(v.clone()).ok());

    SessionQAEntry {
        id: qa_entry_uuid(&e.qa_id),
        session_id: session_id.to_string(),
        user_id: None,
        question: e.question.clone(),
        answer: e.answer.clone(),
        context: if e.context.is_empty() {
            None
        } else {
            Some(e.context.clone())
        },
        created_at: chrono::DateTime::parse_from_rfc3339(&e.time)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        feedback_text: e.feedback_text.clone(),
        feedback_score: e.feedback_score,
        used_graph_element_ids,
        used_session_context_ids: e.used_session_context_ids.clone(),
        memify_metadata,
    }
}

/// The graph-knowledge snapshot file of the removed graph-to-session sync.
/// Only `delete_session` still touches it, to clean up files written before
/// the removal (Python keeps the same one-release cleanup).
fn legacy_graph_context_file(base: &Path, user_id: Option<&str>, session_id: &str) -> PathBuf {
    user_dir(base, user_id).join(format!(
        "{RESERVED_ID_PREFIX}{}.json",
        path_component(session_id)
    ))
}

fn trace_session_file(base: &Path, user_id: &str, session_id: &str) -> PathBuf {
    user_dir(base, Some(user_id)).join(format!("{}.traces.json", path_component(session_id)))
}

fn context_session_file(base: &Path, user_id: Option<&str>, session_id: &str) -> PathBuf {
    user_dir(base, user_id).join(format!("{}.context.json", path_component(session_id)))
}

/// Load a JSON array file (trace steps, session-context rows); a missing or
/// empty file is an empty list.
async fn load_json_list<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> Result<Vec<T>, SessionError> {
    match fs::read_to_string(path).await {
        Ok(contents) if !contents.is_empty() => serde_json::from_str(&contents)
            .map_err(|e| SessionError::StoreError(format!("json parse error: {e}"))),
        Ok(_) => Ok(vec![]),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(SessionError::StoreError(format!("fs read error: {e}"))),
    }
}

async fn save_json_list<T: serde::Serialize>(path: &Path, items: &[T]) -> Result<(), SessionError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .map_err(|e| SessionError::StoreError(format!("fs mkdir error: {e}")))?;
    }
    let json = serde_json::to_string_pretty(items)
        .map_err(|e| SessionError::StoreError(format!("json error: {e}")))?;
    fs::write(path, json)
        .await
        .map_err(|e| SessionError::StoreError(format!("fs write error: {e}")))?;
    Ok(())
}

/// Remove `path`; whether it existed.
async fn remove_if_exists(path: &Path) -> Result<bool, SessionError> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(SessionError::StoreError(format!("fs delete error: {e}"))),
    }
}

/// Apply a `SessionQAUpdate` to an `FsQAEntry` in place.
fn apply_update_to_fs_entry(entry: &mut FsQAEntry, updates: &SessionQAUpdate) {
    if let Some(ref q) = updates.question {
        entry.question = q.clone();
    }
    if let Some(ref a) = updates.answer {
        entry.answer = a.clone();
    }
    if let Some(ref ctx) = updates.context {
        entry.context = ctx.as_deref().unwrap_or("").to_string();
    }
    if let Some(ref ft) = updates.feedback_text {
        entry.feedback_text = ft.clone();
    }
    if let Some(ref fs) = updates.feedback_score {
        entry.feedback_score = *fs;
    }
    if let Some(ref ids) = updates.used_graph_element_ids {
        entry.used_graph_element_ids = ids
            .as_ref()
            .map(|v| serde_json::to_value(v).unwrap_or_default());
    }
    if let Some(ref ids) = updates.used_session_context_ids {
        entry.used_session_context_ids = ids.clone().filter(|ids| !ids.is_empty());
    }
    if let Some(ref mm) = updates.memify_metadata {
        entry.memify_metadata = mm
            .as_ref()
            .map(|v| crate::types::merge_memify_metadata(entry.memify_metadata.take(), v));
    }
}

// ---------------------------------------------------------------------------
// trait impl
// ---------------------------------------------------------------------------

#[async_trait]
impl SessionStore for FsSessionStore {
    async fn create_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        question: &str,
        answer: &str,
        context: Option<&str>,
    ) -> Result<String, SessionError> {
        let path = session_file(&self.base_dir, user_id, session_id);
        let qa_id = Uuid::new_v4().to_string();
        let entry = build_entry(&qa_id, question, answer, context);

        self.expire(&path).await?;
        let mut entries = load_entries(&path).await?;
        entries.push(entry);
        save_entries(&path, &entries).await?;

        Ok(qa_id)
    }

    async fn get_latest_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        last_n: usize,
    ) -> Result<Vec<SessionQAEntry>, SessionError> {
        let path = session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        let entries = load_entries(&path).await?;

        let start = entries.len().saturating_sub(last_n);
        Ok(entries[start..]
            .iter()
            .map(|e| fs_entry_to_domain(e, session_id))
            .collect())
    }

    async fn get_all_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionQAEntry>, SessionError> {
        let path = session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        let entries = load_entries(&path).await?;
        Ok(entries
            .iter()
            .map(|e| fs_entry_to_domain(e, session_id))
            .collect())
    }

    async fn delete_session(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<bool, SessionError> {
        let path = session_file(&self.base_dir, user_id, session_id);
        let existed = remove_if_exists(&path).await?;

        // Also remove a legacy graph-context snapshot; a missing one is the
        // usual case. It does not count toward "existed".
        let gc_path = legacy_graph_context_file(&self.base_dir, user_id, session_id);
        remove_if_exists(&gc_path).await?;

        // And its session-context rows, which count toward "existed" as in
        // Python's `delete_session`.
        let ctx_path = context_session_file(&self.base_dir, user_id, session_id);
        let context_existed = remove_if_exists(&ctx_path).await?;

        // And its trace steps, which count toward "existed" too: Python's
        // Redis `delete_session` erases the trace list with the session
        // (topoteretes/cognee@351fc3274
        // `cognee/infrastructure/databases/cache/redis/RedisAdapter.py:488-509`).
        let trace_path =
            trace_session_file(&self.base_dir, user_id.unwrap_or("default"), session_id);
        let traces_existed = remove_if_exists(&trace_path).await?;

        Ok(existed || context_existed || traces_existed)
    }

    async fn delete_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
    ) -> Result<bool, SessionError> {
        let path = session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        let mut entries = load_entries(&path).await?;
        let before = entries.len();
        entries.retain(|e| qa_entry_uuid(&e.qa_id) != qa_entry_uuid(qa_id));

        if entries.len() == before {
            return Ok(false);
        }

        if entries.is_empty() {
            // Clean up empty file
            let _ = fs::remove_file(&path).await;
        } else {
            save_entries(&path, &entries).await?;
        }

        Ok(true)
    }

    async fn prune(&self) -> Result<(), SessionError> {
        // Remove the entire base directory and recreate it empty.
        // Errors are ignored when the directory does not exist yet.
        match fs::remove_dir_all(&self.base_dir).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(SessionError::StoreError(format!(
                    "fs prune remove_dir_all error: {e}"
                )));
            }
        }
        fs::create_dir_all(&self.base_dir)
            .await
            .map_err(|e| SessionError::StoreError(format!("fs prune create_dir_all error: {e}")))?;
        Ok(())
    }

    async fn update_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
        updates: SessionQAUpdate,
    ) -> Result<bool, SessionError> {
        let path = session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        let mut entries = load_entries(&path).await?;

        let Some(entry) = entries
            .iter_mut()
            .find(|e| qa_entry_uuid(&e.qa_id) == qa_entry_uuid(qa_id))
        else {
            return Ok(false);
        };

        apply_update_to_fs_entry(entry, &updates);
        save_entries(&path, &entries).await?;
        Ok(true)
    }

    async fn save_trace_step(
        &self,
        user_id: &str,
        session_id: &str,
        step: SessionTraceStep,
    ) -> Result<String, SessionError> {
        let path = trace_session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        let mut steps = load_json_list(&path).await?;
        let trace_id = step.trace_id.clone();
        steps.push(step);
        save_json_list(&path, &steps).await?;
        Ok(trace_id)
    }

    async fn read_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        let path = trace_session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        load_json_list(&path).await
    }

    async fn create_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry: SessionContextRow,
    ) -> Result<(), SessionError> {
        let path = context_session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        let mut rows: Vec<SessionContextRow> = load_json_list(&path).await?;
        rows.push(entry);
        save_json_list(&path, &rows).await
    }

    async fn get_session_context_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionContextRow>, SessionError> {
        let path = context_session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        load_json_list(&path).await
    }

    async fn update_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry_id: &str,
        merge: SessionContextRow,
    ) -> Result<bool, SessionError> {
        let path = context_session_file(&self.base_dir, user_id, session_id);
        self.expire(&path).await?;
        let mut rows: Vec<SessionContextRow> = load_json_list(&path).await?;
        let Some(row) = rows
            .iter_mut()
            .find(|row| row.get("id").and_then(serde_json::Value::as_str) == Some(entry_id))
        else {
            return Ok(false);
        };
        row.extend(merge);
        save_json_list(&path, &rows).await?;
        Ok(true)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    /// Every Windows device name is recognised, whatever the case or
    /// extension: `COM0`/`LPT0`, `CONIN$`/`CONOUT$` and the superscript-digit
    /// `COM¹`-`COM³` / `LPT¹`-`LPT³` were missed and stored verbatim.
    #[test]
    fn windows_device_names_cover_every_reserved_stem() {
        for name in [
            "con",
            "PRN",
            "aux.txt",
            "nul",
            "COM0",
            "com1",
            "COM9",
            "lpt0",
            "LPT9.log",
            "CONIN$",
            "conout$.x",
            "COM¹",
            "com²",
            "COM³.txt",
            "LPT¹",
            "lpt²",
            "LPT³ .txt",
        ] {
            assert!(is_windows_device_name(name), "{name:?} is a device name");
        }
        for name in [
            "console", "com10", "lpt", "conin", "COM´", "chat:42", "a.con",
        ] {
            assert!(
                !is_windows_device_name(name),
                "{name:?} is not a device name"
            );
        }
    }

    /// A Python-shaped `memify_metadata` (lists, ints) decodes with every key
    /// intact; it used to be dropped whole because only bools were accepted.
    #[test]
    fn python_shaped_memify_metadata_decodes_with_all_keys() {
        let mut e = build_entry("q1", "q", "a", None);
        e.memify_metadata = Some(serde_json::json!({
            "feedback_weights_applied": true,
            "feedback_weights_applied_node_ids": ["a"],
            "feedback_weights_attempts": 2,
            "note": "x",
        }));
        let m = fs_entry_to_domain(&e, "s")
            .memify_metadata
            .expect("metadata decodes");
        assert_eq!(m.len(), 4);
        assert_eq!(m["feedback_weights_applied"], serde_json::json!(true));
        assert_eq!(
            m["feedback_weights_applied_node_ids"],
            serde_json::json!(["a"])
        );
        assert_eq!(m["feedback_weights_attempts"], serde_json::json!(2));
        assert_eq!(m["note"], serde_json::json!("x"));
    }

    /// A foreign writer's non-UUID `qa_id` reads back as a stable id that
    /// addresses the same entry in `update_qa_entry`, and an uppercase UUID
    /// matches its lowercase spelling.
    #[tokio::test]
    async fn non_uuid_and_uppercase_qa_ids_are_addressable() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());
        let path = session_file(dir.path(), None, "s1");
        let upper = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";
        save_entries(
            &path,
            &[
                build_entry("legacy-id", "q1", "a1", None),
                build_entry(upper, "q2", "a2", None),
            ],
        )
        .await
        .expect("seed entries");

        let first = store.get_all_qa_entries("s1", None).await.expect("read");
        let second = store.get_all_qa_entries("s1", None).await.expect("read");
        assert_eq!(first[0].id, second[0].id, "the id is stable across reads");

        for entry in &first {
            let updated = store
                .update_qa_entry(
                    "s1",
                    None,
                    &entry.id.to_string(),
                    SessionQAUpdate {
                        feedback_score: Some(Some(4)),
                        ..Default::default()
                    },
                )
                .await
                .expect("update");
            assert!(updated, "{} must be addressable by its own id", entry.id);
        }
        let after = store.get_all_qa_entries("s1", None).await.expect("read");
        assert!(after.iter().all(|e| e.feedback_score == Some(4)));
    }

    /// A stored non-object value still decodes as `None`.
    #[test]
    fn non_object_memify_metadata_decodes_as_none() {
        let mut e = build_entry("q1", "q", "a", None);
        e.memify_metadata = Some(serde_json::json!([1, 2]));
        assert!(fs_entry_to_domain(&e, "s").memify_metadata.is_none());
    }

    /// Mixed-type values round trip through the store and a later write
    /// overwrites only the keys it sends.
    #[tokio::test]
    async fn memify_metadata_mixed_values_round_trip_and_merge() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path().to_path_buf());
        let qa_id = store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");
        let first = HashMap::from([
            ("list".to_string(), serde_json::json!(["a", "b"])),
            ("int".to_string(), serde_json::json!(3)),
            ("str".to_string(), serde_json::json!("s")),
            ("flag".to_string(), serde_json::json!(true)),
        ]);
        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    memify_metadata: Some(Some(first)),
                    ..Default::default()
                },
            )
            .await
            .expect("update should succeed");
        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    memify_metadata: Some(Some(HashMap::from([(
                        "int".to_string(),
                        serde_json::json!(4),
                    )]))),
                    ..Default::default()
                },
            )
            .await
            .expect("update should succeed");
        let entries = store
            .get_all_qa_entries("sess1", None)
            .await
            .expect("get should succeed");
        let m = entries[0].memify_metadata.as_ref().expect("metadata");
        assert_eq!(m["list"], serde_json::json!(["a", "b"]));
        assert_eq!(m["int"], serde_json::json!(4));
        assert_eq!(m["str"], serde_json::json!("s"));
        assert_eq!(m["flag"], serde_json::json!(true));
    }

    /// Push `path`'s last write `age` into the past.
    fn age_file(path: &Path, age: std::time::Duration) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    /// With a TTL, a session file not written for longer than it reads as
    /// gone (and is deleted); a fresh one, or any file without a TTL, stays.
    #[tokio::test]
    async fn session_ttl_expires_files_not_written_within_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsSessionStore::new(dir.path()).with_session_ttl_seconds(60);
        store
            .create_qa_entry("s", Some("u"), "q", "a", None)
            .await
            .unwrap();
        assert_eq!(
            store
                .get_all_qa_entries("s", Some("u"))
                .await
                .unwrap()
                .len(),
            1
        );

        let qa = session_file(dir.path(), Some("u"), "s");
        age_file(&qa, std::time::Duration::from_secs(120));

        let untimed = FsSessionStore::new(dir.path());
        assert_eq!(
            untimed
                .get_all_qa_entries("s", Some("u"))
                .await
                .unwrap()
                .len(),
            1,
            "without a TTL nothing expires"
        );

        assert!(
            store
                .get_all_qa_entries("s", Some("u"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!qa.exists(), "the expired file is deleted");
    }

    #[tokio::test]
    async fn create_and_read_entry_has_no_feedback() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());

        let qa_id = store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");

        let entries = store
            .get_all_qa_entries("sess1", None)
            .await
            .expect("get should succeed");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id.to_string(), qa_id);
        assert!(entries[0].feedback_text.is_none());
        assert!(entries[0].feedback_score.is_none());
        assert!(entries[0].used_graph_element_ids.is_none());
        assert!(entries[0].used_session_context_ids.is_none());
        assert!(entries[0].memify_metadata.is_none());
    }

    #[tokio::test]
    async fn update_qa_entry_sets_feedback_fields() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());

        let qa_id = store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");

        let updated = store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    feedback_text: Some(Some("Great answer!".to_string())),
                    feedback_score: Some(Some(5)),
                    ..Default::default()
                },
            )
            .await
            .expect("update should succeed");

        assert!(updated);

        let entries = store
            .get_all_qa_entries("sess1", None)
            .await
            .expect("get should succeed");

        assert_eq!(entries[0].feedback_text.as_deref(), Some("Great answer!"));
        assert_eq!(entries[0].feedback_score, Some(5));
    }

    #[tokio::test]
    async fn update_qa_entry_clears_feedback() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());

        let qa_id = store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");

        // Set feedback
        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    feedback_text: Some(Some("Good".to_string())),
                    feedback_score: Some(Some(4)),
                    ..Default::default()
                },
            )
            .await
            .expect("set should succeed");

        // Clear feedback
        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    feedback_text: Some(None),
                    feedback_score: Some(None),
                    ..Default::default()
                },
            )
            .await
            .expect("clear should succeed");

        let entries = store
            .get_all_qa_entries("sess1", None)
            .await
            .expect("get should succeed");

        assert!(entries[0].feedback_text.is_none());
        assert!(entries[0].feedback_score.is_none());
    }

    #[tokio::test]
    async fn update_qa_entry_not_found() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());

        store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");

        let updated = store
            .update_qa_entry("sess1", None, "nonexistent", SessionQAUpdate::default())
            .await
            .expect("update call should succeed even when not found");

        assert!(!updated);
    }

    #[tokio::test]
    async fn update_qa_entry_with_graph_element_ids() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());

        let qa_id = store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");

        let ids = UsedGraphElementIds {
            node_ids: vec!["node-1".to_string(), "node-2".to_string()],
            edge_ids: vec!["edge-1".to_string()],
        };

        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    used_graph_element_ids: Some(Some(ids)),
                    ..Default::default()
                },
            )
            .await
            .expect("update should succeed");

        let entries = store
            .get_all_qa_entries("sess1", None)
            .await
            .expect("get should succeed");

        let graph_ids = entries[0]
            .used_graph_element_ids
            .as_ref()
            .expect("should have graph element ids");
        assert_eq!(graph_ids.node_ids, vec!["node-1", "node-2"]);
        assert_eq!(graph_ids.edge_ids, vec!["edge-1"]);
    }

    #[tokio::test]
    async fn used_session_context_ids_round_trip_and_empty_normalizes_to_none() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());
        let qa_id = store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");

        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    used_session_context_ids: Some(Some(vec!["ctx-1".into(), "ctx-2".into()])),
                    ..Default::default()
                },
            )
            .await
            .expect("update should succeed");
        let entries = store.get_all_qa_entries("sess1", None).await.unwrap();
        assert_eq!(
            entries[0].used_session_context_ids.as_deref(),
            Some(["ctx-1".to_string(), "ctx-2".to_string()].as_slice())
        );

        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    used_session_context_ids: Some(Some(vec![])),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let entries = store.get_all_qa_entries("sess1", None).await.unwrap();
        assert!(entries[0].used_session_context_ids.is_none());
    }

    #[tokio::test]
    async fn update_qa_entry_with_memify_metadata() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());

        let qa_id = store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");

        let mut meta = HashMap::new();
        meta.insert("feedback_weights_applied".to_string(), false.into());

        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    memify_metadata: Some(Some(meta)),
                    ..Default::default()
                },
            )
            .await
            .expect("update should succeed");

        let entries = store
            .get_all_qa_entries("sess1", None)
            .await
            .expect("get should succeed");

        let mm = entries[0]
            .memify_metadata
            .as_ref()
            .expect("should have memify metadata");
        assert_eq!(
            mm.get("feedback_weights_applied"),
            Some(&serde_json::json!(false))
        );

        // A second write overlays its own keys (Python's `update_qa` merge).
        store
            .update_qa_entry(
                "sess1",
                None,
                &qa_id,
                SessionQAUpdate {
                    memify_metadata: Some(Some(HashMap::from([(
                        "preference_turn_counted".to_string(),
                        true.into(),
                    )]))),
                    ..Default::default()
                },
            )
            .await
            .expect("update should succeed");
        let entries = store
            .get_all_qa_entries("sess1", None)
            .await
            .expect("get should succeed");
        let mm = entries[0].memify_metadata.as_ref().expect("metadata");
        assert_eq!(
            mm.get("feedback_weights_applied"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            mm.get("preference_turn_counted"),
            Some(&serde_json::json!(true))
        );
    }

    /// A graph-context snapshot left by the removed graph-to-session sync is
    /// deleted with its session.
    #[tokio::test]
    async fn delete_session_also_removes_a_legacy_graph_context_file() {
        let dir = tempfile::tempdir().expect("tempdir creation must succeed");
        let store = FsSessionStore::new(dir.path());

        store
            .create_qa_entry("sess1", None, "q1?", "a1", None)
            .await
            .expect("create should succeed");
        let legacy = legacy_graph_context_file(dir.path(), None, "sess1");
        std::fs::write(&legacy, "\"some context\"").expect("write legacy file");

        let deleted = store
            .delete_session("sess1", None)
            .await
            .expect("delete should succeed");
        assert!(deleted);
        assert!(!legacy.exists(), "the legacy snapshot is removed");
    }

    /// Test-only inverse of [`path_component`].
    fn decode_component(component: &str) -> String {
        let Some(encoded) = component.strip_prefix('%') else {
            return component.to_string();
        };
        let bytes = encoded.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    const ADVERSARIAL_IDS: &[&str] = &[
        "",
        ".",
        "..",
        "../escape",
        "../../escape",
        "/etc/passwd",
        "a/b",
        "a\\b",
        "C:\\x",
        "nul\0byte",
        "%",
        "%41",
        "A",
        "con",
        "CON.txt",
        "Lpt9",
        "com1 ",
        "trailing.",
        "trailing ",
        "s.traces",
        "s.TRACES",
        "s.context",
        "_graph_context_s",
        "_GRAPH_CONTEXT_s",
        "a:b",
        "q?*<>|\"",
        "line\nbreak",
        "ünïcödé/../x",
        "s",
        "default_session",
        "my.session",
        "0b0c3d7e-8f1a-4b2c-9d3e-4f5a6b7c8d9e",
    ];

    /// Ordinary ids map to themselves, so existing files keep their names.
    #[test]
    fn safe_ids_keep_their_file_names() {
        for id in [
            "s",
            "default",
            "default_session",
            "default_session_0b0c3d7e-8f1a-4b2c-9d3e-4f5a6b7c8d9e",
            "my.session",
            "ünïcödé",
            "console",
            "a%b",
        ] {
            assert_eq!(path_component(id), id, "{id:?} must stay verbatim");
        }
        let base = Path::new("/root");
        assert_eq!(
            session_file(base, Some("u"), "s"),
            Path::new("/root/u/s.json")
        );
        assert_eq!(
            trace_session_file(base, "u", "s"),
            Path::new("/root/u/s.traces.json")
        );
        assert_eq!(
            context_session_file(base, None, "s"),
            Path::new("/root/default/s.context.json")
        );
        assert_eq!(
            legacy_graph_context_file(base, None, "s"),
            Path::new("/root/default/_graph_context_s.json")
        );
    }

    /// Ids that were valid Unix file names before the containment check
    /// (a `:`, other Windows-reserved characters, device-name stems, a
    /// trailing dot or space, a backslash, control characters other than
    /// NUL) keep the file names they were stored under, so existing FS
    /// sessions stay readable after an upgrade.
    #[cfg(unix)]
    #[test]
    fn unix_valid_ids_keep_their_pre_containment_file_names() {
        for id in [
            "chat:42",
            "2026-12-08T10:00",
            "q?*<>|\"",
            "con",
            "aux.x",
            "CON.txt",
            "trailing.",
            "trailing ",
            "a\\b",
            "line\nbreak",
        ] {
            assert_eq!(path_component(id), id, "{id:?} must stay verbatim on unix");
        }
        let base = Path::new("/root");
        assert_eq!(
            session_file(base, Some("u"), "chat:42"),
            Path::new("/root/u/chat:42.json")
        );
        assert_eq!(
            trace_session_file(base, "u", "2026-12-08T10:00"),
            Path::new("/root/u/2026-12-08T10:00.traces.json")
        );
        assert_eq!(
            context_session_file(base, Some("chat:42"), "2026-12-08T10:00"),
            Path::new("/root/chat:42/2026-12-08T10:00.context.json")
        );
    }

    /// Every adversarial id becomes one plain file-name component that
    /// decodes back to it, and no two ids share a component.
    #[test]
    fn path_component_is_contained_and_injective() {
        let mut seen = std::collections::HashSet::new();
        for id in ADVERSARIAL_IDS {
            let c = path_component(id);
            assert_eq!(decode_component(&c), *id, "{id:?} must round-trip");
            assert!(seen.insert(c.to_string()), "{id:?} collides as {c:?}");
            let mut parts = Path::new(c.as_ref()).components();
            assert!(
                matches!(parts.next(), Some(std::path::Component::Normal(_)))
                    && parts.next().is_none(),
                "{id:?} must be one normal component, got {c:?}"
            );
            if *c != **id {
                assert!(c.starts_with('%') && !c.contains('.'), "{id:?} -> {c:?}");
            }
        }
    }

    /// No two kinds of file name the same file, even on a case-insensitive
    /// filesystem. (Two ids differing only in case still share a file there,
    /// as they always have.)
    #[test]
    fn file_names_do_not_alias_across_kinds() {
        let base = Path::new("/root");
        let mut seen = std::collections::HashMap::new();
        for id in ADVERSARIAL_IDS {
            for (kind, path) in [
                ("qa", session_file(base, Some("u"), id)),
                ("traces", trace_session_file(base, "u", id)),
                ("context", context_session_file(base, Some("u"), id)),
                ("legacy", legacy_graph_context_file(base, Some("u"), id)),
            ] {
                let key = path.to_string_lossy().to_lowercase();
                if let Some(prev) = seen.insert(key, (kind, *id))
                    && prev.0 != kind
                {
                    panic!(
                        "{kind} file of {id:?} aliases the {} file of {:?}",
                        prev.0, prev.1
                    );
                }
            }
        }
    }
}
