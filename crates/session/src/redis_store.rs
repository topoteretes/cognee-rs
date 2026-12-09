//! Redis-backed session store — compatible with Python's `RedisAdapter`.
//!
//! Entries are stored as JSON strings in Redis lists under the key
//! `agent_sessions:{user_id}:{session_id}`, matching the Python SDK format.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::Utc;
use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;
use uuid::Uuid;

use crate::context_entry::SessionContextRow;
use crate::error::SessionError;
use crate::session_store::{SessionQAUpdate, SessionStore};
use crate::types::{SessionQAEntry, SessionTraceStep, UsedGraphElementIds, qa_entry_uuid};

/// A single Q&A entry as serialised to/from Redis (Python-compatible JSON).
#[derive(serde::Serialize, serde::Deserialize)]
struct RedisQAEntry {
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

/// Redis-backed session store.
///
/// Uses the same key format and JSON layout as the Python `RedisAdapter` so
/// both SDKs can share a Redis instance.
pub struct RedisSessionStore {
    conn: MultiplexedConnection,
    /// Seconds a session's keys live after its last write; 0 never expires.
    session_ttl_seconds: u64,
}

impl RedisSessionStore {
    /// Connect to Redis and return a ready-to-use store.
    pub async fn new(redis_url: &str) -> Result<Self, SessionError> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| SessionError::StoreError(format!("redis client error: {e}")))?;
        let conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| SessionError::StoreError(format!("redis connection error: {e}")))?;
        Ok(Self::from_connection(conn))
    }

    /// Connect to Redis at `host:port` with optional credentials.
    ///
    /// Unlike [`Self::new`], nothing is spliced into a URL: the host and the
    /// credentials travel as separate fields (as Python's `RedisAdapter`
    /// passes them as separate kwargs), so a password with URL-reserved
    /// characters (`@`, `/`, `#`, `%`, …) or a bare IPv6 host such as `::1`
    /// reaches the server verbatim. An empty username or password means
    /// "none".
    pub async fn connect(
        host: &str,
        port: u16,
        username: &str,
        password: &str,
    ) -> Result<Self, SessionError> {
        let client = redis::Client::open(connection_info(host, port, username, password))
            .map_err(|e| SessionError::StoreError(format!("redis client error: {e}")))?;
        let conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| SessionError::StoreError(format!("redis connection error: {e}")))?;
        Ok(Self::from_connection(conn))
    }

    /// Build from an already-established connection.
    pub fn from_connection(conn: MultiplexedConnection) -> Self {
        Self {
            conn,
            session_ttl_seconds: 0,
        }
    }

    /// Expire a session's keys (Q&A list, trace list, session-context list)
    /// this
    /// many seconds after their last write, as Python's `RedisAdapter` does
    /// with `session_ttl_seconds` (default 604 800, 7 days). `0` never
    /// expires them, the behaviour of a store built without this call.
    #[must_use]
    pub fn with_session_ttl_seconds(mut self, seconds: u64) -> Self {
        self.session_ttl_seconds = seconds;
        self
    }

    /// Python's `_apply_session_ttl`: (re)arm `key`'s expiry after a write.
    async fn apply_session_ttl(
        &self,
        conn: &mut MultiplexedConnection,
        key: &str,
    ) -> Result<(), SessionError> {
        if self.session_ttl_seconds == 0 {
            return Ok(());
        }
        let seconds = i64::try_from(self.session_ttl_seconds).unwrap_or(i64::MAX);
        conn.expire::<_, ()>(key, seconds).await.map_err(map_err)
    }

    /// The raw trace steps from list index `start` to the end: Python's
    /// `get_agent_trace_session` LRANGE (`RedisAdapter.py:661-681`), with a
    /// not-yet-migrated legacy `cognee:trace:` list read in front of the
    /// `agent_traces:` one ([`READ_TRACE_RANGE`]).
    async fn trace_range(
        &self,
        user_id: &str,
        session_id: &str,
        start: isize,
    ) -> Result<Vec<String>, SessionError> {
        let mut conn = self.conn.clone();
        redis::Script::new(READ_TRACE_RANGE)
            .key(trace_key(user_id, session_id)?)
            .key(legacy_trace_key(user_id, session_id)?)
            .arg(start)
            .arg(-1)
            .invoke_async(&mut conn)
            .await
            .map_err(map_err)
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// The connection info for [`RedisSessionStore::connect`]: TCP `host:port`,
/// database 0, and the credentials as-is (empty → `None`).
fn connection_info(host: &str, port: u16, username: &str, password: &str) -> redis::ConnectionInfo {
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_string());
    redis::ConnectionInfo {
        addr: redis::ConnectionAddr::Tcp(host.to_string(), port),
        redis: redis::RedisConnectionInfo {
            username: non_empty(username),
            password: non_empty(password),
            ..Default::default()
        },
    }
}

/// The user segment of a key: `user_id`, `None` meaning `default`.
///
/// A `:` in it is refused, since the keys are `{prefix}:{user}:{session}` and
/// user `a:b` with session `c` would share a key with user `a` and session
/// `b:c`. The session id may hold `:`, as the last segment. The Q&A,
/// session-context and trace key bytes are Python's
/// (topoteretes/cognee@351fc3274
/// `cognee/infrastructure/databases/cache/redis/RedisAdapter.py:98-111`). The
/// check is Rust-only hardening. Python builds its keys with no check, so
/// this only refuses a non-UUID user id containing `:`, which no binding or
/// CLI path produces (they pass the owner's UUID).
fn key_user(user_id: Option<&str>) -> Result<&str, SessionError> {
    let uid = user_id.unwrap_or("default");
    if uid.contains(':') {
        return Err(SessionError::InvalidParameter(format!(
            "user_id must not contain ':' (it separates Redis key segments): {uid:?}"
        )));
    }
    Ok(uid)
}

fn session_key(user_id: Option<&str>, session_id: &str) -> Result<String, SessionError> {
    let uid = key_user(user_id)?;
    Ok(format!("agent_sessions:{uid}:{session_id}"))
}

