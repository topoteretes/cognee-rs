#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! LIB-01 integration tests for `remember_entry()` typed-entry dispatch.
//!
//! Covers the six §5 cases from `docs/http-api-v2/tasks/lib-01-remember-entry-facade.md`:
//!   - QA dispatch returns the qa_id and `entry_type == "qa"`.
//!   - QA with optional fields persists via `update_qa`.
//!   - Trace dispatch returns the trace_id and `entry_type == "trace"`.
//!   - Feedback dispatch returns the qa_id on `Ok(true)`.
//!   - Feedback `Ok(false)` produces `Errored` + populated `error`.
//!   - Empty `session_id` returns `ApiError::InvalidArgument`.
//!
//! Inline `InMemorySessionStore` mirrors the prior-art pattern at
//! `crates/delete/src/lib.rs:3565-3580` (no MockSessionStore exists in
//! `cognee-test-utils`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use cognee::api::error::ApiError;
use cognee::api::remember::{RememberStatus, remember_entry};
use cognee_models::{FeedbackEntry, MemoryEntry, QAEntry, TraceEntry};
use cognee_session::{
    SessionError, SessionManager, SessionQAEntry, SessionQAUpdate, SessionStore, SessionTraceStep,
    UsedGraphElementIds,
};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// In-memory SessionStore for the dispatch tests.
//
// Records all create_qa_entry / update_qa_entry / save_trace_step calls so
// the assertions can verify the dispatch reached the expected method with
// the expected arguments. `add_feedback` returns whether to simulate the
// "qa not found" path.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct InMemorySessionStore {
    qa: Mutex<HashMap<String, SessionQAEntry>>,
    qa_updates: Mutex<Vec<(String, SessionQAUpdate)>>,
    trace_steps: Mutex<Vec<(String, String, SessionTraceStep)>>,
    /// When `false`, `update_qa_entry` returns `Ok(false)` (simulates
    /// "QA not found"). Defaults to `true`.
    update_qa_succeeds: Mutex<bool>,
}

impl InMemorySessionStore {
    fn new() -> Self {
        Self {
            qa: Mutex::new(HashMap::new()),
            qa_updates: Mutex::new(Vec::new()),
            trace_steps: Mutex::new(Vec::new()),
            update_qa_succeeds: Mutex::new(true),
        }
    }

    fn set_update_qa_succeeds(&self, ok: bool) {
        *self
            .update_qa_succeeds
            .lock()
            .expect("lock poison is unrecoverable") = ok;
    }

    fn qa_updates_count(&self) -> usize {
        self.qa_updates
            .lock()
            .expect("lock poison is unrecoverable")
            .len()
    }

    fn last_qa_update(&self) -> Option<(String, SessionQAUpdate)> {
        self.qa_updates
            .lock()
            .expect("lock poison is unrecoverable")
            .last()
            .cloned()
    }

    fn last_trace_step(&self) -> Option<(String, String, SessionTraceStep)> {
        self.trace_steps
            .lock()
            .expect("lock poison is unrecoverable")
            .last()
            .cloned()
    }
}

// `SessionQAUpdate` does derive `Clone` (`Default + Clone` per
// `crates/session/src/session_store.rs:17`). The store records each
// update via `clone_update` for symmetry with `SessionTraceStep`'s
// straight `.clone()`.
fn clone_update(u: &SessionQAUpdate) -> SessionQAUpdate {
    u.clone()
}

