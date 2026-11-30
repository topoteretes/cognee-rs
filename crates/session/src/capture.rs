//! Idempotent typed capture: `client_event_id` receipts for QA and trace
//! entries (Python's `cognee/infrastructure/session/capture.py` and
//! `cognee/infrastructure/databases/cache/sql/capture.py`, contract in
//! `cognee/infrastructure/session/CAPTURE.md`).
//!
//! A client sends a stable event id with each captured entry. The store
//! scopes it by tenant, user, resolved dataset UUID, session and event id,
//! and commits the normalized payload hash, a stable receipt and the session
//! entry in one transaction. A retry with the same payload gets the stored
//! receipt back without touching session state; different content under the
//! same scoped id is a [`CaptureError::PayloadConflict`].
//!
//! Only stores that can make the receipt and the entry one transaction
//! implement [`CaptureStore`] — the relational store on a database whose
//! [`SessionQaDb::supports_capture`](cognee_database::SessionQaDb) is true.
//! [`SessionStore::capture_store`](crate::SessionStore::capture_store) is
//! `None` on every other store, and
//! [`SessionManager::supports_capture`](crate::SessionManager::supports_capture)
//! is the predicate behind the `capture_idempotency_v1` capability.
//!
//! This module holds the backend-neutral part: the receipt, the error, the
//! normalized payload hash and the stable entry id, byte-compatible with
//! Python's for every payload whose JSON numbers are floats or integers in
//! the i64/u64 range. Two limits, pinned by `number_parity_limits_are_pinned`:
//! serde_json reads `-0` as the float `-0.0` (Python: the int `0`), and an
//! integer beyond 64 bits as the nearest float (Python keeps it exact). Only
//! the trace fields `method_params` / `method_return_value` can carry such
//! numbers, and a client that re-sends the same bytes still hashes the same.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// The `/health` capability a server lists once capture is supported.
pub const CAPTURE_CAPABILITY: &str = "capture_idempotency_v1";

/// Days a receipt is kept after admission before the throttled sweep removes
/// it (Python's `CAPTURE_RECEIPT_RETENTION_DAYS`). Deduplication is not
/// guaranteed beyond this horizon.
pub const CAPTURE_RECEIPT_RETENTION_DAYS: i64 = 90;

/// How long one QA indexing lease lasts: a crashed worker's lease expires
/// after this, and the next retry takes it over.
pub const CAPTURE_INDEX_LEASE: Duration = Duration::from_secs(120);

/// Deadline of one QA indexing attempt.
pub const CAPTURE_INDEX_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a retry waits for another worker's indexing lease before it
/// answers [`CaptureError::IndexingInProgress`] (Python's 65 s loop).
pub const CAPTURE_INDEX_WAIT: Duration = Duration::from_secs(65);

/// Minimum interval between two receipt-retention sweeps of one store
/// (Python's default `cache_purge_interval_seconds`).
pub const CAPTURE_SWEEP_INTERVAL: Duration = Duration::from_secs(900);

/// Deadline of the LLM trace feedback generated before a first admission.
pub const CAPTURE_TRACE_FEEDBACK_TIMEOUT: Duration = Duration::from_secs(60);

/// The stable acceptance receipt returned for a captured event — the whole
/// response body of a capture request. Holds response metadata only, never
/// the captured text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureReceipt {
    /// Always `"session_stored"`.
    pub status: String,
    /// The dataset name recorded at admission.
    pub dataset_name: String,
    /// The resolved dataset UUID (hyphenated).
    pub dataset_id: String,
    /// `[session_id]`.
    pub session_ids: Vec<String>,
    /// `"qa"` or `"trace"`.
    pub entry_type: String,
    /// The stable entry id: the QA id / trace id of the stored entry, and
    /// the QA vector id.
    pub entry_id: String,
    pub client_event_id: String,
    /// SHA-256 of the normalized entry.
    pub payload_hash: String,
}

