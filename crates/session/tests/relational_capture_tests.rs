#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
#![cfg(feature = "relational-store")]
//! Idempotent typed capture on the relational store, over real SQLite
//! transactions: concurrent writers, lost acknowledgements, conflicts, crash
//! recovery, prune, the retention sweep and account cleanup. Ports Python's
//! `cognee/tests/unit/infrastructure/databases/cache/test_capture_idempotency.py`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use cognee_database::{DatabaseConnection, SessionQaDb};
use cognee_session::{
    CaptureDataset, CaptureEntry, CaptureError, CaptureKey, CaptureLookup, CaptureQa,
    CaptureQaIndexer, CaptureStore, CaptureTrace, RelationalSessionStore, SessionManager,
    SessionStore,
};
use sea_orm::{ConnectionTrait, Statement};
use uuid::Uuid;

struct Db {
    _dir: tempfile::TempDir,
    url: String,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("cache.db").display()
        );
        Self { _dir: dir, url }
    }

    /// One more "server worker": its own connection pool on the same file.
    async fn store(&self) -> (Arc<RelationalSessionStore>, Arc<DatabaseConnection>) {
        let conn = Arc::new(cognee_database::connect(&self.url).await.unwrap());
        let store = RelationalSessionStore::new(conn.clone() as Arc<dyn SessionQaDb>)
            .await
            .unwrap();
        (Arc::new(store), conn)
    }
}

#[derive(Default)]
struct Indexer {
    calls: std::sync::Mutex<Vec<String>>,
    fail: bool,
}

#[async_trait]
impl CaptureQaIndexer for Indexer {
    async fn index_qa(
        &self,
        _user_id: &str,
        _session_id: &str,
        entry_id: &str,
        _question: &str,
        _answer: &str,
    ) -> Result<(), String> {
        self.calls.lock().unwrap().push(entry_id.to_string());
        if self.fail {
            Err("lost vector acknowledgement".to_string())
        } else {
            Ok(())
        }
    }
}

fn qa(answer: &str) -> CaptureEntry {
    CaptureEntry::Qa(CaptureQa {
        question: "question".into(),
        answer: answer.into(),
        context: String::new(),
        feedback_text: None,
        feedback_score: None,
        used_graph_element_ids: None,
    })
}

fn trace() -> CaptureEntry {
    CaptureEntry::Trace(CaptureTrace {
        origin_function: "Bash".into(),
        status: "success".into(),
        method_params: None,
        method_return_value: None,
        memory_query: String::new(),
        memory_context: String::new(),
        error_message: String::new(),
        generate_feedback_with_llm: false,
    })
}

const USER: Uuid = Uuid::from_u128(0x11);
const DATASET: Uuid = Uuid::from_u128(0x22);
const TENANT: Uuid = Uuid::from_u128(0x33);

fn key(event: Uuid) -> CaptureKey {
    CaptureKey {
        tenant_id: Some(TENANT),
        user_id: USER,
        dataset_id: DATASET,
        session_id: "session".into(),
        client_event_id: event,
    }
}

async fn count(conn: &DatabaseConnection, table: &str) -> i64 {
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            format!("SELECT COUNT(*) AS n FROM {table}"),
        ))
        .await
        .unwrap()
        .unwrap();
    row.try_get::<i64>("", "n").unwrap()
}