fn build_entry(qa_id: &str, question: &str, answer: &str, context: Option<&str>) -> RedisQAEntry {
    RedisQAEntry {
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

fn redis_entry_to_domain(e: &RedisQAEntry, session_id: &str) -> SessionQAEntry {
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

/// The graph-knowledge snapshot key of the removed graph-to-session sync.
/// Only `delete_session` and `prune` still touch it, to clean up keys written
/// before the removal (Python keeps the same one-release cleanup).
fn legacy_graph_context_key(
    user_id: Option<&str>,
    session_id: &str,
) -> Result<String, SessionError> {
    let uid = key_user(user_id)?;
    Ok(format!("graph_knowledge:{uid}:{session_id}"))
}

/// Python's `RedisAdapter._agent_trace_key` (topoteretes/cognee@351fc3274
/// `cognee/infrastructure/databases/cache/redis/RedisAdapter.py:103-106`),
/// so both SDKs read, count and erase the same trace list.
fn trace_key(user_id: &str, session_id: &str) -> Result<String, SessionError> {
    let uid = key_user(Some(user_id))?;
    Ok(format!("agent_traces:{uid}:{session_id}"))
}

/// The trace key Rust wrote before it adopted Python's [`trace_key`]. The
/// next `save_trace_step` moves its list into the new key
/// ([`SAVE_TRACE_STEP`]); until then reads and counts treat its steps as
/// the front of the trace list ([`READ_TRACE_RANGE`]), and
/// `delete_session` erases it. Rust-only: Python never wrote it.
fn legacy_trace_key(user_id: &str, session_id: &str) -> Result<String, SessionError> {
    let uid = key_user(Some(user_id))?;
    Ok(format!("cognee:trace:{uid}:{session_id}"))
}

/// `save_trace_step` in one atomic step: move a legacy `cognee:trace:` list
/// (`KEYS[2]`) into `agent_traces:` (`KEYS[1]`), then RPUSH the step
/// (`ARGV[1]`) and arm the session TTL (`ARGV[2]`, `0` = none).
///
/// The move is a RENAME (which keeps the legacy key's TTL) when the new key
/// is absent. When both exist (a Python process wrote the new key), the
/// legacy steps are older, so they go in front, and the legacy key is
/// removed. The RPUSH + EXPIRE is Python's `append_agent_trace_step`
/// (`RedisAdapter.py:620-659`); the migration is Rust-only and changes no
/// list Python would read.
const SAVE_TRACE_STEP: &str = r"
local new_key, legacy_key = KEYS[1], KEYS[2]
if redis.call('EXISTS', legacy_key) == 1 then
  if redis.call('EXISTS', new_key) == 0 then
    redis.call('RENAME', legacy_key, new_key)
  else
    local old = redis.call('LRANGE', legacy_key, 0, -1)
    for i = #old, 1, -1 do
      redis.call('LPUSH', new_key, old[i])
    end
    redis.call('DEL', legacy_key)
  end
end
redis.call('RPUSH', new_key, ARGV[1])
local ttl = tonumber(ARGV[2])
if ttl > 0 then
  redis.call('EXPIRE', new_key, ttl)
end
return 1
";

/// `LRANGE KEYS[1] ARGV[1] ARGV[2]` over the legacy `cognee:trace:` list
/// (`KEYS[2]`) followed by the `agent_traces:` list (`KEYS[1]`), read as one
/// list in one atomic step, with LRANGE's index rules (negative counts from
/// the end, out-of-range clamped). That is the order [`SAVE_TRACE_STEP`]
/// merges them in, so positions do not shift when the next write migrates
/// the legacy steps. Both keys exist when Python appended to
/// `agent_traces:` after a pre-upgrade Rust wrote `cognee:trace:`; with
/// only one of them the result is a plain LRANGE of it.
const READ_TRACE_RANGE: &str = r"
local new_key, legacy_key = KEYS[1], KEYS[2]
local start, stop = tonumber(ARGV[1]), tonumber(ARGV[2])
local legacy_len = redis.call('LLEN', legacy_key)
if legacy_len == 0 then
  return redis.call('LRANGE', new_key, start, stop)
end
local new_len = redis.call('LLEN', new_key)
if new_len == 0 then
  return redis.call('LRANGE', legacy_key, start, stop)
end
local total = legacy_len + new_len
if start < 0 then start = total + start end
if stop < 0 then stop = total + stop end
if start < 0 then start = 0 end
if stop >= total then stop = total - 1 end
local out = {}
if start > stop then
  return out
end
if start < legacy_len then
  local part = redis.call('LRANGE', legacy_key, start, math.min(stop, legacy_len - 1))
  for i = 1, #part do out[#out + 1] = part[i] end
end
if stop >= legacy_len then
  local part = redis.call('LRANGE', new_key, math.max(start - legacy_len, 0), stop - legacy_len)
  for i = 1, #part do out[#out + 1] = part[i] end
end
return out
";

/// The length of the list [`READ_TRACE_RANGE`] reads: `LLEN` of the
/// `agent_traces:` key (`KEYS[1]`) plus that of the legacy `cognee:trace:`
/// key (`KEYS[2]`), in one atomic read (a missing key counts 0).
const COUNT_TRACE_STEPS: &str = r"
return redis.call('LLEN', KEYS[1]) + redis.call('LLEN', KEYS[2])
";

/// Python's `RedisAdapter._session_context_key`.
fn session_context_key(user_id: Option<&str>, session_id: &str) -> Result<String, SessionError> {
    let uid = key_user(user_id)?;
    Ok(format!("session_context:{uid}:{session_id}"))
}

fn parse_context_row(raw: &str) -> Result<SessionContextRow, SessionError> {
    serde_json::from_str(raw)
        .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))
}

/// Apply a `SessionQAUpdate` to a `RedisQAEntry` in place.
fn apply_update_to_redis_entry(entry: &mut RedisQAEntry, updates: &SessionQAUpdate) {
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

fn map_err(e: redis::RedisError) -> SessionError {
    SessionError::StoreError(format!("redis error: {e}"))
}

// ---------------------------------------------------------------------------
// trait impl
// ---------------------------------------------------------------------------

#[async_trait]
impl SessionStore for RedisSessionStore {
    async fn create_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        question: &str,
        answer: &str,
        context: Option<&str>,
    ) -> Result<String, SessionError> {
        let qa_id = Uuid::new_v4().to_string();
        let entry = build_entry(&qa_id, question, answer, context);
        let json = serde_json::to_string(&entry)
            .map_err(|e| SessionError::StoreError(format!("json error: {e}")))?;

        let key = session_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        conn.rpush::<_, _, ()>(&key, &json).await.map_err(map_err)?;
        self.apply_session_ttl(&mut conn, &key).await?;

        Ok(qa_id)
    }

    async fn get_latest_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        last_n: usize,
    ) -> Result<Vec<SessionQAEntry>, SessionError> {
        // LRANGE -0 -1 is the whole list.
        if last_n == 0 {
            return Ok(Vec::new());
        }
        let key = session_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        let raw: Vec<String> = conn
            .lrange(&key, -(last_n as isize), -1)
            .await
            .map_err(map_err)?;

        raw.iter()
            .map(|s| {
                let e: RedisQAEntry = serde_json::from_str(s)
                    .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))?;
                Ok(redis_entry_to_domain(&e, session_id))
            })
            .collect()
    }

    async fn get_all_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionQAEntry>, SessionError> {
        let key = session_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        let raw: Vec<String> = conn.lrange(&key, 0, -1).await.map_err(map_err)?;

        raw.iter()
            .map(|s| {
                let e: RedisQAEntry = serde_json::from_str(s)
                    .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))?;
                Ok(redis_entry_to_domain(&e, session_id))
            })
            .collect()
    }

    async fn delete_session(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<bool, SessionError> {
        // The trace and session-context lists go with the session and count
        // toward "existed", as in Python's `delete_session`
        // (topoteretes/cognee@351fc3274
        // `cognee/infrastructure/databases/cache/redis/RedisAdapter.py:488-509`).
        // A not-yet-migrated legacy `cognee:trace:` list goes too.
        let uid = key_user(user_id)?;
        let keys = [
            session_key(user_id, session_id)?,
            trace_key(uid, session_id)?,
            legacy_trace_key(uid, session_id)?,
            session_context_key(user_id, session_id)?,
        ];
        let mut conn = self.conn.clone();
        let deleted: i64 = conn.del(&keys).await.map_err(map_err)?;
        // A legacy graph-context snapshot goes too, best-effort; it does not
        // count toward "existed".
        let legacy = legacy_graph_context_key(user_id, session_id)?;
        if let Err(e) = conn.del::<_, ()>(&legacy).await {
            tracing::debug!(error = %e, "deleting the legacy graph-context key failed");
        }
        Ok(deleted > 0)
    }

    async fn delete_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
    ) -> Result<bool, SessionError> {
        let key = session_key(user_id, session_id)?;
        let mut conn = self.conn.clone();

        // Load all entries, remove the target, rewrite — same approach as Python.
        let raw: Vec<String> = conn.lrange(&key, 0, -1).await.map_err(map_err)?;

        let mut found = false;
        let mut kept = Vec::with_capacity(raw.len());
        for s in &raw {
            let e: RedisQAEntry = serde_json::from_str(s)
                .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))?;
            if qa_entry_uuid(&e.qa_id) == qa_entry_uuid(qa_id) {
                found = true;
            } else {
                kept.push(s.clone());
            }
        }

        if !found {
            return Ok(false);
        }

        conn.del::<_, ()>(&key).await.map_err(map_err)?;
        for entry_json in &kept {
            conn.rpush::<_, _, ()>(&key, entry_json)
                .await
                .map_err(map_err)?;
        }
        if !kept.is_empty() {
            self.apply_session_ttl(&mut conn, &key).await?;
        }

        Ok(true)
    }

    /// Python's `prune`: FLUSHDB (topoteretes/cognee@351fc3274
    /// `cognee/infrastructure/databases/cache/redis/RedisAdapter.py:771-776`,
    /// "prune means deleting the whole cache"). It empties the whole Redis
    /// database the store is connected to: cognee's session, trace and
    /// context keys and every other key in it alike, exactly as Python does.
    /// A store built from `session.redis.*` (like Python's `RedisAdapter`)
    /// is always on database 0, as there is no database-index setting; only
    /// [`Self::new`] with a `redis://host/N` URL or [`Self::from_connection`]
    /// selects another one. Do not share that database with data that must
    /// survive a prune.
    async fn prune(&self) -> Result<(), SessionError> {
        let mut conn = self.conn.clone();
        redis::cmd("FLUSHDB")
            .query_async::<()>(&mut conn)
            .await
            .map_err(map_err)
    }

    async fn update_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
        updates: SessionQAUpdate,
    ) -> Result<bool, SessionError> {
        let key = session_key(user_id, session_id)?;
        let mut conn = self.conn.clone();

        // Load all entries, find and update the target, rewrite the list.
        let raw: Vec<String> = conn.lrange(&key, 0, -1).await.map_err(map_err)?;

        let mut found = false;
        let mut new_entries = Vec::with_capacity(raw.len());

        for s in &raw {
            let mut entry: RedisQAEntry = serde_json::from_str(s)
                .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))?;

            if qa_entry_uuid(&entry.qa_id) == qa_entry_uuid(qa_id) {
                apply_update_to_redis_entry(&mut entry, &updates);
                found = true;
            }

            let json = serde_json::to_string(&entry)
                .map_err(|e| SessionError::StoreError(format!("json error: {e}")))?;
            new_entries.push(json);
        }

        if !found {
            return Ok(false);
        }

        // Rewrite the list atomically
        conn.del::<_, ()>(&key).await.map_err(map_err)?;
        for entry_json in &new_entries {
            conn.rpush::<_, _, ()>(&key, entry_json)
                .await
                .map_err(map_err)?;
        }
        self.apply_session_ttl(&mut conn, &key).await?;

        Ok(true)
    }

    async fn save_trace_step(
        &self,
        user_id: &str,
        session_id: &str,
        step: SessionTraceStep,
    ) -> Result<String, SessionError> {
        let trace_id = step.trace_id.clone();
        let json = serde_json::to_string(&step)
            .map_err(|e| SessionError::StoreError(format!("json error: {e}")))?;

        // Python uses RPUSH (NOT LPUSH) so LRANGE 0 -1 returns oldest-first.
        let mut conn = self.conn.clone();
        redis::Script::new(SAVE_TRACE_STEP)
            .key(trace_key(user_id, session_id)?)
            .key(legacy_trace_key(user_id, session_id)?)
            .arg(&json)
            .arg(i64::try_from(self.session_ttl_seconds).unwrap_or(i64::MAX))
            .invoke_async::<()>(&mut conn)
            .await
            .map_err(map_err)?;

        Ok(trace_id)
    }

    async fn read_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        let raw = self.trace_range(user_id, session_id, 0).await?;

        raw.iter()
            .map(|s| {
                serde_json::from_str::<SessionTraceStep>(s)
                    .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))
            })
            .collect()
    }

    async fn count_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<usize, SessionError> {
        let mut conn = self.conn.clone();
        redis::Script::new(COUNT_TRACE_STEPS)
            .key(trace_key(user_id, session_id)?)
            .key(legacy_trace_key(user_id, session_id)?)
            .invoke_async(&mut conn)
            .await
            .map_err(map_err)
    }

    async fn read_last_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
        n: usize,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let start = -isize::try_from(n).unwrap_or(isize::MAX);
        let raw = self.trace_range(user_id, session_id, start).await?;
        raw.iter()
            .map(|s| {
                serde_json::from_str::<SessionTraceStep>(s)
                    .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))
            })
            .collect()
    }

    async fn create_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry: SessionContextRow,
    ) -> Result<(), SessionError> {
        let json = serde_json::to_string(&entry)
            .map_err(|e| SessionError::StoreError(format!("json error: {e}")))?;
        let key = session_context_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        conn.rpush::<_, _, ()>(&key, &json).await.map_err(map_err)?;
        self.apply_session_ttl(&mut conn, &key).await
    }

    async fn get_session_context_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionContextRow>, SessionError> {
        let key = session_context_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        let raw: Vec<String> = conn.lrange(&key, 0, -1).await.map_err(map_err)?;
        raw.iter().map(|s| parse_context_row(s)).collect()
    }

    async fn update_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry_id: &str,
        merge: SessionContextRow,
    ) -> Result<bool, SessionError> {
        let key = session_context_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        let raw: Vec<String> = conn.lrange(&key, 0, -1).await.map_err(map_err)?;
        for (index, s) in raw.iter().enumerate() {
            let mut row = parse_context_row(s)?;
            if row.get("id").and_then(serde_json::Value::as_str) != Some(entry_id) {
                continue;
            }
            row.extend(merge);
            let json = serde_json::to_string(&row)
                .map_err(|e| SessionError::StoreError(format!("json error: {e}")))?;
            // Overwrite in place (Python's `_write_entry_at`, an LSET).
            let index = isize::try_from(index)
                .map_err(|e| SessionError::StoreError(format!("list index overflow: {e}")))?;
            conn.lset::<_, _, ()>(&key, index, &json)
                .await
                .map_err(map_err)?;
            self.apply_session_ttl(&mut conn, &key).await?;
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::{RedisQAEntry, connection_info, redis_entry_to_domain};

    /// A `:` in the user id would let user `a:b` + session `c` share a key
    /// with user `a` + session `b:c`, so every key builder refuses it; an
    /// ordinary user keeps Python's key bytes, and the session id may hold
    /// `:` (SDK-1999).
    #[test]
    fn key_builders_refuse_a_colon_in_the_user_id() {
        use super::{
            legacy_graph_context_key, legacy_trace_key, session_context_key, session_key, trace_key,
        };
        use crate::error::SessionError;

        let invalid =
            |r: Result<String, SessionError>| matches!(r, Err(SessionError::InvalidParameter(_)));
        assert!(invalid(session_key(Some("a:b"), "c")));
        assert!(invalid(session_context_key(Some("a:b"), "c")));
        assert!(invalid(legacy_graph_context_key(Some("a:b"), "c")));
        assert!(invalid(trace_key("a:b", "c")));

        let user = "0b0c3d7e-8f1a-4b2c-9d3e-4f5a6b7c8d9e";
        assert_eq!(
            session_key(Some(user), "b:c").unwrap(),
            format!("agent_sessions:{user}:b:c")
        );
        assert_eq!(
            session_context_key(Some(user), "s").unwrap(),
            format!("session_context:{user}:s")
        );
        assert_eq!(
            legacy_graph_context_key(None, "s").unwrap(),
            "graph_knowledge:default:s"
        );
        assert_eq!(
            trace_key(user, "s").unwrap(),
            format!("agent_traces:{user}:s")
        );
        assert!(invalid(legacy_trace_key("a:b", "c")));
        assert_eq!(
            legacy_trace_key(user, "s").unwrap(),
            format!("cognee:trace:{user}:s")
        );
    }

    fn entry_with(metadata: serde_json::Value) -> RedisQAEntry {
        serde_json::from_value(serde_json::json!({
            "time": "2024-01-01T00:00:00Z",
            "question": "q",
            "context": "",
            "answer": "a",
            "qa_id": "q1",
            "memify_metadata": metadata,
        }))
        .expect("entry deserializes")
    }

    /// A Python-shaped `memify_metadata` (lists, ints) decodes with every key
    /// intact; it used to be dropped whole because only bools were accepted.
    #[test]
    fn python_shaped_memify_metadata_decodes_with_all_keys() {
        let e = entry_with(serde_json::json!({
            "feedback_weights_applied": true,
            "feedback_weights_applied_node_ids": ["a"],
            "feedback_weights_attempts": 2,
        }));
        let m = redis_entry_to_domain(&e, "s")
            .memify_metadata
            .expect("metadata decodes");
        assert_eq!(m.len(), 3);
        assert_eq!(m["feedback_weights_applied"], serde_json::json!(true));
        assert_eq!(
            m["feedback_weights_applied_node_ids"],
            serde_json::json!(["a"])
        );
        assert_eq!(m["feedback_weights_attempts"], serde_json::json!(2));
    }

    /// A stored non-object value still decodes as `None`.
    #[test]
    fn non_object_memify_metadata_decodes_as_none() {
        let e = entry_with(serde_json::json!("oops"));
        assert!(redis_entry_to_domain(&e, "s").memify_metadata.is_none());
    }

    #[test]
    fn credentials_with_url_reserved_characters_are_passed_verbatim() {
        let info = connection_info("localhost", 6379, "us@er", "p@ss/w#rd%2F");
        match &info.addr {
            redis::ConnectionAddr::Tcp(host, port) => {
                assert_eq!(host, "localhost");
                assert_eq!(*port, 6379);
            }
            other => panic!("expected a TCP address, got {other:?}"),
        }
        assert_eq!(info.redis.username.as_deref(), Some("us@er"));
        assert_eq!(info.redis.password.as_deref(), Some("p@ss/w#rd%2F"));
        assert_eq!(info.redis.db, 0);
    }

    #[test]
    fn an_ipv6_host_needs_no_brackets() {
        let info = connection_info("::1", 6380, "", "");
        match &info.addr {
            redis::ConnectionAddr::Tcp(host, port) => {
                assert_eq!(host, "::1");
                assert_eq!(*port, 6380);
            }
            other => panic!("expected a TCP address, got {other:?}"),
        }
    }

    /// `with_session_ttl_seconds` arms an expiry on every key a write
    /// touches; without it nothing expires. Needs a Redis server:
    /// `REDIS_TEST_URL=redis://127.0.0.1:6379`; skipped when unset. CI runs
    /// it in the `redis-session` lane.
    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "tests drive configuration through the process env"
    )]
    async fn session_ttl_expires_every_written_key() {
        use redis::AsyncCommands;

        use super::{RedisSessionStore, session_key, trace_key};
        use crate::session_store::SessionStore;
        use crate::types::SessionTraceStep;

        let Some(url) = std::env::var("REDIS_TEST_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            // The `REDIS_TEST_URL not set … skipping` shape is what the CI
            // lane's `assert_pg_suite_ran.sh` guard fails on.
            eprintln!("REDIS_TEST_URL not set — skipping session_ttl_expires_every_written_key");
            return;
        };
        let session = format!("ttl-{}", uuid::Uuid::new_v4());
        let user = "ttl-user";

        let store = RedisSessionStore::new(&url)
            .await
            .unwrap()
            .with_session_ttl_seconds(120);
        store
            .create_qa_entry(&session, Some(user), "q", "a", None)
            .await
            .unwrap();
        store
            .save_trace_step(
                user,
                &session,
                SessionTraceStep {
                    trace_id: "t1".to_string(),
                    origin_function: "f".to_string(),
                    status: "success".to_string(),
                    memory_query: String::new(),
                    memory_context: String::new(),
                    method_params: serde_json::json!({}),
                    method_return_value: None,
                    error_message: String::new(),
                    session_feedback: String::new(),
                },
            )
            .await
            .unwrap();

        let mut conn = redis::Client::open(url.as_str())
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap();
        for key in [
            session_key(Some(user), &session).unwrap(),
            trace_key(user, &session).unwrap(),
        ] {
            let ttl: i64 = conn.ttl(&key).await.unwrap();
            assert!((1..=120).contains(&ttl), "{key}: ttl {ttl}");
            let _: () = conn.del(&key).await.unwrap();
        }

        // Without a TTL the key never expires (`TTL` is -1).
        let plain = RedisSessionStore::new(&url).await.unwrap();
        plain
            .create_qa_entry(&session, Some(user), "q", "a", None)
            .await
            .unwrap();
        let key = session_key(Some(user), &session).unwrap();
        let ttl: i64 = conn.ttl(&key).await.unwrap();
        assert_eq!(ttl, -1);
        let _: () = conn.del(&key).await.unwrap();
    }

    /// Session-context rows: append, ordered read, in-place merge, TTL on
    /// the `session_context:` key and removal with the session. Needs a
    /// Redis server (`REDIS_TEST_URL`); skipped when unset.
    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "tests drive configuration through the process env"
    )]
    async fn session_context_rows_round_trip() {
        use redis::AsyncCommands;

        use super::{RedisSessionStore, session_context_key};
        use crate::context_entry::SessionContextRow;
        use crate::session_store::SessionStore;

        let Some(url) = std::env::var("REDIS_TEST_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            eprintln!("REDIS_TEST_URL not set — skipping session_context_rows_round_trip");
            return;
        };
        let session = format!("ctx-{}", uuid::Uuid::new_v4());
        let user = Some("ctx-user");
        let row =
            |v: serde_json::Value| -> SessionContextRow { serde_json::from_value(v).unwrap() };

        let store = RedisSessionStore::new(&url)
            .await
            .unwrap()
            .with_session_ttl_seconds(120);
        store
            .create_session_context_entry(
                &session,
                user,
                row(serde_json::json!({"id": "a", "kind": "context", "n": 1})),
            )
            .await
            .unwrap();
        store
            .create_session_context_entry(
                &session,
                user,
                row(serde_json::json!({"id": "b", "kind": "wm_state"})),
            )
            .await
            .unwrap();
        assert!(
            store
                .update_session_context_entry(
                    &session,
                    user,
                    "b",
                    row(serde_json::json!({"done": 5}))
                )
                .await
                .unwrap()
        );
        assert!(
            !store
                .update_session_context_entry(&session, user, "zzz", SessionContextRow::new())
                .await
                .unwrap()
        );
        let rows = store
            .get_session_context_entries(&session, user)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], serde_json::json!("a"));
        assert_eq!(rows[1]["done"], serde_json::json!(5));
        assert_eq!(rows[1]["kind"], serde_json::json!("wm_state"));

        let mut conn = redis::Client::open(url.as_str())
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap();
        let ttl: i64 = conn
            .ttl(session_context_key(user, &session).unwrap())
            .await
            .unwrap();
        assert!((1..=120).contains(&ttl), "ttl {ttl}");

        assert!(store.delete_session(&session, user).await.unwrap());
        assert!(
            store
                .get_session_context_entries(&session, user)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Mixed-type `memify_metadata` values (list, int, string, bool) round
    /// trip through Redis, and a later write overwrites only the keys it
    /// sends. Needs a Redis server (`REDIS_TEST_URL`); skipped when unset.
    /// CI runs it in the `redis-session` lane.
    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "tests drive configuration through the process env"
    )]
    async fn redis_memify_metadata_round_trips_and_merges() {
        use std::collections::HashMap;

        use super::RedisSessionStore;
        use crate::session_store::{SessionQAUpdate, SessionStore};

        let Some(url) = std::env::var("REDIS_TEST_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            eprintln!(
                "REDIS_TEST_URL not set — skipping redis_memify_metadata_round_trips_and_merges"
            );
            return;
        };
        let session = format!("memify-{}", uuid::Uuid::new_v4());
        let user = Some("memify-user");

        let store = RedisSessionStore::new(&url)
            .await
            .unwrap()
            .with_session_ttl_seconds(120);
        let qa_id = store
            .create_qa_entry(&session, user, "q", "a", None)
            .await
            .unwrap();
        let first = HashMap::from([
            ("list".to_string(), serde_json::json!(["a", "b"])),
            ("int".to_string(), serde_json::json!(3)),
            ("str".to_string(), serde_json::json!("s")),
            ("flag".to_string(), serde_json::json!(true)),
        ]);
        assert!(
            store
                .update_qa_entry(
                    &session,
                    user,
                    &qa_id,
                    SessionQAUpdate {
                        memify_metadata: Some(Some(first)),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
        );

        // Round trip: every key and value type survives the store.
        let entries = store.get_all_qa_entries(&session, user).await.unwrap();
        let m = entries[0].memify_metadata.as_ref().expect("metadata");
        assert_eq!(m.len(), 4);
        assert_eq!(m["list"], serde_json::json!(["a", "b"]));
        assert_eq!(m["int"], serde_json::json!(3));
        assert_eq!(m["str"], serde_json::json!("s"));
        assert_eq!(m["flag"], serde_json::json!(true));

        // Merge: a partial write overwrites its key and keeps the others.
        assert!(
            store
                .update_qa_entry(
                    &session,
                    user,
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
                .unwrap()
        );
        let entries = store.get_all_qa_entries(&session, user).await.unwrap();
        let m = entries[0].memify_metadata.as_ref().expect("metadata");
        assert_eq!(m.len(), 4);
        assert_eq!(m["list"], serde_json::json!(["a", "b"]));
        assert_eq!(m["int"], serde_json::json!(4));
        assert_eq!(m["str"], serde_json::json!("s"));
        assert_eq!(m["flag"], serde_json::json!(true));

        assert!(store.delete_session(&session, user).await.unwrap());
    }

    #[test]
    fn empty_credentials_mean_none() {
        let info = connection_info("h", 1, "", "");
        assert_eq!(info.redis.username, None);
        assert_eq!(info.redis.password, None);
        let info = connection_info("h", 1, "", "secret");
        assert_eq!(info.redis.username, None);
        assert_eq!(info.redis.password.as_deref(), Some("secret"));
    }

    /// SDK-1048: the trace count (`LLEN`) and the newest-n read
    /// (`LRANGE -n -1`) behind the trace-write extraction check. Needs a Redis
    /// server (`REDIS_TEST_URL`); skipped when unset.
    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "tests drive configuration through the process env"
    )]
    async fn redis_trace_steps_are_counted_and_read_from_the_tail() {
        use super::RedisSessionStore;
        use crate::session_store::SessionStore;
        use crate::types::SessionTraceStep;

        let Some(url) = std::env::var("REDIS_TEST_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            eprintln!(
                "REDIS_TEST_URL not set — skipping redis_trace_steps_are_counted_and_read_from_the_tail"
            );
            return;
        };
        let session = format!("trace-{}", uuid::Uuid::new_v4());
        let store = RedisSessionStore::new(&url)
            .await
            .unwrap()
            .with_session_ttl_seconds(120);
        assert_eq!(store.count_trace_steps("u", &session).await.unwrap(), 0);
        for i in 0..4 {
            store
                .save_trace_step(
                    "u",
                    &session,
                    SessionTraceStep {
                        trace_id: format!("t{i}"),
                        origin_function: "fn".to_string(),
                        status: "success".to_string(),
                        memory_query: String::new(),
                        memory_context: String::new(),
                        method_params: serde_json::json!({}),
                        method_return_value: None,
                        error_message: String::new(),
                        session_feedback: String::new(),
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(store.count_trace_steps("u", &session).await.unwrap(), 4);
        let tail: Vec<String> = store
            .read_last_trace_steps("u", &session, 2)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.trace_id)
            .collect();
        assert_eq!(tail, vec!["t2", "t3"]);
        assert_eq!(
            store
                .read_last_trace_steps("u", &session, 9)
                .await
                .unwrap()
                .len(),
            4
        );
        assert!(
            store
                .read_last_trace_steps("u", &session, 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// The `REDIS_TEST_URL` server, or `None` (the caller prints the skip
    /// line the CI guard matches).
    #[allow(
        clippy::disallowed_methods,
        reason = "tests drive configuration through the process env"
    )]
    fn redis_test_url() -> Option<String> {
        std::env::var("REDIS_TEST_URL")
            .ok()
            .filter(|u| !u.is_empty())
    }

    fn step(trace_id: &str) -> crate::types::SessionTraceStep {
        crate::types::SessionTraceStep {
            trace_id: trace_id.to_string(),
            origin_function: "fn".to_string(),
            status: "success".to_string(),
            memory_query: String::new(),
            memory_context: String::new(),
            method_params: serde_json::json!({}),
            method_return_value: None,
            error_message: String::new(),
            session_feedback: String::new(),
        }
    }

    /// A trace step as Python's `append_agent_trace_step` writes it.
    fn python_step_json(trace_id: &str) -> String {
        serde_json::json!({
            "trace_id": trace_id,
            "origin_function": "py_fn",
            "status": "success",
            "memory_query": "",
            "memory_context": "",
            "method_params": {},
            "method_return_value": null,
            "error_message": "",
            "session_feedback": "",
            "time": "2026-01-01T00:00:00+00:00",
        })
        .to_string()
    }

    async fn raw_conn(url: &str) -> redis::aio::MultiplexedConnection {
        redis::Client::open(url)
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap()
    }

    /// SDK-2002: `delete_session` erases the trace list under Python's
    /// `agent_traces:` key and a legacy `cognee:trace:` one, and a session
    /// holding only traces existed (Python's `delete_session` counts the
    /// trace key). Needs `REDIS_TEST_URL`; skipped when unset.
    #[tokio::test]
    async fn redis_delete_session_erases_trace_keys() {
        use redis::AsyncCommands;

        use super::{RedisSessionStore, legacy_trace_key, trace_key};
        use crate::session_store::SessionStore;

        let Some(url) = redis_test_url() else {
            eprintln!("REDIS_TEST_URL not set — skipping redis_delete_session_erases_trace_keys");
            return;
        };
        let store = RedisSessionStore::new(&url).await.unwrap();
        let mut conn = raw_conn(&url).await;
        let user = "erase-user";

        let session = format!("erase-{}", uuid::Uuid::new_v4());
        store
            .save_trace_step(user, &session, step("t1"))
            .await
            .unwrap();
        assert!(store.delete_session(&session, Some(user)).await.unwrap());
        let new_key = trace_key(user, &session).unwrap();
        assert!(!conn.exists::<_, bool>(&new_key).await.unwrap());
        assert!(
            store
                .read_trace_steps(user, &session)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!store.delete_session(&session, Some(user)).await.unwrap());

        // A not-yet-migrated legacy list goes too, and counts.
        let legacy = format!("erase-legacy-{}", uuid::Uuid::new_v4());
        let legacy_key = legacy_trace_key(user, &legacy).unwrap();
        let _: () = conn
            .rpush(&legacy_key, python_step_json("old"))
            .await
            .unwrap();
        assert!(store.delete_session(&legacy, Some(user)).await.unwrap());
        assert!(!conn.exists::<_, bool>(&legacy_key).await.unwrap());

        // `None` is the `default` user.
        let anon = format!("erase-anon-{}", uuid::Uuid::new_v4());
        store
            .save_trace_step("default", &anon, step("t2"))
            .await
            .unwrap();
        assert!(store.delete_session(&anon, None).await.unwrap());
        assert!(
            !conn
                .exists::<_, bool>(trace_key("default", &anon).unwrap())
                .await
                .unwrap()
        );
    }

    /// SDK-2002: traces live under Python's `agent_traces:{user}:{session}`,
    /// so a step Python wrote is read back. A legacy `cognee:trace:` list is
    /// read while the new key is missing, and the next write moves it into
    /// the new key (older steps first, TTL armed). Needs `REDIS_TEST_URL`;
    /// skipped when unset.
    #[tokio::test]
    async fn redis_traces_use_the_python_key_and_migrate_legacy_lists() {
        use redis::AsyncCommands;

        use super::{RedisSessionStore, legacy_trace_key, trace_key};
        use crate::session_store::SessionStore;

        let Some(url) = redis_test_url() else {
            eprintln!(
                "REDIS_TEST_URL not set — skipping redis_traces_use_the_python_key_and_migrate_legacy_lists"
            );
            return;
        };
        let store = RedisSessionStore::new(&url)
            .await
            .unwrap()
            .with_session_ttl_seconds(120);
        let mut conn = raw_conn(&url).await;
        let user = "mig-user";
        let ids = |steps: Vec<crate::types::SessionTraceStep>| -> Vec<String> {
            steps.into_iter().map(|t| t.trace_id).collect()
        };

        // A write lands on the Python key only.
        let s = format!("mig-{}", uuid::Uuid::new_v4());
        store.save_trace_step(user, &s, step("t1")).await.unwrap();
        assert!(
            conn.exists::<_, bool>(format!("agent_traces:{user}:{s}"))
                .await
                .unwrap()
        );
        assert!(
            !conn
                .exists::<_, bool>(format!("cognee:trace:{user}:{s}"))
                .await
                .unwrap()
        );

        // A step Python wrote is read back.
        let _: () = conn
            .rpush(trace_key(user, &s).unwrap(), python_step_json("py"))
            .await
            .unwrap();
        assert_eq!(
            ids(store.read_trace_steps(user, &s).await.unwrap()),
            ["t1", "py"]
        );

        // A legacy list is read while the new key is missing …
        let l = format!("mig-legacy-{}", uuid::Uuid::new_v4());
        let (new_key, legacy_key) = (
            trace_key(user, &l).unwrap(),
            legacy_trace_key(user, &l).unwrap(),
        );
        let _: () = conn
            .rpush(&legacy_key, python_step_json("old"))
            .await
            .unwrap();
        assert_eq!(
            ids(store.read_trace_steps(user, &l).await.unwrap()),
            ["old"]
        );
        assert_eq!(store.count_trace_steps(user, &l).await.unwrap(), 1);
        assert_eq!(
            ids(store.read_last_trace_steps(user, &l, 5).await.unwrap()),
            ["old"]
        );
        // … and the next write moves it into the new key.
        store.save_trace_step(user, &l, step("new")).await.unwrap();
        assert!(!conn.exists::<_, bool>(&legacy_key).await.unwrap());
        assert_eq!(
            ids(store.read_trace_steps(user, &l).await.unwrap()),
            ["old", "new"]
        );
        assert_eq!(store.count_trace_steps(user, &l).await.unwrap(), 2);
        let ttl: i64 = conn.ttl(&new_key).await.unwrap();
        assert!((1..=120).contains(&ttl), "ttl {ttl}");

        // Both keys present: the legacy (older) steps go in front.
        let b = format!("mig-both-{}", uuid::Uuid::new_v4());
        let (new_key, legacy_key) = (
            trace_key(user, &b).unwrap(),
            legacy_trace_key(user, &b).unwrap(),
        );
        for id in ["old1", "old2"] {
            let _: () = conn.rpush(&legacy_key, python_step_json(id)).await.unwrap();
        }
        let _: () = conn.rpush(&new_key, python_step_json("py")).await.unwrap();
        store.save_trace_step(user, &b, step("new")).await.unwrap();
        assert!(!conn.exists::<_, bool>(&legacy_key).await.unwrap());
        assert_eq!(
            ids(store.read_trace_steps(user, &b).await.unwrap()),
            ["old1", "old2", "py", "new"]
        );

        for session in [&s, &l, &b] {
            assert!(store.delete_session(session, Some(user)).await.unwrap());
        }
    }

    /// SDK-2002: while both trace keys exist (Python appended to
    /// `agent_traces:` after a pre-upgrade Rust wrote `cognee:trace:`), reads
    /// and counts see the legacy steps followed by the new ones, the order
    /// the next write merges them in, so no position shifts across that
    /// write. Needs `REDIS_TEST_URL`; skipped when unset.
    #[tokio::test]
    async fn redis_trace_reads_join_legacy_and_python_lists_before_migration() {
        use redis::AsyncCommands;

        use super::{RedisSessionStore, legacy_trace_key, trace_key};
        use crate::session_store::SessionStore;

        let Some(url) = redis_test_url() else {
            eprintln!(
                "REDIS_TEST_URL not set — skipping redis_trace_reads_join_legacy_and_python_lists_before_migration"
            );
            return;
        };
        let store = RedisSessionStore::new(&url).await.unwrap();
        let mut conn = raw_conn(&url).await;
        let user = "join-user";
        let ids = |steps: Vec<crate::types::SessionTraceStep>| -> Vec<String> {
            steps.into_iter().map(|t| t.trace_id).collect()
        };

        let s = format!("join-{}", uuid::Uuid::new_v4());
        let (new_key, legacy_key) = (
            trace_key(user, &s).unwrap(),
            legacy_trace_key(user, &s).unwrap(),
        );
        for id in ["old1", "old2"] {
            let _: () = conn.rpush(&legacy_key, python_step_json(id)).await.unwrap();
        }
        for id in ["py1", "py2"] {
            let _: () = conn.rpush(&new_key, python_step_json(id)).await.unwrap();
        }

        assert_eq!(store.count_trace_steps(user, &s).await.unwrap(), 4);
        assert_eq!(
            ids(store.read_trace_steps(user, &s).await.unwrap()),
            ["old1", "old2", "py1", "py2"]
        );
        // Tail reads that end in the new list, straddle both, and overrun.
        assert_eq!(
            ids(store.read_last_trace_steps(user, &s, 1).await.unwrap()),
            ["py2"]
        );
        assert_eq!(
            ids(store.read_last_trace_steps(user, &s, 3).await.unwrap()),
            ["old2", "py1", "py2"]
        );
        assert_eq!(
            ids(store.read_last_trace_steps(user, &s, 9).await.unwrap()),
            ["old1", "old2", "py1", "py2"]
        );
        // The reads leave the legacy key in place.
        assert!(conn.exists::<_, bool>(&legacy_key).await.unwrap());

        // The next write migrates; the earlier positions hold.
        store.save_trace_step(user, &s, step("new")).await.unwrap();
        assert!(!conn.exists::<_, bool>(&legacy_key).await.unwrap());
        assert_eq!(store.count_trace_steps(user, &s).await.unwrap(), 5);
        assert_eq!(
            ids(store.read_trace_steps(user, &s).await.unwrap()),
            ["old1", "old2", "py1", "py2", "new"]
        );

        // A Python-only session is a plain read.
        let p = format!("join-py-{}", uuid::Uuid::new_v4());
        let _: () = conn
            .rpush(trace_key(user, &p).unwrap(), python_step_json("only"))
            .await
            .unwrap();
        assert_eq!(store.count_trace_steps(user, &p).await.unwrap(), 1);
        assert_eq!(
            ids(store.read_last_trace_steps(user, &p, 2).await.unwrap()),
            ["only"]
        );

        for session in [&s, &p] {
            assert!(store.delete_session(session, Some(user)).await.unwrap());
        }
    }

    /// SDK-2002: `prune` is Python's FLUSHDB, so trace lists under either
    /// prefix (and every other key in the database) are gone. Runs on a
    /// database index of its own so it cannot wipe keys the other Redis
    /// tests are using. Needs `REDIS_TEST_URL`; skipped when unset.
    #[tokio::test]
    async fn redis_prune_flushes_traces_with_the_database() {
        use redis::AsyncCommands;

        use super::RedisSessionStore;
        use crate::session_store::SessionStore;

        let Some(url) = redis_test_url() else {
            eprintln!(
                "REDIS_TEST_URL not set — skipping redis_prune_flushes_traces_with_the_database"
            );
            return;
        };
        let mut info = redis::Client::open(url.as_str())
            .unwrap()
            .get_connection_info()
            .clone();
        info.redis.db = if info.redis.db == 15 { 14 } else { 15 };
        let mut conn = redis::Client::open(info)
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap();
        let store = RedisSessionStore::from_connection(conn.clone());

        store.save_trace_step("u", "s", step("t")).await.unwrap();
        let _: () = conn
            .rpush("cognee:trace:u2:s2", python_step_json("old"))
            .await
            .unwrap();
        let _: () = conn
            .rpush("agent_traces:u3:s3", python_step_json("py"))
            .await
            .unwrap();
        store.prune().await.unwrap();
        let left: Vec<String> = redis::cmd("KEYS")
            .arg("*")
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(left.is_empty(), "keys left after prune: {left:?}");
    }
}