/// Why a capture failed.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// The scoped event id already belongs to another payload (HTTP 409
    /// `capture_payload_conflict`).
    #[error("client_event_id already belongs to another payload")]
    PayloadConflict,
    /// A retry by dataset name matches receipts of several datasets; the
    /// original `dataset_id` disambiguates (Python raises the conflict error
    /// for it too).
    #[error("Ambiguous dataset name; retry with the original dataset_id")]
    AmbiguousDatasetName,
    /// Another worker holds the indexing lease past the wait deadline;
    /// retryable.
    #[error("Capture indexing is in progress; retry this event ID")]
    IndexingInProgress,
    /// The entry does not validate (e.g. `used_graph_element_ids` shape).
    #[error("invalid capture entry: {0}")]
    InvalidEntry(String),
    /// The entry cannot be hashed (Python's `allow_nan=False`).
    #[error("capture payload cannot be normalized: {0}")]
    Normalize(String),
    /// QA indexing failed or exceeded [`CAPTURE_INDEX_TIMEOUT`]; the
    /// receipt stays unindexed and a retry indexes again.
    #[error("capture indexing failed: {0}")]
    Index(String),
    /// Trace feedback generation exceeded [`CAPTURE_TRACE_FEEDBACK_TIMEOUT`].
    #[error("capture trace feedback timed out")]
    FeedbackTimeout,
    /// The receipt store failed.
    #[error("capture store error: {0}")]
    Store(String),
}

/// A captured QA entry, as the request carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureQa {
    pub question: String,
    pub answer: String,
    pub context: String,
    pub feedback_text: Option<String>,
    pub feedback_score: Option<i32>,
    /// `{"node_ids": [...], "edge_ids": [...]}`, kept raw for the hash.
    pub used_graph_element_ids: Option<serde_json::Value>,
}

/// A captured trace step, as the request carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureTrace {
    pub origin_function: String,
    pub status: String,
    pub method_params: Option<serde_json::Value>,
    pub method_return_value: Option<serde_json::Value>,
    pub memory_query: String,
    pub memory_context: String,
    pub error_message: String,
    pub generate_feedback_with_llm: bool,
}

/// One captured entry. Feedback and skill runs are outside the capture
/// contract.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureEntry {
    Qa(CaptureQa),
    Trace(CaptureTrace),
}

impl CaptureEntry {
    /// `"qa"` or `"trace"`.
    pub fn entry_type(&self) -> &'static str {
        match self {
            CaptureEntry::Qa(_) => "qa",
            CaptureEntry::Trace(_) => "trace",
        }
    }

    /// The entry as Python's `entry.model_dump(mode="json")`, snake_case
    /// keys and every field present. `time`, `prompt_time` and `node_set`
    /// are fields this SDK's entries do not carry: they are always `null`,
    /// so the hash equals Python's for a client that does not send them.
    pub fn normalized(&self) -> serde_json::Value {
        match self {
            CaptureEntry::Qa(qa) => serde_json::json!({
                "type": "qa",
                "question": qa.question,
                "answer": qa.answer,
                "context": qa.context,
                "feedback_text": qa.feedback_text,
                "feedback_score": qa.feedback_score,
                "used_graph_element_ids": qa.used_graph_element_ids,
                "time": null,
                "prompt_time": null,
                "node_set": null,
            }),
            CaptureEntry::Trace(trace) => serde_json::json!({
                "type": "trace",
                "origin_function": trace.origin_function,
                "status": trace.status,
                "method_params": trace.method_params,
                "method_return_value": trace.method_return_value,
                "memory_query": trace.memory_query,
                "memory_context": trace.memory_context,
                "error_message": trace.error_message,
                "generate_feedback_with_llm": trace.generate_feedback_with_llm,
                "time": null,
                "node_set": null,
            }),
        }
    }

    /// [`capture_payload_hash`] of [`Self::normalized`].
    pub fn payload_hash(&self) -> Result<String, CaptureError> {
        capture_payload_hash(&self.normalized())
    }
}

/// SHA-256 (hex) of Python's
/// `json.dumps(entry, sort_keys=True, separators=(",", ":"), allow_nan=False)`.
pub fn capture_payload_hash(entry: &serde_json::Value) -> Result<String, CaptureError> {
    let mut canonical = String::new();
    python_json(entry, ",", ":", &mut canonical)?;
    Ok(hex::encode(Sha256::digest(canonical.as_bytes())))
}