async fn exec(conn: &DatabaseConnection, sql: &str) {
    conn.execute_raw(Statement::from_string(conn.get_database_backend(), sql))
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_workers_admit_a_qa_once() {
    concurrent_admit(qa("answer"), "session_qa_entries", 1).await;
}

#[tokio::test]
async fn concurrent_workers_admit_a_trace_once() {
    concurrent_admit(trace(), "session_trace_steps", 0).await;
}

async fn concurrent_admit(entry: CaptureEntry, table: &str, vectors: usize) {
    let db = Db::new();
    let mut stores = Vec::new();
    for _ in 0..4 {
        stores.push(db.store().await);
    }
    let indexer = Arc::new(Indexer::default());
    let event = Uuid::new_v4();
    let mut tasks = Vec::new();
    for (store, _) in &stores {
        for _ in 0..3 {
            let store = store.clone();
            let entry = entry.clone();
            let indexer = indexer.clone();
            tasks.push(tokio::spawn(async move {
                store
                    .store_capture(
                        &key(event),
                        "name",
                        &entry,
                        Some("Bash succeeded."),
                        Some(indexer.as_ref()),
                    )
                    .await
                    .unwrap()
            }));
        }
    }
    let mut outcomes = Vec::new();
    for task in tasks {
        outcomes.push(task.await.unwrap());
    }
    assert!(outcomes.iter().all(|o| o.receipt == outcomes[0].receipt));
    assert_eq!(outcomes.iter().filter(|o| o.newly_admitted).count(), 1);
    assert_eq!(indexer.calls.lock().unwrap().len(), vectors);
    let conn = &stores[0].1;
    assert_eq!(count(conn, "session_capture_receipts").await, 1);
    assert_eq!(count(conn, table).await, 1);
}

#[tokio::test]
async fn commit_before_ack_reopen_returns_the_stable_receipt() {
    let db = Db::new();
    let (store, _) = db.store().await;
    let indexer = Indexer::default();
    let event = Uuid::new_v4();
    let committed = store
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&indexer))
        .await
        .unwrap();
    // The client did not receive this response; another worker answers the retry.
    let (peer, conn) = db.store().await;
    let again = peer
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&indexer))
        .await
        .unwrap();
    assert_eq!(again.receipt, committed.receipt);
    assert!(!again.newly_admitted);
    assert_eq!(
        *indexer.calls.lock().unwrap(),
        vec![committed.receipt.entry_id.clone()]
    );
    assert_eq!(count(&conn, "session_qa_entries").await, 1);
    // The receipt carries Python's fields, and the entry id is the stored QA id.
    let r = &committed.receipt;
    assert_eq!(r.status, "session_stored");
    assert_eq!(r.entry_type, "qa");
    assert_eq!(r.dataset_id, DATASET.to_string());
    assert_eq!(r.session_ids, vec!["session".to_string()]);
    assert_eq!(r.client_event_id, event.to_string());
    assert_eq!(r.entry_id, key(event).entry_id().unwrap().to_string());
    let entries = store
        .get_all_qa_entries("session", Some(&USER.to_string()))
        .await
        .unwrap();
    assert_eq!(entries[0].id.to_string(), r.entry_id);
}

#[tokio::test]
async fn changed_payload_conflicts_without_mutation() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let event = Uuid::new_v4();
    let first = store
        .store_capture(&key(event), "name", &qa("answer"), None, None)
        .await
        .unwrap();
    let err = store
        .store_capture(&key(event), "name", &qa("different"), None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CaptureError::PayloadConflict));
    let again = store
        .store_capture(&key(event), "name", &qa("answer"), None, None)
        .await
        .unwrap();
    assert_eq!(again.receipt, first.receipt);
    assert_eq!(count(&conn, "session_qa_entries").await, 1);
}

#[tokio::test]
async fn separate_identical_events_and_scopes_remain_separate() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let event = Uuid::new_v4();
    let base = key(event);
    let keys = [
        base.clone(),
        CaptureKey {
            client_event_id: Uuid::new_v4(),
            ..base.clone()
        },
        CaptureKey {
            user_id: Uuid::new_v4(),
            ..base.clone()
        },
        CaptureKey {
            dataset_id: Uuid::new_v4(),
            ..base.clone()
        },
        CaptureKey {
            tenant_id: None,
            ..base.clone()
        },
        CaptureKey {
            session_id: "other".into(),
            ..base.clone()
        },
    ];
    let mut ids = std::collections::HashSet::new();
    for k in &keys {
        let outcome = store
            .store_capture(k, "name", &qa("answer"), None, None)
            .await
            .unwrap();
        ids.insert(outcome.receipt.entry_id);
    }
    assert_eq!(ids.len(), 6);
    assert_eq!(count(&conn, "session_capture_receipts").await, 6);
    assert_eq!(count(&conn, "session_qa_entries").await, 6);
}

#[tokio::test]
async fn indexing_failure_reuses_the_committed_entry_and_vector_id() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let event = Uuid::new_v4();
    let failing = Indexer {
        fail: true,
        ..Default::default()
    };
    let err = store
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&failing))
        .await
        .unwrap_err();
    assert!(matches!(err, CaptureError::Index(_)));
    let indexer = Indexer::default();
    let outcome = store
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&indexer))
        .await
        .unwrap();
    assert!(!outcome.newly_admitted);
    let id = outcome.receipt.entry_id.clone();
    assert_eq!(*failing.calls.lock().unwrap(), vec![id.clone()]);
    assert_eq!(*indexer.calls.lock().unwrap(), vec![id]);
    assert_eq!(count(&conn, "session_qa_entries").await, 1);
    // Indexed now: a further retry does not index again.
    store
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&indexer))
        .await
        .unwrap();
    assert_eq!(indexer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_failed_payload_build_leaves_no_receipt() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let entry = CaptureEntry::Qa(CaptureQa {
        used_graph_element_ids: Some(serde_json::json!({"node_ids": "not a list"})),
        ..match qa("answer") {
            CaptureEntry::Qa(q) => q,
            CaptureEntry::Trace(_) => unreachable!(),
        }
    });
    let err = store
        .store_capture(&key(Uuid::new_v4()), "name", &entry, None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CaptureError::InvalidEntry(_)));
    assert_eq!(count(&conn, "session_capture_receipts").await, 0);
    assert_eq!(count(&conn, "session_qa_entries").await, 0);
}

