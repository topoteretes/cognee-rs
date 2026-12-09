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
/// `b:c`. The session id may hold `:`, as the last segment. The Q&A and
/// session-context key bytes are Python's (topoteretes/cognee@351fc3274
/// `cognee/infrastructure/databases/cache/redis/RedisAdapter.py:98-111`);
/// the trace keys are the exception: they are still `cognee:trace:…` here,
/// where Python writes `agent_traces:…` (same file, lines 103-106). The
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

fn trace_key(user_id: &str, session_id: &str) -> Result<String, SessionError> {
    let uid = key_user(Some(user_id))?;
    Ok(format!("cognee:trace:{uid}:{session_id}"))
}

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
        // The session-context list goes with the session and counts toward
        // "existed", as in Python's `delete_session`.
        let keys = [
            session_key(user_id, session_id)?,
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

    async fn prune(&self) -> Result<(), SessionError> {
        let mut conn = self.conn.clone();
        let pattern = "agent_sessions:*";

        // Use KEYS to find all session keys, then DEL them.
        // KEYS is acceptable here because prune() is an infrequent administrative
        // operation, and session keys are typically few in number.
        let keys: Vec<String> = redis::cmd("KEYS")
            .arg(pattern)
            .query_async(&mut conn)
            .await
            .map_err(map_err)?;

        if !keys.is_empty() {
            conn.del::<_, ()>(&keys).await.map_err(map_err)?;
        }

        // Also delete the session_context:* keys and any legacy
        // graph_knowledge:* snapshot of the removed graph-to-session sync.
        for pattern in ["graph_knowledge:*", "session_context:*"] {
            let keys: Vec<String> = redis::cmd("KEYS")
                .arg(pattern)
                .query_async(&mut conn)
                .await
                .map_err(map_err)?;
            if !keys.is_empty() {
                conn.del::<_, ()>(&keys).await.map_err(map_err)?;
            }
        }

        Ok(())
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
        let key = trace_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        conn.rpush::<_, _, ()>(&key, &json).await.map_err(map_err)?;
        self.apply_session_ttl(&mut conn, &key).await?;

        Ok(trace_id)
    }

    async fn read_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        let key = trace_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        let raw: Vec<String> = conn.lrange(&key, 0, -1).await.map_err(map_err)?;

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
        let key = trace_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        conn.llen(&key).await.map_err(map_err)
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
        let key = trace_key(user_id, session_id)?;
        let mut conn = self.conn.clone();
        let start = -isize::try_from(n).unwrap_or(isize::MAX);
        let raw: Vec<String> = conn.lrange(&key, start, -1).await.map_err(map_err)?;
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
        use super::{legacy_graph_context_key, session_context_key, session_key, trace_key};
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
}