/// The receipt scope as Python builds it: `tenant_id` is `""` without one,
/// every id is a hyphenated lowercase UUID string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureKey {
    pub tenant_id: Option<Uuid>,
    pub user_id: Uuid,
    pub dataset_id: Uuid,
    pub session_id: String,
    pub client_event_id: Uuid,
}

impl CaptureKey {
    /// The stable entry id: Python's
    /// `uuid5(NAMESPACE_URL, json.dumps(scope, sort_keys=True))`.
    pub fn entry_id(&self) -> Result<Uuid, CaptureError> {
        let value = serde_json::json!({
            "tenant_id": tenant_key(self.tenant_id),
            "user_id": self.user_id.to_string(),
            "dataset_id": self.dataset_id.to_string(),
            "session_id": self.session_id,
            "client_event_id": self.client_event_id.to_string(),
        });
        let mut text = String::new();
        python_json(&value, ", ", ": ", &mut text)?;
        Ok(Uuid::new_v5(&Uuid::NAMESPACE_URL, text.as_bytes()))
    }
}

/// The receipt tenant key: the tenant UUID, or `""` for a tenant-less user.
pub fn tenant_key(tenant_id: Option<Uuid>) -> String {
    tenant_id.map(|t| t.to_string()).unwrap_or_default()
}

/// How a retry names the dataset its receipt was admitted under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureDataset {
    /// The original dataset UUID.
    Id(Uuid),
    /// The dataset name recorded at admission (matches after a rename or a
    /// delete).
    Name(String),
}

/// A receipt lookup by the authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureLookup {
    pub tenant_id: Option<Uuid>,
    pub user_id: Uuid,
    pub session_id: String,
    pub client_event_id: Uuid,
    pub dataset: CaptureDataset,
}

/// A receipt found by [`CaptureStore::find_capture`].
#[derive(Debug, Clone, PartialEq)]
pub struct StoredCapture {
    pub receipt: CaptureReceipt,
    /// Whether QA indexing finished (always for traces).
    pub indexed: bool,
    /// The receipt's key, with the dataset UUID it was admitted under.
    pub key: CaptureKey,
}

/// The result of [`CaptureStore::store_capture`].
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureOutcome {
    pub receipt: CaptureReceipt,
    /// This call committed the receipt and the entry (a concurrent duplicate
    /// that found the receipt is `false`). Post-admission work — the trace
    /// agent-context extraction — runs only when `true`.
    pub newly_admitted: bool,
}

/// Writes one captured QA turn's vector, keyed by the receipt's entry id.
/// Must be an upsert: a crash after the write but before the receipt is
/// marked indexed replays it with the same id.
#[async_trait]
pub trait CaptureQaIndexer: Send + Sync {
    async fn index_qa(
        &self,
        user_id: &str,
        session_id: &str,
        entry_id: &str,
        question: &str,
        answer: &str,
    ) -> Result<(), String>;
}

/// A session store that keeps capture receipts in the same transaction as
/// the session entry.
#[async_trait]
pub trait CaptureStore: Send + Sync {
    /// The caller's receipt for the event, read without mutable dataset
    /// state (Python `find_capture`). `entry`'s hash must match the stored
    /// one, else [`CaptureError::PayloadConflict`]; several receipts under one
    /// dataset name are [`CaptureError::AmbiguousDatasetName`].
    async fn find_capture(
        &self,
        lookup: &CaptureLookup,
        entry: &CaptureEntry,
    ) -> Result<Option<StoredCapture>, CaptureError>;

    /// Commit the receipt and the entry together, or return the receipt a
    /// concurrent first attempt committed; then finish QA indexing under the
    /// lease (Python `store_capture`). `trace_feedback` is the trace step's
    /// `session_feedback`, generated by the caller before this call.
    async fn store_capture(
        &self,
        key: &CaptureKey,
        dataset_name: &str,
        entry: &CaptureEntry,
        trace_feedback: Option<&str>,
        indexer: Option<&dyn CaptureQaIndexer>,
    ) -> Result<CaptureOutcome, CaptureError>;