#[tokio::test]
async fn retry_after_forget_does_not_resurrect_the_entry() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let indexer = Indexer::default();
    let event = Uuid::new_v4();
    let first = store
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&indexer))
        .await
        .unwrap();
    store
        .delete_session("session", Some(&USER.to_string()))
        .await
        .unwrap();
    let again = store
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&indexer))
        .await
        .unwrap();
    assert_eq!(again.receipt, first.receipt);
    assert_eq!(count(&conn, "session_qa_entries").await, 0);
    assert_eq!(indexer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_expired_worker_lease_recovers_without_a_second_entry() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let indexer = Indexer::default();
    let event = Uuid::new_v4();
    let first = store
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&indexer))
        .await
        .unwrap();
    // A dead worker that indexed but never recorded completion.
    exec(
        &conn,
        "UPDATE session_capture_receipts SET indexed = 0, index_owner = 'dead-worker', \
         index_lease_until = 1",
    )
    .await;
    let again = store
        .store_capture(&key(event), "name", &qa("answer"), None, Some(&indexer))
        .await
        .unwrap();
    assert_eq!(again.receipt, first.receipt);
    let id = first.receipt.entry_id;
    assert_eq!(*indexer.calls.lock().unwrap(), vec![id.clone(), id]);
    assert_eq!(count(&conn, "session_qa_entries").await, 1);
}

/// An indexer that blocks until released, to hold the lease.
struct Blocking {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: AtomicUsize,
}

#[async_trait]
impl CaptureQaIndexer for Blocking {
    async fn index_qa(&self, _: &str, _: &str, _: &str, _: &str, _: &str) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

#[tokio::test]
async fn indexing_does_not_block_an_independent_writer() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let blocking = Arc::new(Blocking {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        calls: AtomicUsize::new(0),
    });
    let task = {
        let store = store.clone();
        let blocking = blocking.clone();
        tokio::spawn(async move {
            store
                .store_capture(
                    &key(Uuid::new_v4()),
                    "name",
                    &qa("a"),
                    None,
                    Some(blocking.as_ref()),
                )
                .await
                .unwrap()
        })
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        blocking.started.notified(),
    )
    .await
    .unwrap();
    let other = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.store_capture(&key(Uuid::new_v4()), "name", &qa("b"), None, None),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!other.receipt.entry_id.is_empty());
    blocking.release.notify_one();
    task.await.unwrap();
    assert_eq!(count(&conn, "session_qa_entries").await, 2);
}

/// A captured trace step's id is derived from the capture scope, so a prune
/// that kept trace steps made every retry of that event fail on the primary
/// key. Prune now clears them, as Python's prune clears its trace entries.
#[tokio::test]
async fn prune_clears_trace_steps_and_allows_fresh_trace_admission() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let event = Uuid::new_v4();
    store
        .store_capture(&key(event), "name", &trace(), None, None)
        .await
        .unwrap();
    store.prune().await.unwrap();
    assert_eq!(count(&conn, "session_capture_receipts").await, 0);
    assert_eq!(count(&conn, "session_trace_steps").await, 0);
    let again = store
        .store_capture(&key(event), "name", &trace(), None, None)
        .await
        .unwrap();
    assert!(again.newly_admitted);
    assert_eq!(count(&conn, "session_trace_steps").await, 1);
}

/// Forget removes the session's trace steps too (Python's `delete_session`).
#[tokio::test]
async fn forget_removes_captured_trace_steps() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    store
        .store_capture(&key(Uuid::new_v4()), "name", &trace(), None, None)
        .await
        .unwrap();
    store
        .delete_session("session", Some(&USER.to_string()))
        .await
        .unwrap();
    assert_eq!(count(&conn, "session_trace_steps").await, 0);
}

