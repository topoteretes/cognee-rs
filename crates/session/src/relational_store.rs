use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use cognee_database::{
    CaptureAdmission, CaptureDatasetSelector, CaptureEntryRow, CaptureReceiptRow, CaptureScope,
    DatabaseError, SessionQaDb, SessionQaPatch, SessionQaRow, SessionTraceRow,
};
use uuid::Uuid;

use crate::capture::{
    CAPTURE_INDEX_LEASE, CAPTURE_INDEX_TIMEOUT, CAPTURE_INDEX_WAIT, CAPTURE_RECEIPT_RETENTION_DAYS,
    CAPTURE_SWEEP_INTERVAL, CaptureDataset, CaptureEntry, CaptureError, CaptureKey, CaptureLookup,
    CaptureOutcome, CaptureQaIndexer, CaptureReceipt, CaptureStore, StoredCapture, tenant_key,
};
use crate::context_entry::SessionContextRow;
use crate::error::SessionError;
use crate::session_store::{SessionQAUpdate, SessionStore};
use crate::types::{SessionQAEntry, SessionTraceStep, UsedGraphElementIds};

/// Session store on the relational database (`session_qa_entries`,
/// `session_trace_steps`, `session_context_entries`), through any
/// [`SessionQaDb`] — the built-in SeaORM connection (SQLite, Postgres) or
/// another relational backend.
///
/// Creates the session tables on construction, so they exist only when this
/// store is actually used (not as part of the generic database init).
pub struct RelationalSessionStore {
    db: Arc<dyn SessionQaDb>,
    /// When this store last ran the capture-receipt retention sweep.
    last_capture_sweep: std::sync::Mutex<Option<std::time::Instant>>,
}

/// Former name of [`RelationalSessionStore`].
#[deprecated(note = "renamed to RelationalSessionStore; it takes any SessionQaDb")]
pub type SeaOrmSessionStore = RelationalSessionStore;

impl RelationalSessionStore {
    /// Create a new store and ensure the session schema exists.
    pub async fn new(db: Arc<dyn SessionQaDb>) -> Result<Self, SessionError> {
        db.ensure_session_schema().await.map_err(store_err)?;
        Ok(Self {
            db,
            last_capture_sweep: std::sync::Mutex::new(None),
        })
    }
}

fn store_err(e: DatabaseError) -> SessionError {
    SessionError::StoreError(e.to_string())
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<String, SessionError> {
    serde_json::to_string(value).map_err(|e| SessionError::StoreError(format!("json error: {e}")))
}

fn row_to_entry(m: SessionQaRow) -> SessionQAEntry {
    let used_graph_element_ids = m
        .used_graph_element_ids
        .as_deref()
        .and_then(|s| serde_json::from_str::<UsedGraphElementIds>(s).ok());
    let memify_metadata = m
        .memify_metadata
        .as_deref()
        .and_then(|s| serde_json::from_str::<HashMap<String, serde_json::Value>>(s).ok());
    let used_session_context_ids = m
        .used_session_context_ids
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .filter(|ids| !ids.is_empty());

    SessionQAEntry {
        id: Uuid::parse_str(&m.id).unwrap_or_default(),
        session_id: m.session_id,
        user_id: m.user_id,
        question: m.question,
        answer: m.answer,
        context: m.context,
        created_at: m.created_at,
        feedback_text: m.feedback_text,
        feedback_score: m.feedback_score,
        used_graph_element_ids,
        used_session_context_ids,
        memify_metadata,
    }
}

fn update_to_patch(updates: SessionQAUpdate) -> Result<SessionQaPatch, SessionError> {
    Ok(SessionQaPatch {
        question: updates.question,
        answer: updates.answer,
        context: updates.context,
        feedback_text: updates.feedback_text,
        feedback_score: updates.feedback_score,
        used_graph_element_ids: updates
            .used_graph_element_ids
            .map(|ids| ids.as_ref().map(to_json).transpose())
            .transpose()?,
        used_session_context_ids: updates
            .used_session_context_ids
            .map(|ids| ids.as_ref().map(to_json).transpose())
            .transpose()?,
        memify_metadata: updates
            .memify_metadata
            .map(|mm| mm.as_ref().map(to_json).transpose())
            .transpose()?,
    })
}

fn step_to_row(step: SessionTraceStep) -> Result<SessionTraceRow, SessionError> {
    Ok(SessionTraceRow {
        method_params: to_json(&step.method_params)?,
        method_return_value: step.method_return_value.as_ref().map(to_json).transpose()?,
        trace_id: step.trace_id,
        origin_function: step.origin_function,
        status: step.status,
        memory_query: step.memory_query,
        memory_context: step.memory_context,
        error_message: step.error_message,
        session_feedback: step.session_feedback,
    })
}

fn row_to_step(m: SessionTraceRow) -> Result<SessionTraceStep, SessionError> {
    let parse = |s: &str| {
        serde_json::from_str::<serde_json::Value>(s)
            .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))
    };
    Ok(SessionTraceStep {
        method_params: parse(&m.method_params)?,
        method_return_value: m.method_return_value.as_deref().map(parse).transpose()?,
        trace_id: m.trace_id,
        origin_function: m.origin_function,
        status: m.status,
        memory_query: m.memory_query,
        memory_context: m.memory_context,
        error_message: m.error_message,
        session_feedback: m.session_feedback,
    })
}