    /// Finish the incomplete QA indexing of an existing receipt and return it
    /// (Python `resume_capture`). Call only while the dataset is writable.
    async fn resume_capture(
        &self,
        existing: &StoredCapture,
        indexer: Option<&dyn CaptureQaIndexer>,
    ) -> Result<CaptureReceipt, CaptureError>;

    /// Remove every receipt of the user (account deletion).
    async fn delete_capture_receipts_for_user(&self, user_id: Uuid) -> Result<u64, CaptureError>;

    /// Remove receipts older than [`CAPTURE_RECEIPT_RETENTION_DAYS`] whose
    /// indexing lease is not active; returns how many. The store also runs
    /// this itself, throttled to once per [`CAPTURE_SWEEP_INTERVAL`], after a
    /// capture.
    async fn sweep_capture_receipts(&self) -> Result<u64, CaptureError>;
}

// ── Python-compatible JSON encoding ─────────────────────────────────────────

/// Encode `value` as Python's `json.dumps(value, sort_keys=True,
/// separators=(item_sep, key_sep))` with the default `ensure_ascii=True` and
/// `allow_nan=False`.
fn python_json(
    value: &serde_json::Value,
    item_sep: &str,
    key_sep: &str,
    out: &mut String,
) -> Result<(), CaptureError> {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => python_number(n, out)?,
        serde_json::Value::String(s) => python_string(s, out),
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                python_json(item, item_sep, key_sep, out)?;
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            // Python sorts str keys by code point; Rust's `str` ordering is
            // byte-wise UTF-8, which orders code points identically.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                python_string(key, out);
                out.push_str(key_sep);
                if let Some(v) = map.get(key) {
                    python_json(v, item_sep, key_sep, out)?;
                }
            }
            out.push('}');
        }
    }
    Ok(())
}

fn python_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `float.__repr__` / `int.__repr__` for a JSON number.
fn python_number(n: &serde_json::Number, out: &mut String) -> Result<(), CaptureError> {
    if n.is_i64() || n.is_u64() {
        out.push_str(&n.to_string());
        return Ok(());
    }
    let Some(f) = n.as_f64() else {
        return Err(CaptureError::Normalize(format!("unsupported number {n}")));
    };
    if !f.is_finite() {
        return Err(CaptureError::Normalize(
            "Out of range float values are not JSON compliant".to_string(),
        ));
    }
    out.push_str(&python_float_repr(f));
    Ok(())
}