/// Rust session rows have no TTL, so after the 90-day sweep removes a
/// receipt the event's own entry can still be there. A late retry counts it
/// as stored instead of failing on the primary key, for QA and trace alike.
#[tokio::test]
async fn a_retry_after_the_sweep_finds_its_own_entry() {
    for entry in [qa("answer"), trace()] {
        let db = Db::new();
        let (store, conn) = db.store().await;
        let event = Uuid::new_v4();
        store
            .store_capture(&key(event), "name", &entry, None, None)
            .await
            .unwrap();
        exec(&conn, "DELETE FROM session_capture_receipts").await;
        let again = store
            .store_capture(&key(event), "name", &entry, None, None)
            .await
            .unwrap();
        assert!(again.newly_admitted);
        assert_eq!(count(&conn, "session_capture_receipts").await, 1);
        assert_eq!(
            count(&conn, "session_qa_entries").await + count(&conn, "session_trace_steps").await,
            1
        );
    }
}

/// The receipt INSERT and the entry INSERT commit together: a failure after
/// the receipt is written leaves no receipt. Forced with a SQLite trigger
/// that aborts the event's trace-step INSERT, which runs after the receipt
/// INSERT inside the same transaction.
#[tokio::test]
async fn a_failed_entry_insert_rolls_the_receipt_back() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let event = Uuid::new_v4();
    let entry_id = key(event).entry_id().unwrap();
    exec(
        &conn,
        &format!(
            "CREATE TRIGGER fail_trace BEFORE INSERT ON session_trace_steps \
             WHEN NEW.trace_id = '{entry_id}' \
             BEGIN SELECT RAISE(ABORT, 'forced'); END"
        ),
    )
    .await;
    let err = store
        .store_capture(&key(event), "name", &trace(), None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CaptureError::Store(_)), "{err:?}");
    assert_eq!(count(&conn, "session_capture_receipts").await, 0);
    assert_eq!(count(&conn, "session_trace_steps").await, 0);
}

#[tokio::test]
async fn prune_clears_receipts_and_allows_fresh_admission() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let event = Uuid::new_v4();
    store
        .store_capture(&key(event), "name", &qa("answer"), None, None)
        .await
        .unwrap();
    store.prune().await.unwrap();
    assert_eq!(count(&conn, "session_capture_receipts").await, 0);
    assert_eq!(count(&conn, "session_qa_entries").await, 0);
    let again = store
        .store_capture(&key(event), "name", &qa("answer"), None, None)
        .await
        .unwrap();
    assert!(again.newly_admitted);
}

#[tokio::test]
async fn the_retention_sweep_keeps_recent_receipts_and_active_leases() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let [old, recent, leased] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    for event in [old, recent, leased] {
        store
            .store_capture(&key(event), "name", &qa("answer"), None, None)
            .await
            .unwrap();
    }
    let aged = (chrono::Utc::now() - chrono::Duration::days(91))
        .format("%Y-%m-%d %H:%M:%S%.f+00:00")
        .to_string();
    exec(
        &conn,
        &format!(
            "UPDATE session_capture_receipts SET created_at = '{aged}' \
             WHERE client_event_id IN ('{old}', '{leased}')"
        ),
    )
    .await;
    let until = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        + 120.0;
    exec(
        &conn,
        &format!(
            "UPDATE session_capture_receipts SET index_lease_until = {until} \
             WHERE client_event_id = '{leased}'"
        ),
    )
    .await;
    assert_eq!(store.sweep_capture_receipts().await.unwrap(), 1);
    let rows = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT client_event_id FROM session_capture_receipts",
        ))
        .await
        .unwrap();
    let mut left: Vec<String> = rows
        .iter()
        .map(|r| r.try_get::<String>("", "client_event_id").unwrap())
        .collect();
    left.sort();
    let mut want = vec![recent.to_string(), leased.to_string()];
    want.sort();
    assert_eq!(left, want);
}

#[tokio::test]
async fn account_cleanup_removes_only_that_users_receipts() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let deleted = Uuid::new_v4();
    let other = Uuid::new_v4();
    for user in [deleted, other] {
        store
            .store_capture(
                &CaptureKey {
                    user_id: user,
                    ..key(Uuid::new_v4())
                },
                "name",
                &qa("answer"),
                None,
                None,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .delete_capture_receipts_for_user(deleted)
            .await
            .unwrap(),
        1
    );
    let rows = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT user_id FROM session_capture_receipts",
        ))
        .await
        .unwrap();
    let users: Vec<String> = rows
        .iter()
        .map(|r| r.try_get::<String>("", "user_id").unwrap())
        .collect();
    assert_eq!(users, vec![other.to_string()]);
}