#[async_trait]
impl SessionStore for RelationalSessionStore {
    fn capture_store(&self) -> Option<&dyn CaptureStore> {
        if self.db.supports_capture() {
            Some(self)
        } else {
            None
        }
    }

    async fn create_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        question: &str,
        answer: &str,
        context: Option<&str>,
    ) -> Result<String, SessionError> {
        let id = Uuid::new_v4();
        self.db
            .create_session_qa_entry(id, session_id, user_id, question, answer, context)
            .await
            .map_err(store_err)?;
        Ok(id.simple().to_string())
    }

    async fn get_latest_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        last_n: usize,
    ) -> Result<Vec<SessionQAEntry>, SessionError> {
        let rows = self
            .db
            .latest_session_qa_entries(session_id, user_id, last_n)
            .await
            .map_err(store_err)?;
        Ok(rows.into_iter().map(row_to_entry).collect())
    }

    async fn get_all_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionQAEntry>, SessionError> {
        let rows = self
            .db
            .all_session_qa_entries(session_id, user_id)
            .await
            .map_err(store_err)?;
        Ok(rows.into_iter().map(row_to_entry).collect())
    }

    async fn delete_session(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<bool, SessionError> {
        let rows = self
            .db
            .delete_session_qa(session_id, user_id)
            .await
            .map_err(store_err)?;
        Ok(rows > 0)
    }

    async fn delete_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
    ) -> Result<bool, SessionError> {
        self.db
            .delete_session_qa_entry(session_id, user_id, qa_id)
            .await
            .map_err(store_err)
    }

    async fn prune(&self) -> Result<(), SessionError> {
        self.db.delete_all_session_qa().await.map_err(store_err)
    }

    async fn update_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
        updates: SessionQAUpdate,
    ) -> Result<bool, SessionError> {
        let patch = update_to_patch(updates)?;
        let normalized_qa_id = uuid::Uuid::parse_str(qa_id)
            .map(|id| id.simple().to_string())
            .unwrap_or_else(|_| qa_id.to_string());
        self.db
            .update_session_qa_entry(session_id, user_id, &normalized_qa_id, patch)
            .await
            .map_err(store_err)
    }

    async fn save_trace_step(
        &self,
        user_id: &str,
        session_id: &str,
        step: SessionTraceStep,
    ) -> Result<String, SessionError> {
        let row = step_to_row(step)?;
        self.db
            .save_session_trace_step(user_id, session_id, row)
            .await
            .map_err(store_err)
    }

    async fn read_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        let rows = self
            .db
            .read_session_trace_steps(user_id, session_id)
            .await
            .map_err(store_err)?;
        rows.into_iter().map(row_to_step).collect()
    }

    async fn count_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<usize, SessionError> {
        self.db
            .count_session_trace_steps(user_id, session_id)
            .await
            .map_err(store_err)
    }

    async fn read_last_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
        n: usize,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        let rows = self
            .db
            .read_last_session_trace_steps(user_id, session_id, n)
            .await
            .map_err(store_err)?;
        rows.into_iter().map(row_to_step).collect()
    }

    async fn create_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry: SessionContextRow,
    ) -> Result<(), SessionError> {
        // The row's "id" is promoted to the key column; an id-less row gets a
        // synthetic key (never targetable by an update), as in Python.
        let entry_id = match entry.get("id") {
            Some(serde_json::Value::String(id)) if !id.is_empty() => id.clone(),
            _ => Uuid::new_v4().to_string(),
        };
        let payload = to_json(&entry)?;
        self.db
            .create_session_context_entry(session_id, user_id, &entry_id, payload)
            .await
            .map_err(store_err)
    }

    async fn get_session_context_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionContextRow>, SessionError> {
        let payloads = self
            .db
            .session_context_entries(session_id, user_id)
            .await
            .map_err(store_err)?;
        payloads
            .iter()
            .map(|p| {
                serde_json::from_str::<SessionContextRow>(p)
                    .map_err(|e| SessionError::StoreError(format!("json parse error: {e}")))
            })
            .collect()
    }

    async fn update_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry_id: &str,
        merge: SessionContextRow,
    ) -> Result<bool, SessionError> {
        self.db
            .update_session_context_entry(session_id, user_id, entry_id, &merge)
            .await
            .map_err(store_err)
    }
}