#[async_trait]
impl SessionStore for InMemorySessionStore {
    async fn create_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        question: &str,
        answer: &str,
        context: Option<&str>,
    ) -> Result<String, SessionError> {
        let qa_id = Uuid::new_v4().to_string();
        let entry = SessionQAEntry {
            id: Uuid::new_v4(),
            session_id: session_id.to_string(),
            user_id: user_id.map(|s| s.to_string()),
            question: question.to_string(),
            answer: answer.to_string(),
            context: context.map(|s| s.to_string()),
            created_at: Utc::now(),
            feedback_text: None,
            feedback_score: None,
            used_graph_element_ids: None,
            used_session_context_ids: None,
            memify_metadata: None,
        };
        self.qa
            .lock()
            .expect("lock poison is unrecoverable")
            .insert(qa_id.clone(), entry);
        Ok(qa_id)
    }

    async fn get_latest_qa_entries(
        &self,
        _session_id: &str,
        _user_id: Option<&str>,
        _last_n: usize,
    ) -> Result<Vec<SessionQAEntry>, SessionError> {
        Ok(vec![])
    }

    async fn get_all_qa_entries(
        &self,
        _session_id: &str,
        _user_id: Option<&str>,
    ) -> Result<Vec<SessionQAEntry>, SessionError> {
        Ok(vec![])
    }

    async fn delete_session(
        &self,
        _session_id: &str,
        _user_id: Option<&str>,
    ) -> Result<bool, SessionError> {
        Ok(true)
    }

    async fn delete_qa_entry(
        &self,
        _session_id: &str,
        _user_id: Option<&str>,
        _qa_id: &str,
    ) -> Result<bool, SessionError> {
        Ok(true)
    }

    async fn prune(&self) -> Result<(), SessionError> {
        Ok(())
    }

    async fn update_qa_entry(
        &self,
        _session_id: &str,
        _user_id: Option<&str>,
        qa_id: &str,
        updates: SessionQAUpdate,
    ) -> Result<bool, SessionError> {
        let succeeds = *self
            .update_qa_succeeds
            .lock()
            .expect("lock poison is unrecoverable");
        self.qa_updates
            .lock()
            .expect("lock poison is unrecoverable")
            .push((qa_id.to_string(), clone_update(&updates)));
        Ok(succeeds)
    }

    async fn save_trace_step(
        &self,
        user_id: &str,
        session_id: &str,
        step: SessionTraceStep,
    ) -> Result<String, SessionError> {
        let trace_id = step.trace_id.clone();
        self.trace_steps
            .lock()
            .expect("lock poison is unrecoverable")
            .push((user_id.to_string(), session_id.to_string(), step));
        Ok(trace_id)
    }

    async fn read_trace_steps(
        &self,
        _user_id: &str,
        _session_id: &str,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        Ok(self
            .trace_steps
            .lock()
            .expect("lock poison is unrecoverable")
            .iter()
            .map(|(_, _, step)| step.clone())
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn make_sm() -> (Arc<InMemorySessionStore>, Arc<SessionManager>) {
    let store = Arc::new(InMemorySessionStore::new());
    let sm = Arc::new(SessionManager::new(store.clone() as Arc<dyn SessionStore>));
    (store, sm)
}

#[tokio::test]
async fn test_qa_entry_dispatch_returns_qa_id() {
    let (store, sm) = make_sm();
    let owner = Uuid::new_v4();

    let entry = MemoryEntry::Qa(QAEntry {
        question: "What is Rust?".into(),
        answer: "A systems programming language.".into(),
        context: "".into(),
        feedback_text: None,
        feedback_score: None,
        used_graph_element_ids: None,
    });

    let result = remember_entry(
        entry,
        "main_dataset",
        None,
        "session-A",
        owner,
        None,
        None,
        None,
        None,
        Some(store.clone() as Arc<dyn SessionStore>),
        Some(sm),
        None,
    )
    .await
    .expect("dispatch must succeed");

    assert_eq!(result.status, RememberStatus::SessionStored);
    assert_eq!(result.entry_type.as_deref(), Some("qa"));
    assert!(
        result.entry_id.is_some(),
        "entry_id must be populated for QA path"
    );
    assert_eq!(
        result.session_ids.as_deref(),
        Some(&["session-A".to_string()][..])
    );
    assert!(result.elapsed_seconds.is_some());
    assert_eq!(result.dataset_name, "main_dataset");
    // No optional fields set → no follow-up update_qa.
    assert_eq!(
        store.qa_updates_count(),
        0,
        "no update_qa expected when no optional fields are set"
    );
}

#[tokio::test]
async fn test_qa_entry_with_optional_fields_persists_via_update_qa() {
    let (store, sm) = make_sm();
    let owner = Uuid::new_v4();

    let used = serde_json::json!({"node_ids": ["n1", "n2"], "edge_ids": ["e1"]});
    let entry = MemoryEntry::Qa(QAEntry {
        question: "Q".into(),
        answer: "A".into(),
        context: "ctx".into(),
        feedback_text: Some("nice".into()),
        feedback_score: Some(4),
        used_graph_element_ids: Some(used),
    });

    let result = remember_entry(
        entry,
        "ds",
        None,
        "sess-1",
        owner,
        None,
        None,
        None,
        None,
        Some(store.clone() as Arc<dyn SessionStore>),
        Some(sm),
        None,
    )
    .await
    .expect("dispatch must succeed");

    assert_eq!(result.status, RememberStatus::SessionStored);
    assert_eq!(result.entry_type.as_deref(), Some("qa"));

    // Exactly one update_qa call, carrying all three optional fields.
    assert_eq!(store.qa_updates_count(), 1);
    let (_qa_id, update) = store.last_qa_update().expect("update must be recorded");
    assert_eq!(
        update.feedback_text.as_ref().and_then(|o| o.as_deref()),
        Some("nice")
    );
    assert_eq!(update.feedback_score.flatten(), Some(4));
    let used_after = update.used_graph_element_ids.flatten();
    let used_after = used_after.expect("used_graph_element_ids must be set");
    assert_eq!(
        used_after.node_ids,
        vec!["n1".to_string(), "n2".to_string()]
    );
    assert_eq!(used_after.edge_ids, vec!["e1".to_string()]);
}

#[tokio::test]
async fn test_trace_entry_dispatch() {
    let (store, sm) = make_sm();
    let owner = Uuid::new_v4();

    let entry = MemoryEntry::Trace(TraceEntry {
        origin_function: "search".into(),
        status: "success".into(),
        method_params: Some(serde_json::json!({"q": "hello"})),
        method_return_value: Some(serde_json::json!({"hits": 3})),
        memory_query: "what?".into(),
        memory_context: "ctx".into(),
        error_message: "".into(),
        generate_feedback_with_llm: false,
    });

    let result = remember_entry(
        entry,
        "ds",
        None,
        "sess-trace",
        owner,
        None,
        None,
        None,
        None,
        Some(store.clone() as Arc<dyn SessionStore>),
        Some(sm),
        None,
    )
    .await
    .expect("dispatch must succeed");

    assert_eq!(result.status, RememberStatus::SessionStored);
    assert_eq!(result.entry_type.as_deref(), Some("trace"));
    let trace_id = result.entry_id.as_ref().expect("entry_id");
    assert!(
        Uuid::parse_str(trace_id).is_ok(),
        "trace_id should be a UUID4 string, got {trace_id:?}"
    );

    let (uid, sid, step) = store.last_trace_step().expect("trace step recorded");
    assert_eq!(uid, owner.to_string());
    assert_eq!(sid, "sess-trace");
    assert_eq!(step.origin_function, "search");
    assert_eq!(step.status, "success");
    assert_eq!(step.memory_query, "what?");
    assert_eq!(step.memory_context, "ctx");
    // Gap 07 parity bump: deterministic fallback is recorded even when
    // `generate_feedback_with_llm` is false (matches Python's
    // `_fallback_agent_trace_feedback`).
    assert_eq!(step.session_feedback, "search succeeded.");
    // method_params dispatched as a json value.
    assert_eq!(step.method_params, serde_json::json!({"q": "hello"}));
}

#[tokio::test]
async fn test_feedback_entry_dispatch_returns_qa_id_on_success() {
    let (store, sm) = make_sm();
    let owner = Uuid::new_v4();

    // Default — update_qa_entry returns Ok(true).
    let entry = MemoryEntry::Feedback(FeedbackEntry {
        qa_id: "qa-existing".into(),
        feedback_text: Some("good".into()),
        feedback_score: Some(5),
    });

    let result = remember_entry(
        entry,
        "ds",
        None,
        "sess-fb",
        owner,
        None,
        None,
        None,
        None,
        Some(store.clone() as Arc<dyn SessionStore>),
        Some(sm),
        None,
    )
    .await
    .expect("dispatch must succeed");

    assert_eq!(result.status, RememberStatus::SessionStored);
    assert_eq!(result.entry_type.as_deref(), Some("feedback"));
    assert_eq!(result.entry_id.as_deref(), Some("qa-existing"));
    assert!(result.error.is_none());
}

#[tokio::test]
async fn test_feedback_entry_returns_errored_when_qa_missing() {
    let (store, sm) = make_sm();
    let owner = Uuid::new_v4();

    // Force update_qa_entry to return Ok(false) — simulates QA not found.
    store.set_update_qa_succeeds(false);

    let entry = MemoryEntry::Feedback(FeedbackEntry {
        qa_id: "qa-missing".into(),
        feedback_text: Some("oops".into()),
        feedback_score: Some(3),
    });

    let result = remember_entry(
        entry,
        "ds",
        None,
        "sess-fb",
        owner,
        None,
        None,
        None,
        None,
        Some(store.clone() as Arc<dyn SessionStore>),
        Some(sm),
        None,
    )
    .await
    .expect("dispatch must surface as Ok with Errored status");

    assert_eq!(result.status, RememberStatus::Errored);
    assert_eq!(result.entry_type.as_deref(), Some("feedback"));
    // Python parity: entry_id is set to the input qa_id even on not-found.
    assert_eq!(result.entry_id.as_deref(), Some("qa-missing"));
    let err = result.error.as_deref().expect("error must be set");
    assert!(err.contains("qa-missing"));
    assert!(err.contains("sess-fb"));
}

#[tokio::test]
async fn test_missing_session_id_returns_error() {
    let (store, sm) = make_sm();
    let owner = Uuid::new_v4();

    let entry = MemoryEntry::Qa(QAEntry {
        question: "q".into(),
        answer: "a".into(),
        context: "".into(),
        feedback_text: None,
        feedback_score: None,
        used_graph_element_ids: None,
    });

    let err = remember_entry(
        entry,
        "ds",
        None,
        "", // empty session_id → 400-class error
        owner,
        None,
        None,
        None,
        None,
        Some(store as Arc<dyn SessionStore>),
        Some(sm),
        None,
    )
    .await
    .expect_err("empty session_id must return Err");

    match err {
        ApiError::InvalidArgument(msg) => {
            assert!(
                msg.contains("session_id"),
                "expected session_id message, got {msg:?}"
            );
        }
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Compile-time sanity: the public types from cognee_models are reachable.
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn _ensure_types_reachable() {
    let _q: QAEntry = QAEntry {
        question: "".into(),
        answer: "".into(),
        context: "".into(),
        feedback_text: None,
        feedback_score: None,
        used_graph_element_ids: None,
    };
    let _t: TraceEntry = TraceEntry {
        origin_function: "".into(),
        status: "success".into(),
        method_params: None,
        method_return_value: None,
        memory_query: "".into(),
        memory_context: "".into(),
        error_message: "".into(),
        generate_feedback_with_llm: false,
    };
    let _f: FeedbackEntry = FeedbackEntry {
        qa_id: "".into(),
        feedback_text: None,
        feedback_score: None,
    };
    // Suppress unused — this fn is intentionally not called.
    let _used: &dyn Fn() = &|| {
        let _ = UsedGraphElementIds::default();
    };
}

/// With session memory switched off (`session.caching`, Python's
/// `CACHING=false`), every typed entry fails with `Disabled` before any
/// other work, as Python's `_dispatch_session_entry` raises "Session cache
/// unavailable" first: no `session_records` row is upserted and no feedback
/// LLM call is made.
#[tokio::test]
async fn test_entries_with_session_memory_disabled_fail_before_any_work() {
    use cognee::database::{connect, initialize};
    use cognee_database::RelationalDb;
    use cognee_llm::Llm;

    let store: Arc<dyn SessionStore> = Arc::new(cognee_session::DisabledSessionStore);
    let sm = Arc::new(SessionManager::new(Arc::clone(&store)));
    let db = connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    initialize(&db).await.expect("initialize schema");
    let db: Arc<dyn RelationalDb> = Arc::new(db);
    let llm = Arc::new(cognee_test_utils::MockLlm::new(vec![
        "generated feedback".to_string(),
    ]));
    let owner = Uuid::new_v4();

    let entries = [
        MemoryEntry::Trace(TraceEntry {
            origin_function: "search".into(),
            status: "success".into(),
            method_params: None,
            method_return_value: Some(serde_json::json!({"hits": 3})),
            memory_query: String::new(),
            memory_context: String::new(),
            error_message: String::new(),
            generate_feedback_with_llm: true,
        }),
        MemoryEntry::Qa(QAEntry {
            question: "Q".into(),
            answer: "A".into(),
            context: String::new(),
            feedback_text: None,
            feedback_score: None,
            used_graph_element_ids: None,
        }),
        MemoryEntry::Feedback(FeedbackEntry {
            qa_id: Uuid::new_v4().to_string(),
            feedback_text: Some("nice".into()),
            feedback_score: Some(5),
        }),
    ];
    for entry in entries {
        let kind = entry.type_str();
        let err = remember_entry(
            entry,
            "ds",
            None,
            "sess-off",
            owner,
            None,
            Some(Arc::clone(&db)),
            None,
            None,
            Some(Arc::clone(&store)),
            Some(Arc::clone(&sm)),
            Some(llm.clone() as Arc<dyn Llm>),
        )
        .await
        .expect_err("a typed entry needs session memory");
        assert!(
            matches!(err, ApiError::Session(SessionError::Disabled)),
            "{kind}: {err:?}"
        );
    }

    assert!(
        db.get_session_row("sess-off", owner, &[], false, 1800)
            .await
            .expect("read session row")
            .is_none(),
        "no session_records row may be upserted"
    );
    // The queued response is still there: the feedback LLM was never called.
    let resp = llm
        .generate(vec![cognee_llm::Message::user("probe")], None)
        .await
        .expect("mock generate");
    assert_eq!(resp.content, "generated feedback");
}

// ---------------------------------------------------------------------------
// Dataset binding (SDK-1884): Python's `_resolve_entry_dataset` /
// `_bind_session_dataset` (`cognee/api/v1/remember/remember.py:539-607`).
// ---------------------------------------------------------------------------

async fn binding_db() -> Arc<dyn cognee_database::RelationalDb> {
    let db = cognee::database::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    cognee::database::initialize(&db)
        .await
        .expect("initialize schema");
    Arc::new(db)
}

fn qa_entry() -> MemoryEntry {
    MemoryEntry::Qa(QAEntry {
        question: "Q".into(),
        answer: "A".into(),
        context: String::new(),
        feedback_text: None,
        feedback_score: None,
        used_graph_element_ids: None,
    })
}

/// One typed QA entry with a relational db (and optionally an ACL).
async fn entry_with_db(
    db: &Arc<dyn cognee_database::RelationalDb>,
    acl: Option<Arc<dyn cognee_database::AclDb>>,
    dataset_name: &str,
    dataset_id: Option<Uuid>,
    session_id: &str,
    owner: Uuid,
) -> Result<cognee::api::remember::RememberResult, ApiError> {
    entry_in_tenant(db, acl, dataset_name, dataset_id, session_id, owner, None).await
}

/// [`entry_with_db`] as a caller acting in `tenant`.
async fn entry_in_tenant(
    db: &Arc<dyn cognee_database::RelationalDb>,
    acl: Option<Arc<dyn cognee_database::AclDb>>,
    dataset_name: &str,
    dataset_id: Option<Uuid>,
    session_id: &str,
    owner: Uuid,
    tenant: Option<Uuid>,
) -> Result<cognee::api::remember::RememberResult, ApiError> {
    let (store, sm) = make_sm();
    remember_entry(
        qa_entry(),
        dataset_name,
        dataset_id,
        session_id,
        owner,
        tenant,
        Some(Arc::clone(db)),
        acl,
        None,
        Some(store as Arc<dyn SessionStore>),
        Some(sm),
        None,
    )
    .await
}

async fn bound_dataset(
    db: &Arc<dyn cognee_database::RelationalDb>,
    session_id: &str,
    owner: Uuid,
) -> Option<Uuid> {
    db.get_session_row(session_id, owner, &[], false, 1800)
        .await
        .expect("read session row")
        .expect("the entry upserts the session row")
        .record
        .dataset_id
        .map(|hex| Uuid::parse_str(&hex).expect("hex dataset id"))
}

/// Scenario: a typed entry on a new session names a dataset that does not
/// exist yet.
/// Expected: the dataset is created for the caller, the session row is bound
/// to it, and the result carries its id and name.
#[tokio::test]
async fn test_entry_binds_session_to_its_dataset() {
    let db = binding_db().await;
    let owner = Uuid::new_v4();

    let result = entry_with_db(&db, None, "notes", None, "sess-bind", owner)
        .await
        .expect("entry stored");

    let dataset_id = result.dataset_id.expect("result carries the dataset id");
    assert_eq!(result.dataset_name, "notes");
    assert_eq!(
        dataset_id,
        cognee_ingestion::generate_dataset_id("notes", owner, None)
    );
    assert_eq!(
        bound_dataset(&db, "sess-bind", owner).await,
        Some(dataset_id)
    );
}

/// Scenario: a session bound to one dataset gets entries naming another
/// dataset, the default name, the binding's own name, and a foreign id.
/// Expected: another name and another id are refused (Python's `ValueError`,
/// `InvalidArgument` here); the default name and the binding's name target
/// the binding, which stays unchanged.
#[tokio::test]
async fn test_entry_on_session_bound_to_other_dataset() {
    let db = binding_db().await;
    let owner = Uuid::new_v4();
    let first = entry_with_db(&db, None, "alpha", None, "sess-bound", owner)
        .await
        .expect("first entry binds");
    let alpha = first.dataset_id.expect("bound dataset");
    let beta = entry_with_db(&db, None, "beta", None, "sess-other", owner)
        .await
        .expect("another session's dataset")
        .dataset_id
        .expect("beta id");

    let err = entry_with_db(&db, None, "beta", None, "sess-bound", owner)
        .await
        .expect_err("another dataset name on a bound session");
    match err {
        ApiError::InvalidArgument(msg) => {
            assert!(
                msg.contains("'sess-bound' is bound to dataset 'alpha', not 'beta'"),
                "{msg}"
            )
        }
        other => panic!("expected InvalidArgument, got {other:?}"),
    }

    let err = entry_with_db(&db, None, "alpha", Some(beta), "sess-bound", owner)
        .await
        .expect_err("another dataset id on a bound session");
    match err {
        ApiError::InvalidArgument(msg) => {
            assert!(
                msg.contains(&format!("is bound to dataset {alpha}, not {beta}")),
                "{msg}"
            )
        }
        other => panic!("expected InvalidArgument, got {other:?}"),
    }

    for name in ["main_dataset", "alpha"] {
        let result = entry_with_db(&db, None, name, None, "sess-bound", owner)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(result.dataset_id, Some(alpha), "{name}");
        assert_eq!(result.dataset_name, "alpha", "{name}");
    }
    let result = entry_with_db(&db, None, "ignored", Some(alpha), "sess-bound", owner)
        .await
        .expect("the binding's own id");
    assert_eq!(result.dataset_id, Some(alpha));
    assert_eq!(bound_dataset(&db, "sess-bound", owner).await, Some(alpha));
}

/// Scenario: an entry names, by id, a dataset the caller may not write: with
/// an ACL (no grant) and without one (another owner's dataset), and an id
/// that names no dataset.
/// Expected: `PermissionDenied` every time, and no session row is bound.
#[tokio::test]
async fn test_entry_refuses_dataset_without_write_permission() {
    use cognee_database::AclDb;
    use cognee_test_utils::MockAclDb;

    let db = binding_db().await;
    let owner = Uuid::new_v4();
    let stranger = Uuid::new_v4();
    let foreign = entry_with_db(&db, None, "theirs", None, "sess-theirs", stranger)
        .await
        .expect("stranger's dataset")
        .dataset_id
        .expect("foreign id");

    let acl: Arc<dyn AclDb> = Arc::new(MockAclDb::new());
    for (label, acl, id) in [
        ("no ACL, other owner", None, foreign),
        ("ACL, no grant", Some(Arc::clone(&acl)), foreign),
        ("no ACL, unknown id", None, Uuid::new_v4()),
        ("ACL, unknown id", Some(Arc::clone(&acl)), Uuid::new_v4()),
    ] {
        let err = entry_with_db(&db, acl, "theirs", Some(id), "sess-denied", owner)
            .await
            .expect_err(label);
        assert!(
            matches!(err, ApiError::PermissionDenied(_)),
            "{label}: {err:?}"
        );
    }
    assert!(
        db.get_session_row("sess-denied", owner, &[], false, 1800)
            .await
            .expect("read session row")
            .is_none(),
        "a refused entry binds nothing"
    );
}

/// Scenario: with an ACL, an entry creates its dataset by name, then a later
/// entry on the bound session resolves the binding by id.
/// Expected: the created dataset is granted to the caller, so the second
/// entry passes the `write` check.
#[tokio::test]
async fn test_entry_with_acl_grants_created_dataset() {
    use cognee_database::AclDb;
    use cognee_test_utils::MockAclDb;

    let db = binding_db().await;
    let mock = Arc::new(MockAclDb::new());
    let acl: Arc<dyn AclDb> = mock.clone();
    let owner = Uuid::new_v4();

    let first = entry_with_db(
        &db,
        Some(Arc::clone(&acl)),
        "acl-ds",
        None,
        "sess-acl",
        owner,
    )
    .await
    .expect("first entry creates and grants");
    let id = first.dataset_id.expect("dataset id");
    assert!(mock.has_grant(owner, id, "write"));

    let second = entry_with_db(&db, Some(acl), "main_dataset", None, "sess-acl", owner)
        .await
        .expect("bound session passes the write check");
    assert_eq!(second.dataset_id, Some(id));
}

/// Scenario: with an ACL, a session is bound to a dataset whose grants are
/// then dropped (the caller lost access), and a later entry names no dataset.
/// Expected: the binding is checked like an explicit id, so the entry is
/// refused with `PermissionDenied` and the binding stays as it was.
#[tokio::test]
async fn test_entry_on_bound_session_after_losing_write_access() {
    use cognee_database::AclDb;
    use cognee_test_utils::MockAclDb;

    let db = binding_db().await;
    let mock = Arc::new(MockAclDb::new());
    let acl: Arc<dyn AclDb> = mock.clone();
    let owner = Uuid::new_v4();

    let id = entry_with_db(
        &db,
        Some(Arc::clone(&acl)),
        "revoked",
        None,
        "sess-revoked",
        owner,
    )
    .await
    .expect("first entry binds")
    .dataset_id
    .expect("dataset id");
    mock.cascade_delete_dataset(id);

    let err = entry_with_db(&db, Some(acl), "main_dataset", None, "sess-revoked", owner)
        .await
        .expect_err("bound dataset no longer writable");
    assert!(matches!(err, ApiError::PermissionDenied(_)), "{err:?}");
    assert_eq!(bound_dataset(&db, "sess-revoked", owner).await, Some(id));
}

/// Scenario: without an ACL, an entry names by id a dataset the caller owns
/// in another tenant (and, the other way round, a dataset of the caller's
/// tenant while it acts outside any tenant).
/// Expected: ownership stands in for the grant only within the caller's
/// tenant, so both are `PermissionDenied` and no session row is bound.
#[tokio::test]
async fn test_entry_refuses_own_dataset_of_another_tenant_without_acl() {
    let db = binding_db().await;
    let owner = Uuid::new_v4();
    let tenant = Uuid::new_v4();
    let in_tenant = entry_in_tenant(&db, None, "tenant-ds", None, "sess-t", owner, Some(tenant))
        .await
        .expect("dataset in the tenant")
        .dataset_id
        .expect("tenant dataset id");
    let untenanted = entry_with_db(&db, None, "own-ds", None, "sess-u", owner)
        .await
        .expect("dataset outside any tenant")
        .dataset_id
        .expect("untenanted dataset id");

    for (label, id, caller_tenant) in [
        ("tenant dataset, no tenant", in_tenant, None),
        ("untenanted dataset, a tenant", untenanted, Some(tenant)),
        (
            "tenant dataset, another tenant",
            in_tenant,
            Some(Uuid::new_v4()),
        ),
    ] {
        let err = entry_in_tenant(&db, None, "x", Some(id), "sess-x", owner, caller_tenant)
            .await
            .expect_err(label);
        assert!(
            matches!(&err, ApiError::PermissionDenied(msg) if msg.contains(&id.to_string())),
            "{label}: {err:?}"
        );
    }
    assert!(
        db.get_session_row("sess-x", owner, &[], false, 1800)
            .await
            .expect("read session row")
            .is_none(),
        "a refused entry binds nothing"
    );

    // The same id in the caller's own tenant is accepted.
    let ok = entry_in_tenant(
        &db,
        None,
        "x",
        Some(in_tenant),
        "sess-x",
        owner,
        Some(tenant),
    )
    .await
    .expect("own dataset in its tenant");
    assert_eq!(ok.dataset_id, Some(in_tenant));
}

/// Scenario: an entry targets a session whose row exists, unbound, but is no
/// longer running (ended before its first entry).
/// Expected: the upsert leaves a non-running row untouched, so the re-read
/// finds no binding and the entry is refused with `InvalidArgument` (Python's
/// `_bind_session_dataset` "cannot be bound"); the row stays unbound.
#[tokio::test]
async fn test_entry_on_ended_unbound_session_cannot_bind() {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    let conn = Arc::new(
        cognee::database::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite"),
    );
    cognee::database::initialize(&conn)
        .await
        .expect("initialize schema");
    let db: Arc<dyn cognee_database::RelationalDb> = conn.clone();
    let owner = Uuid::new_v4();

    db.ensure_and_touch_session("sess-ended", owner, None, None)
        .await
        .expect("unbound session row");
    conn.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        format!(
            "UPDATE session_records SET status = 'completed' \
             WHERE session_id = 'sess-ended' AND user_id = '{}'",
            owner.simple()
        ),
    ))
    .await
    .expect("end the session");

    let err = entry_with_db(&db, None, "late", None, "sess-ended", owner)
        .await
        .expect_err("an ended session cannot be bound");
    match err {
        ApiError::InvalidArgument(msg) => {
            assert!(msg.contains("cannot be bound"), "{msg}")
        }
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
    assert_eq!(
        db.get_session_row("sess-ended", owner, &[], false, 1800)
            .await
            .expect("read session row")
            .expect("row still there")
            .record
            .dataset_id,
        None,
        "the ended session stays unbound"
    );
}

/// Scenario: the plain session write of `remember(data, session_id=…)`
/// resolves its dataset with the public `resolve_session_dataset` and binds
/// with `bind_session_dataset` (SDK-2031), as the multipart HTTP route does.
/// Expected: resolving alone binds nothing; an unbound session named by
/// dataset gets it (created) and is bound once `bind_session_dataset` runs;
/// afterwards the default name follows the binding (`was_bound`), and
/// another name or id is `InvalidArgument` with Python's `ValueError` text.
#[tokio::test]
async fn test_public_session_dataset_resolve_then_bind() {
    use cognee::api::{bind_session_dataset, resolve_session_dataset};

    let db = binding_db().await;
    let owner = Uuid::new_v4();
    let locks = cognee_core::DatasetLocks::default();

    let target = resolve_session_dataset(
        db.as_ref(),
        None,
        &locks,
        "sess-public",
        owner,
        None,
        None,
        "plain",
        None,
    )
    .await
    .expect("resolve an unbound session by name");
    assert!(!target.was_bound);
    assert_eq!(target.dataset.name, "plain");
    assert!(
        db.get_session_row("sess-public", owner, &[], false, 1800)
            .await
            .expect("read session row")
            .is_none(),
        "resolving does not bind"
    );

    bind_session_dataset(
        db.as_ref(),
        "sess-public",
        owner,
        target.dataset.id,
        target.was_bound,
    )
    .await
    .expect("bind");
    assert_eq!(
        bound_dataset(&db, "sess-public", owner).await,
        Some(target.dataset.id)
    );

    let again = resolve_session_dataset(
        db.as_ref(),
        None,
        &locks,
        "sess-public",
        owner,
        None,
        None,
        cognee::config::DEFAULT_DATASET_NAME,
        None,
    )
    .await
    .expect("the default name follows the binding");
    assert!(again.was_bound);
    assert_eq!(again.dataset.id, target.dataset.id);

    let err = resolve_session_dataset(
        db.as_ref(),
        None,
        &locks,
        "sess-public",
        owner,
        None,
        None,
        "other",
        None,
    )
    .await
    .expect_err("another name is refused");
    match err {
        ApiError::InvalidArgument(msg) => assert_eq!(
            msg,
            "Session 'sess-public' is bound to dataset 'plain', not 'other'"
        ),
        other => panic!("expected InvalidArgument, got {other:?}"),
    }

    let foreign = Uuid::new_v4();
    let err = resolve_session_dataset(
        db.as_ref(),
        None,
        &locks,
        "sess-public",
        owner,
        None,
        None,
        "plain",
        Some(foreign),
    )
    .await
    .expect_err("another id is refused");
    match err {
        ApiError::InvalidArgument(msg) => assert_eq!(
            msg,
            format!(
                "Session 'sess-public' is bound to dataset {}, not {foreign}",
                target.dataset.id
            )
        ),
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
}

/// Scenario: an unbound session is addressed by a new dataset name with a dot
/// or a space, through the public resolver and through `remember_entry`.
/// Expected: Python's `check_dataset_name` `ValueError` text as
/// `InvalidArgument`, no dataset is created and the session stays unbound.
#[tokio::test]
async fn test_dataset_name_with_dot_or_space_is_refused_before_create() {
    use cognee::api::resolve_session_dataset;

    let db = binding_db().await;
    let owner = Uuid::new_v4();
    let locks = cognee_core::DatasetLocks::default();

    for name in ["has.dot", "has space"] {
        let err = resolve_session_dataset(
            db.as_ref(),
            None,
            &locks,
            "sess-bad-name",
            owner,
            None,
            None,
            name,
            None,
        )
        .await
        .expect_err("a dotted or spaced name is refused");
        match err {
            ApiError::InvalidArgument(msg) => {
                assert_eq!(msg, "Dataset name cannot contain spaces or dots.")
            }
            other => panic!("expected InvalidArgument, got {other:?}"),
        }

        let err = entry_with_db(&db, None, name, None, "sess-bad-entry", owner)
            .await
            .expect_err("remember_entry refuses it too");
        assert!(matches!(err, ApiError::InvalidArgument(_)), "{err:?}");

        assert!(
            cognee_database::IngestDb::get_dataset_by_name_in_tenant(
                db.as_ref(),
                name,
                owner,
                None
            )
            .await
            .expect("dataset lookup")
            .is_none(),
            "nothing is created for {name:?}"
        );
    }
    assert!(
        db.get_session_row("sess-bad-entry", owner, &[], false, 1800)
            .await
            .expect("read session row")
            .is_none_or(|row| row.record.dataset_id.is_none()),
        "the session stays unbound"
    );
}

/// Scenario: an agent caller (parent set) writes a typed entry, and a plain
/// session write resolves its dataset, each into a dataset name not used yet,
/// with an ACL (SDK-1883).
/// Expected: each created dataset is granted to the owner and to the parent,
/// as Python's `create_authorized_dataset` grants `user.parent_user_id`.
#[tokio::test]
async fn test_created_session_dataset_is_granted_to_the_parent_user() {
    use cognee::api::{remember_entry_with_parent, resolve_session_dataset};
    use cognee_database::AclDb;
    use cognee_test_utils::MockAclDb;

    let db = binding_db().await;
    let mock = Arc::new(MockAclDb::new());
    let acl: Arc<dyn AclDb> = mock.clone();
    let (owner, parent) = (Uuid::new_v4(), Uuid::new_v4());

    let (store, sm) = make_sm();
    let result = remember_entry_with_parent(
        qa_entry(),
        "agent-entry-ds",
        None,
        "sess-agent-entry",
        owner,
        None,
        Some(parent),
        Some(Arc::clone(&db)),
        Some(Arc::clone(&acl)),
        None,
        Some(store as Arc<dyn SessionStore>),
        Some(sm),
        None,
    )
    .await
    .expect("the entry creates and grants");
    let id = result.dataset_id.expect("dataset id");
    for perm in ["read", "write", "delete", "share"] {
        assert!(mock.has_grant(owner, id, perm), "owner {perm}");
        assert!(mock.has_grant(parent, id, perm), "parent {perm}");
    }

    let locks = cognee_core::DatasetLocks::default();
    let target = resolve_session_dataset(
        db.as_ref(),
        Some(acl.as_ref()),
        &locks,
        "sess-agent-plain",
        owner,
        None,
        Some(parent),
        "agent-plain-ds",
        None,
    )
    .await
    .expect("the plain session write creates and grants");
    assert!(mock.has_grant(owner, target.dataset.id, "write"));
    assert!(mock.has_grant(parent, target.dataset.id, "share"));
}

/// Scenario: the parent is set, but the dataset already exists (and is the
/// owner's), or the parent is the owner itself.
/// Expected: an existing dataset's ACL is untouched — the parent gets
/// nothing — and a parent equal to the owner adds no grant.
#[tokio::test]
async fn test_parent_user_is_not_granted_on_an_existing_dataset_or_as_the_owner() {
    use cognee::api::resolve_session_dataset;
    use cognee_database::AclDb;
    use cognee_test_utils::MockAclDb;

    let db = binding_db().await;
    let mock = Arc::new(MockAclDb::new());
    let acl: Arc<dyn AclDb> = mock.clone();
    let (owner, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let locks = cognee_core::DatasetLocks::default();

    // Created without a parent...
    let first = resolve_session_dataset(
        db.as_ref(),
        Some(acl.as_ref()),
        &locks,
        "sess-existing-1",
        owner,
        None,
        None,
        "existing-ds",
        None,
    )
    .await
    .expect("create");
    // ... then resolved again by an agent session: the dataset exists.
    let again = resolve_session_dataset(
        db.as_ref(),
        Some(acl.as_ref()),
        &locks,
        "sess-existing-2",
        owner,
        None,
        Some(parent),
        "existing-ds",
        None,
    )
    .await
    .expect("resolve the existing dataset");
    assert_eq!(again.dataset.id, first.dataset.id);
    assert!(!mock.has_grant(parent, first.dataset.id, "read"));

    // A parent equal to the owner: the owner's four grants only.
    let before = mock.grant_count();
    let own = resolve_session_dataset(
        db.as_ref(),
        Some(acl.as_ref()),
        &locks,
        "sess-self",
        owner,
        None,
        Some(owner),
        "self-ds",
        None,
    )
    .await
    .expect("create");
    assert!(mock.has_grant(owner, own.dataset.id, "write"));
    assert_eq!(mock.grant_count(), before + 4);
}