#[tokio::test]
async fn receipt_lookup_uses_the_original_selector_and_authenticated_scope() {
    let db = Db::new();
    let (store, _) = db.store().await;
    let event = Uuid::new_v4();
    let stored = store
        .store_capture(&key(event), "name", &qa("answer"), None, None)
        .await
        .unwrap();
    let lookup = CaptureLookup {
        tenant_id: Some(TENANT),
        user_id: USER,
        session_id: "session".into(),
        client_event_id: event,
        dataset: CaptureDataset::Name("name".into()),
    };
    let entry = qa("answer");
    let found = store.find_capture(&lookup, &entry).await.unwrap().unwrap();
    assert_eq!(found.receipt, stored.receipt);
    assert_eq!(found.key, key(event));
    assert!(found.indexed);
    let by_id = CaptureLookup {
        dataset: CaptureDataset::Id(DATASET),
        ..lookup.clone()
    };
    assert_eq!(
        store
            .find_capture(&by_id, &entry)
            .await
            .unwrap()
            .unwrap()
            .receipt,
        stored.receipt
    );
    for other in [
        CaptureLookup {
            tenant_id: Some(Uuid::new_v4()),
            ..lookup.clone()
        },
        CaptureLookup {
            user_id: Uuid::new_v4(),
            ..lookup.clone()
        },
        CaptureLookup {
            session_id: "other".into(),
            ..lookup.clone()
        },
        CaptureLookup {
            dataset: CaptureDataset::Id(Uuid::new_v4()),
            ..lookup.clone()
        },
        CaptureLookup {
            dataset: CaptureDataset::Name("renamed".into()),
            ..lookup.clone()
        },
        CaptureLookup {
            client_event_id: Uuid::new_v4(),
            ..lookup.clone()
        },
    ] {
        assert!(store.find_capture(&other, &entry).await.unwrap().is_none());
    }
    assert!(matches!(
        store.find_capture(&lookup, &qa("changed")).await,
        Err(CaptureError::PayloadConflict)
    ));
}

#[tokio::test]
async fn a_name_shared_by_two_admitted_datasets_is_ambiguous() {
    let db = Db::new();
    let (store, _) = db.store().await;
    let event = Uuid::new_v4();
    for dataset in [DATASET, Uuid::new_v4()] {
        store
            .store_capture(
                &CaptureKey {
                    dataset_id: dataset,
                    ..key(event)
                },
                "name",
                &qa("answer"),
                None,
                None,
            )
            .await
            .unwrap();
    }
    let lookup = CaptureLookup {
        tenant_id: Some(TENANT),
        user_id: USER,
        session_id: "session".into(),
        client_event_id: event,
        dataset: CaptureDataset::Name("name".into()),
    };
    assert!(matches!(
        store.find_capture(&lookup, &qa("answer")).await,
        Err(CaptureError::AmbiguousDatasetName)
    ));
}

#[tokio::test]
async fn resume_indexes_an_unindexed_receipt_once() {
    let db = Db::new();
    let (store, conn) = db.store().await;
    let event = Uuid::new_v4();
    store
        .store_capture(&key(event), "name", &qa("answer"), None, None)
        .await
        .unwrap();
    exec(&conn, "UPDATE session_capture_receipts SET indexed = 0").await;
    let lookup = CaptureLookup {
        tenant_id: Some(TENANT),
        user_id: USER,
        session_id: "session".into(),
        client_event_id: event,
        dataset: CaptureDataset::Id(DATASET),
    };
    let found = store
        .find_capture(&lookup, &qa("answer"))
        .await
        .unwrap()
        .unwrap();
    assert!(!found.indexed);
    let indexer = Indexer::default();
    let receipt = store.resume_capture(&found, Some(&indexer)).await.unwrap();
    assert_eq!(receipt, found.receipt);
    assert_eq!(indexer.calls.lock().unwrap().len(), 1);
    assert!(
        store
            .find_capture(&lookup, &qa("answer"))
            .await
            .unwrap()
            .unwrap()
            .indexed
    );
}

#[tokio::test]
async fn the_trace_step_keeps_the_receipt_id_and_the_given_feedback() {
    let db = Db::new();
    let (store, _) = db.store().await;
    let outcome = store
        .store_capture(
            &key(Uuid::new_v4()),
            "name",
            &trace(),
            Some("Bash succeeded."),
            None,
        )
        .await
        .unwrap();
    let steps = store
        .read_trace_steps(&USER.to_string(), "session")
        .await
        .unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].trace_id, outcome.receipt.entry_id);
    assert_eq!(steps[0].session_feedback, "Bash succeeded.");
}

#[tokio::test]
async fn capture_is_supported_only_on_the_relational_store_with_caching() {
    let db = Db::new();
    let (store, _) = db.store().await;
    assert!(SessionManager::new(store as Arc<dyn SessionStore>).supports_capture());
    assert!(
        !SessionManager::new(Arc::new(cognee_session::DisabledSessionStore)).supports_capture()
    );
}