// ── idempotent typed capture ───────────────────────────────────────────────

fn capture_store_err(e: DatabaseError) -> CaptureError {
    CaptureError::Store(e.to_string())
}

fn key_scope(key: &CaptureKey) -> CaptureScope {
    CaptureScope {
        tenant_id: tenant_key(key.tenant_id),
        user_id: key.user_id.to_string(),
        dataset_id: key.dataset_id.to_string(),
        session_id: key.session_id.clone(),
        client_event_id: key.client_event_id.to_string(),
    }
}

fn parse_receipt(row: &CaptureReceiptRow) -> Result<StoredCapture, CaptureError> {
    let receipt: CaptureReceipt = serde_json::from_str(&row.receipt)
        .map_err(|e| CaptureError::Store(format!("stored capture receipt is invalid: {e}")))?;
    let parse = |raw: &str, what: &str| {
        Uuid::parse_str(raw)
            .map_err(|e| CaptureError::Store(format!("stored capture {what} is invalid: {e}")))
    };
    let tenant_id = if row.scope.tenant_id.is_empty() {
        None
    } else {
        Some(parse(&row.scope.tenant_id, "tenant_id")?)
    };
    Ok(StoredCapture {
        receipt,
        indexed: row.indexed,
        key: CaptureKey {
            tenant_id,
            user_id: parse(&row.scope.user_id, "user_id")?,
            dataset_id: parse(&row.scope.dataset_id, "dataset_id")?,
            session_id: row.scope.session_id.clone(),
            client_event_id: parse(&row.scope.client_event_id, "client_event_id")?,
        },
    })
}

fn epoch_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