/// Python's `repr(float)`: the shortest round-tripping digits, positional
/// for decimal exponents in `[-4, 16)`, else `d.ddde±XX`.
fn python_float_repr(f: f64) -> String {
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    // `{:e}` yields the shortest round-trip digits as `d.ddde<exp>`.
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let sign = if negative { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let point = exp + 1; // digits before the decimal point
        let body = if point <= 0 {
            format!(
                "0.{}{}",
                "0".repeat(usize::try_from(-point).unwrap_or(0)),
                digits
            )
        } else {
            let point = usize::try_from(point).unwrap_or(0);
            if digits.len() <= point {
                format!("{}{}.0", digits, "0".repeat(point - digits.len()))
            } else {
                format!("{}.{}", &digits[..point], &digits[point..])
            }
        };
        format!("{sign}{body}")
    } else {
        let (first, rest) = digits.split_at(1);
        let mant = if rest.is_empty() {
            first.to_string()
        } else {
            format!("{first}.{rest}")
        };
        let exp_sign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{mant}e{exp_sign}{:02}", exp.abs())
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

    fn dumps(v: serde_json::Value) -> String {
        let mut s = String::new();
        python_json(&v, ",", ":", &mut s).unwrap();
        s
    }

    #[test]
    fn canonical_json_matches_python_dumps() {
        // json.dumps({"b": [1, 2.5, None], "a": "é\n\"x\"", "c": True},
        //            sort_keys=True, separators=(",", ":"))
        assert_eq!(
            dumps(serde_json::json!({"b": [1, 2.5, null], "a": "é\n\"x\"", "c": true})),
            r#"{"a":"\u00e9\n\"x\"","b":[1,2.5,null],"c":true}"#
        );
        // Astral characters are escaped as a surrogate pair.
        assert_eq!(dumps(serde_json::json!("😀")), r#""\ud83d\ude00""#);
    }

    #[test]
    fn float_repr_matches_python() {
        for (f, py) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1e16, "1e+16"),
            (1.5e-7, "1.5e-07"),
            (123456.789, "123456.789"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-2.5, "-2.5"),
            (1e15, "1000000000000000.0"),
            (1.234e100, "1.234e+100"),
        ] {
            assert_eq!(python_float_repr(f), py, "{f}");
        }
    }

    /// The two places the hash knowingly differs from Python's (see the
    /// module doc): changing them would change every stored receipt's hash.
    #[test]
    fn number_parity_limits_are_pinned() {
        let parsed = |s: &str| dumps(serde_json::from_str(s).unwrap());
        // Python: json.loads("-0") == 0, dumped as "0".
        assert_eq!(parsed("-0"), "-0.0");
        // Python keeps 2**64 + 1 exact; serde_json rounds it to a float.
        assert_eq!(parsed("18446744073709551617"), "1.8446744073709552e+19");
        assert_eq!(parsed("-9223372036854775809"), "-9.223372036854776e+18");
        // The 64-bit range itself is exact, as in Python.
        assert_eq!(parsed("18446744073709551615"), "18446744073709551615");
        assert_eq!(parsed("-9223372036854775808"), "-9223372036854775808");
    }

    #[test]
    fn payload_hash_matches_python() {
        // hashlib.sha256(json.dumps(QAEntry(question="q", answer="a")
        //   .model_dump(mode="json"), sort_keys=True, separators=(",", ":"),
        //   allow_nan=False).encode()).hexdigest()
        let entry = CaptureEntry::Qa(CaptureQa {
            question: "q".into(),
            answer: "a".into(),
            context: String::new(),
            feedback_text: None,
            feedback_score: None,
            used_graph_element_ids: None,
        });
        let mut canonical = String::new();
        python_json(&entry.normalized(), ",", ":", &mut canonical).unwrap();
        assert_eq!(
            canonical,
            r#"{"answer":"a","context":"","feedback_score":null,"feedback_text":null,"node_set":null,"prompt_time":null,"question":"q","time":null,"type":"qa","used_graph_element_ids":null}"#
        );
        assert_eq!(
            entry.payload_hash().unwrap(),
            "f2cbfdb05c3031b02c1e2bbbc964d44d7f496791ac04e4f33a45584884a2e727"
        );
    }

    #[test]
    fn entry_id_matches_python_uuid5() {
        // uuid5(NAMESPACE_URL, json.dumps({"tenant_id": "", "user_id":
        //   "00000000-0000-0000-0000-000000000001", "dataset_id":
        //   "00000000-0000-0000-0000-000000000002", "session_id": "s",
        //   "client_event_id": "00000000-0000-0000-0000-000000000003"},
        //   sort_keys=True))
        let key = CaptureKey {
            tenant_id: None,
            user_id: Uuid::from_u128(1),
            dataset_id: Uuid::from_u128(2),
            session_id: "s".into(),
            client_event_id: Uuid::from_u128(3),
        };
        let text = r#"{"client_event_id": "00000000-0000-0000-0000-000000000003", "dataset_id": "00000000-0000-0000-0000-000000000002", "session_id": "s", "tenant_id": "", "user_id": "00000000-0000-0000-0000-000000000001"}"#;
        assert_eq!(
            key.entry_id().unwrap(),
            Uuid::new_v5(&Uuid::NAMESPACE_URL, text.as_bytes())
        );
        // The value Python prints for the same scope.
        assert_eq!(
            key.entry_id().unwrap().to_string(),
            "f85f2688-bcb8-58e7-a2ed-ab35962be806"
        );
    }
}