impl RelationalSessionStore {
    /// Finish a QA receipt's indexing under the lease (Python
    /// `_finish_index`). No database transaction spans the indexer call:
    /// the lease serializes concurrent retries instead, a crashed worker's
    /// lease expires after [`CAPTURE_INDEX_LEASE`], and a failed attempt
    /// releases it at once.
    async fn finish_capture_index(
        &self,
        key: &CaptureKey,
        entry_id: &str,
        indexer: Option<&dyn CaptureQaIndexer>,
    ) -> Result<(), CaptureError> {
        let scope = key_scope(key);
        let owner = Uuid::new_v4().to_string();
        let deadline = tokio::time::Instant::now() + CAPTURE_INDEX_WAIT;
        loop {
            let now = epoch_seconds();
            let claim = self
                .db
                .claim_capture_index(&scope, &owner, now, now + CAPTURE_INDEX_LEASE.as_secs_f64())
                .await
                .map_err(capture_store_err)?;
            if claim.done {
                return Ok(());
            }
            if claim.acquired {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(CaptureError::IndexingInProgress);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let attempt = self.index_captured_qa(key, entry_id, indexer).await;
        let indexed = attempt.is_ok();
        if let Err(e) = self.db.finish_capture_index(&scope, &owner, indexed).await {
            if indexed {
                return Err(capture_store_err(e));
            }
            // The lease expires on its own; report the indexing failure.
            tracing::warn!(error = %e, "capture: releasing the indexing lease failed");
        }
        attempt
    }

    /// Index the stored QA entry, if it still exists: forget / prune wins
    /// over a delayed replay, and the receipt keeps no text to rebuild it.
    async fn index_captured_qa(
        &self,
        key: &CaptureKey,
        entry_id: &str,
        indexer: Option<&dyn CaptureQaIndexer>,
    ) -> Result<(), CaptureError> {
        let Some(indexer) = indexer else {
            return Ok(());
        };
        let qa_id = Uuid::parse_str(entry_id)
            .map(|id| id.simple().to_string())
            .unwrap_or_else(|_| entry_id.to_string());
        let user_id = key.user_id.to_string();
        let cached = self
            .db
            .session_qa_entry(&key.session_id, Some(&user_id), &qa_id)
            .await
            .map_err(capture_store_err)?;
        let Some(row) = cached else {
            return Ok(());
        };
        match tokio::time::timeout(
            CAPTURE_INDEX_TIMEOUT,
            indexer.index_qa(
                &user_id,
                &key.session_id,
                entry_id,
                &row.question,
                &row.answer,
            ),
        )
        .await
        {
            Ok(result) => result.map_err(CaptureError::Index),
            Err(_) => Err(CaptureError::Index(format!(
                "indexing exceeded {} s",
                CAPTURE_INDEX_TIMEOUT.as_secs()
            ))),
        }
    }

    /// The retention sweep, at most once per [`CAPTURE_SWEEP_INTERVAL`];
    /// failures are logged, never returned (correctness never depends on it).
    async fn maybe_sweep_capture_receipts(&self) {
        {
            // lock poison is unrecoverable
            let mut last = self
                .last_capture_sweep
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.is_some_and(|at| at.elapsed() < CAPTURE_SWEEP_INTERVAL) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        if let Err(e) = self.sweep_capture_receipts().await {
            tracing::debug!(error = %e, "capture receipt sweep failed (will retry next interval)");
        }
    }
}

#[async_trait]
impl CaptureStore for RelationalSessionStore {
    async fn find_capture(
        &self,
        lookup: &CaptureLookup,
        entry: &CaptureEntry,
    ) -> Result<Option<StoredCapture>, CaptureError> {
        let selector = match &lookup.dataset {
            CaptureDataset::Id(id) => CaptureDatasetSelector::Id(id.to_string()),
            CaptureDataset::Name(name) => CaptureDatasetSelector::Name(name.clone()),
        };
        let rows = self
            .db
            .find_capture_receipts(
                &tenant_key(lookup.tenant_id),
                &lookup.user_id.to_string(),
                &lookup.session_id,
                &lookup.client_event_id.to_string(),
                &selector,
            )
            .await
            .map_err(capture_store_err)?;
        let row = match rows.as_slice() {
            [] => return Ok(None),
            [row] => row,
            _ => return Err(CaptureError::AmbiguousDatasetName),
        };
        if row.payload_hash != entry.payload_hash()? {
            return Err(CaptureError::PayloadConflict);
        }
        parse_receipt(row).map(Some)
    }

    async fn store_capture(
        &self,
        key: &CaptureKey,
        dataset_name: &str,
        entry: &CaptureEntry,
        trace_feedback: Option<&str>,
        indexer: Option<&dyn CaptureQaIndexer>,
    ) -> Result<CaptureOutcome, CaptureError> {
        let digest = entry.payload_hash()?;
        let entry_id = key.entry_id()?;
        let receipt = CaptureReceipt {
            status: "session_stored".to_string(),
            dataset_name: dataset_name.to_string(),
            dataset_id: key.dataset_id.to_string(),
            session_ids: vec![key.session_id.clone()],
            entry_type: entry.entry_type().to_string(),
            entry_id: entry_id.to_string(),
            client_event_id: key.client_event_id.to_string(),
            payload_hash: digest.clone(),
        };
        let row = match entry {
            CaptureEntry::Qa(qa) => {
                let used = qa
                    .used_graph_element_ids
                    .clone()
                    .map(serde_json::from_value::<crate::types::UsedGraphElementIds>)
                    .transpose()
                    .map_err(|e| {
                        CaptureError::InvalidEntry(format!(
                            "used_graph_element_ids does not match \
                             {{node_ids:[], edge_ids:[]}} shape: {e}"
                        ))
                    })?;
                CaptureEntryRow::Qa {
                    id: entry_id,
                    question: qa.question.clone(),
                    answer: qa.answer.clone(),
                    context: Some(qa.context.clone()),
                    feedback_text: qa.feedback_text.clone(),
                    feedback_score: qa.feedback_score,
                    used_graph_element_ids: used
                        .as_ref()
                        .map(to_json)
                        .transpose()
                        .map_err(|e| CaptureError::InvalidEntry(e.to_string()))?,
                }
            }
            CaptureEntry::Trace(trace) => {
                let step = SessionTraceStep {
                    trace_id: entry_id.to_string(),
                    origin_function: trace.origin_function.clone(),
                    status: trace.status.clone(),
                    memory_query: trace.memory_query.clone(),
                    memory_context: trace.memory_context.clone(),
                    method_params: trace
                        .method_params
                        .clone()
                        .unwrap_or(serde_json::Value::Null),
                    method_return_value: trace.method_return_value.clone(),
                    error_message: trace.error_message.clone(),
                    session_feedback: trace_feedback.unwrap_or_default().to_string(),
                };
                CaptureEntryRow::Trace(
                    step_to_row(step).map_err(|e| CaptureError::InvalidEntry(e.to_string()))?,
                )
            }
        };
        let receipt_json = serde_json::to_string(&receipt)
            .map_err(|e| CaptureError::Store(format!("json error: {e}")))?;
        let is_qa = matches!(entry, CaptureEntry::Qa(_));
        let admission = self
            .db
            .admit_capture(
                CaptureReceiptRow {
                    scope: key_scope(key),
                    dataset_name: dataset_name.to_string(),
                    payload_hash: digest.clone(),
                    receipt: receipt_json,
                    indexed: !is_qa,
                },
                row,
            )
            .await
            .map_err(capture_store_err)?;
        let (receipt, newly_admitted) = match admission {
            CaptureAdmission::Admitted => (receipt, true),
            CaptureAdmission::Existing(existing) => {
                if existing.payload_hash != digest {
                    return Err(CaptureError::PayloadConflict);
                }
                (parse_receipt(&existing)?.receipt, false)
            }
        };
        if is_qa {
            self.finish_capture_index(key, &receipt.entry_id, indexer)
                .await?;
        }
        self.maybe_sweep_capture_receipts().await;
        Ok(CaptureOutcome {
            receipt,
            newly_admitted,
        })
    }

    async fn resume_capture(
        &self,
        existing: &StoredCapture,
        indexer: Option<&dyn CaptureQaIndexer>,
    ) -> Result<CaptureReceipt, CaptureError> {
        self.finish_capture_index(&existing.key, &existing.receipt.entry_id, indexer)
            .await?;
        Ok(existing.receipt.clone())
    }

    async fn delete_capture_receipts_for_user(&self, user_id: Uuid) -> Result<u64, CaptureError> {
        self.db
            .delete_capture_receipts_for_user(&user_id.to_string())
            .await
            .map_err(capture_store_err)
    }

    async fn sweep_capture_receipts(&self) -> Result<u64, CaptureError> {
        let cutoff = chrono::Utc::now() - chrono::Duration::days(CAPTURE_RECEIPT_RETENTION_DAYS);
        self.db
            .sweep_capture_receipts(cutoff, epoch_seconds())
            .await
            .map_err(capture_store_err)
    }
}

#[cfg(test)]
mod row_decode_tests {
    use super::*;

    fn row(memify_metadata: Option<&str>) -> SessionQaRow {
        SessionQaRow {
            id: Uuid::new_v4().simple().to_string(),
            session_id: "s".to_string(),
            user_id: None,
            question: "q".to_string(),
            answer: "a".to_string(),
            context: None,
            created_at: chrono::Utc::now(),
            feedback_text: None,
            feedback_score: None,
            used_graph_element_ids: None,
            used_session_context_ids: None,
            memify_metadata: memify_metadata.map(str::to_string),
        }
    }

    #[test]
    fn python_shaped_metadata_keeps_all_keys() {
        let raw = r#"{"feedback_weights_applied": true, "feedback_weights_applied_node_ids": ["a"], "feedback_weights_attempts": 2}"#;
        let Some(map) = row_to_entry(row(Some(raw))).memify_metadata else {
            panic!("object decodes");
        };
        assert_eq!(map.len(), 3);
        assert_eq!(map["feedback_weights_applied"], serde_json::json!(true));
        assert_eq!(
            map["feedback_weights_applied_node_ids"],
            serde_json::json!(["a"])
        );
        assert_eq!(map["feedback_weights_attempts"], serde_json::json!(2));
    }

    #[test]
    fn non_object_metadata_decodes_to_none() {
        assert!(row_to_entry(row(Some("[1,2]"))).memify_metadata.is_none());
        assert!(
            row_to_entry(row(Some("\"oops\"")))
                .memify_metadata
                .is_none()
        );
    }
}
