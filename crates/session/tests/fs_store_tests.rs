#![cfg(feature = "fs")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]

use std::sync::Arc;

use cognee_session::{FsSessionStore, SessionManager, SessionStore, SessionTraceStep};

fn setup_store(dir: &std::path::Path) -> Arc<FsSessionStore> {
    Arc::new(FsSessionStore::new(dir))
}

#[tokio::test]
async fn create_and_retrieve_qa_entries() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    store
        .create_qa_entry("s1", None, "What is Rust?", "A language.", None)
        .await
        .unwrap();
    store
        .create_qa_entry("s1", None, "Tell me more.", "It is fast.", None)
        .await
        .unwrap();

    let entries = store.get_all_qa_entries("s1", None).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].question, "What is Rust?");
    assert_eq!(entries[1].question, "Tell me more.");
}

#[tokio::test]
async fn get_latest_entries_respects_limit() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    for i in 0..5 {
        store
            .create_qa_entry("s1", None, &format!("q{i}"), &format!("a{i}"), None)
            .await
            .unwrap();
    }

    let entries = store.get_latest_qa_entries("s1", None, 3).await.unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].question, "q2");
    assert_eq!(entries[1].question, "q3");
    assert_eq!(entries[2].question, "q4");
}

#[tokio::test]
async fn entries_isolated_by_session_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    store
        .create_qa_entry("session-a", None, "qa", "aa", None)
        .await
        .unwrap();
    store
        .create_qa_entry("session-b", None, "qb", "ab", None)
        .await
        .unwrap();

    let a = store.get_all_qa_entries("session-a", None).await.unwrap();
    let b = store.get_all_qa_entries("session-b", None).await.unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    assert_eq!(a[0].question, "qa");
    assert_eq!(b[0].question, "qb");
}

#[tokio::test]
async fn entries_isolated_by_user_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    store
        .create_qa_entry("s1", Some("user-1"), "q1", "a1", None)
        .await
        .unwrap();
    store
        .create_qa_entry("s1", Some("user-2"), "q2", "a2", None)
        .await
        .unwrap();

    let u1 = store
        .get_all_qa_entries("s1", Some("user-1"))
        .await
        .unwrap();
    let u2 = store
        .get_all_qa_entries("s1", Some("user-2"))
        .await
        .unwrap();
    assert_eq!(u1.len(), 1);
    assert_eq!(u2.len(), 1);
    assert_eq!(u1[0].question, "q1");
    assert_eq!(u2[0].question, "q2");
}

#[tokio::test]
async fn delete_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    store
        .create_qa_entry("s1", None, "q1", "a1", None)
        .await
        .unwrap();

    assert!(store.delete_session("s1", None).await.unwrap());
    assert!(
        store
            .get_all_qa_entries("s1", None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!store.delete_session("s1", None).await.unwrap());
}

#[tokio::test]
async fn delete_single_qa_entry() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    let id1 = store
        .create_qa_entry("s1", None, "q1", "a1", None)
        .await
        .unwrap();
    let _id2 = store
        .create_qa_entry("s1", None, "q2", "a2", None)
        .await
        .unwrap();

    assert!(store.delete_qa_entry("s1", None, &id1).await.unwrap());

    let entries = store.get_all_qa_entries("s1", None).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].question, "q2");
}

#[tokio::test]
async fn prune_removes_all_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    // Create entries across multiple sessions and users
    store
        .create_qa_entry("s1", Some("user-1"), "q1", "a1", None)
        .await
        .unwrap();
    store
        .create_qa_entry("s1", Some("user-2"), "q2", "a2", None)
        .await
        .unwrap();
    store
        .create_qa_entry("s2", None, "q3", "a3", None)
        .await
        .unwrap();

    // Prune all session data
    store.prune().await.unwrap();

    // Verify all entries are gone
    assert!(
        store
            .get_all_qa_entries("s1", Some("user-1"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .get_all_qa_entries("s1", Some("user-2"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .get_all_qa_entries("s2", None)
            .await
            .unwrap()
            .is_empty()
    );

    // Verify the store is still functional after prune
    store
        .create_qa_entry("s3", None, "q4", "a4", None)
        .await
        .unwrap();
    let entries = store.get_all_qa_entries("s3", None).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].question, "q4");
}

#[tokio::test]
async fn prune_on_empty_store_is_ok() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    // Prune when nothing exists should succeed
    store.prune().await.unwrap();

    // Store remains functional
    store
        .create_qa_entry("s1", None, "q1", "a1", None)
        .await
        .unwrap();
    let entries = store.get_all_qa_entries("s1", None).await.unwrap();
    assert_eq!(entries.len(), 1);
}

#[tokio::test]
async fn session_manager_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    let sm = SessionManager::new(store as Arc<dyn SessionStore>);

    sm.save_qa(Some("s1"), None, "q1", "a1", None, None, None)
        .await
        .unwrap();
    sm.save_qa(Some("s1"), None, "q2", "a2", None, None, None)
        .await
        .unwrap();

    let messages = sm.load_history_messages(Some("s1"), None).await.unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0].content, "q1");
    assert_eq!(messages[1].content, "a1");
    assert_eq!(messages[2].content, "q2");
    assert_eq!(messages[3].content, "a2");
}

// -------------------------------------------------------------------------
// Tests for LIB-02 — agent trace step persistence
// -------------------------------------------------------------------------

fn make_step(trace_id: &str, origin: &str) -> SessionTraceStep {
    SessionTraceStep {
        trace_id: trace_id.to_string(),
        origin_function: origin.to_string(),
        status: "success".to_string(),
        memory_query: "what is rust?".to_string(),
        memory_context: "context blob".to_string(),
        method_params: serde_json::json!({"k": "v"}),
        method_return_value: Some(serde_json::json!({"result": 42})),
        error_message: String::new(),
        session_feedback: "feedback text".to_string(),
    }
}

#[tokio::test]
async fn test_fs_save_and_read_trace_step() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    let step = make_step("trace-1", "memory.search");

    let returned = store
        .save_trace_step("user-a", "sess-1", step.clone())
        .await
        .unwrap();
    assert_eq!(returned, "trace-1");

    let read = store.read_trace_steps("user-a", "sess-1").await.unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].trace_id, "trace-1");
    assert_eq!(read[0].origin_function, "memory.search");
    assert_eq!(read[0].status, "success");
    assert_eq!(read[0].memory_query, "what is rust?");
    assert_eq!(read[0].memory_context, "context blob");
    assert_eq!(read[0].method_params, serde_json::json!({"k": "v"}));
    assert_eq!(
        read[0].method_return_value,
        Some(serde_json::json!({"result": 42}))
    );
    assert_eq!(read[0].error_message, "");
    assert_eq!(read[0].session_feedback, "feedback text");
}

/// `delete_session` erases the session's trace steps and its
/// `{s}.traces.json`, and a session holding only trace steps still existed,
/// as Python's Redis `delete_session` counts the trace list (SDK-2002).
#[tokio::test]
async fn delete_session_erases_trace_steps() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    store
        .save_trace_step("u", "s1", make_step("t1", "fn"))
        .await
        .unwrap();
    store
        .save_trace_step("u", "s2", make_step("t2", "fn"))
        .await
        .unwrap();
    let trace_file = dir.path().join("u").join("s1.traces.json");
    assert!(trace_file.exists());

    assert!(
        store.delete_session("s1", Some("u")).await.unwrap(),
        "a session holding only trace steps existed"
    );
    assert!(store.read_trace_steps("u", "s1").await.unwrap().is_empty());
    assert!(!trace_file.exists(), "the trace file must be removed");
    // Another session's traces stay.
    assert_eq!(store.read_trace_steps("u", "s2").await.unwrap().len(), 1);
    assert!(!store.delete_session("s1", Some("u")).await.unwrap());

    // `None` is the `default` user, whose traces are saved under "default".
    store
        .save_trace_step("default", "s3", make_step("t3", "fn"))
        .await
        .unwrap();
    assert!(store.delete_session("s3", None).await.unwrap());
    assert!(
        store
            .read_trace_steps("default", "s3")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn test_fs_trace_steps_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    for i in 0..3 {
        let step = make_step(&format!("trace-{i}"), "fn");
        store
            .save_trace_step("user-a", "sess-1", step)
            .await
            .unwrap();
    }

    let read = store.read_trace_steps("user-a", "sess-1").await.unwrap();
    assert_eq!(read.len(), 3);
    assert_eq!(read[0].trace_id, "trace-0");
    assert_eq!(read[1].trace_id, "trace-1");
    assert_eq!(read[2].trace_id, "trace-2");
}

#[tokio::test]
async fn test_fs_trace_step_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    store
        .save_trace_step("user-a", "sess-1", make_step("a-1", "fn"))
        .await
        .unwrap();
    store
        .save_trace_step("user-b", "sess-1", make_step("b-1", "fn"))
        .await
        .unwrap();
    store
        .save_trace_step("user-a", "sess-2", make_step("a-2", "fn"))
        .await
        .unwrap();

    let a1 = store.read_trace_steps("user-a", "sess-1").await.unwrap();
    let b1 = store.read_trace_steps("user-b", "sess-1").await.unwrap();
    let a2 = store.read_trace_steps("user-a", "sess-2").await.unwrap();

    assert_eq!(a1.len(), 1);
    assert_eq!(a1[0].trace_id, "a-1");
    assert_eq!(b1.len(), 1);
    assert_eq!(b1[0].trace_id, "b-1");
    assert_eq!(a2.len(), 1);
    assert_eq!(a2[0].trace_id, "a-2");
}

// ── session-context rows ────────────────────────────────────────────────────

fn ctx_row(value: serde_json::Value) -> cognee_session::SessionContextRow {
    match value {
        serde_json::Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn guidance(id: &str, content: &str) -> cognee_session::SessionContextRow {
    ctx_row(serde_json::json!({
        "id": id,
        "kind": "context",
        "section": "rules",
        "content": content,
        "created_at": "2026-10-28T00:00:00+00:00",
    }))
}

#[tokio::test]
async fn context_rows_round_trip_in_insertion_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    store
        .create_session_context_entry("s1", Some("u"), guidance("e1", "first"))
        .await
        .unwrap();
    store
        .create_session_context_entry(
            "s1",
            Some("u"),
            ctx_row(serde_json::json!({"id": "wm", "kind": "wm_state", "done_count": 2})),
        )
        .await
        .unwrap();
    store
        .create_session_context_entry("s1", Some("u"), guidance("e2", "second"))
        .await
        .unwrap();

    let rows = store
        .get_session_context_entries("s1", Some("u"))
        .await
        .unwrap();
    let ids: Vec<_> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["e1", "wm", "e2"]);
    assert_eq!(rows[1]["done_count"], serde_json::json!(2));

    // State rows stay out of the rendered context and out of the Q&A history.
    let active = cognee_session::coerce_active_context_entries(&rows).unwrap();
    assert_eq!(active.len(), 2);
    assert!(
        store
            .get_all_qa_entries("s1", Some("u"))
            .await
            .unwrap()
            .is_empty()
    );
    // Other users and sessions see nothing.
    assert!(
        store
            .get_session_context_entries("s1", Some("other"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .get_session_context_entries("s2", Some("u"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn update_context_row_merges_shallowly() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    store
        .create_session_context_entry("s1", Some("u"), guidance("e1", "first"))
        .await
        .unwrap();

    let merged = store
        .update_session_context_entry(
            "s1",
            Some("u"),
            "e1",
            ctx_row(serde_json::json!({"helpful_count": 3, "content": "updated"})),
        )
        .await
        .unwrap();
    assert!(merged);
    let rows = store
        .get_session_context_entries("s1", Some("u"))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["content"], serde_json::json!("updated"));
    assert_eq!(rows[0]["helpful_count"], serde_json::json!(3));
    assert_eq!(rows[0]["section"], serde_json::json!("rules"));

    let missing = store
        .update_session_context_entry("s1", Some("u"), "nope", guidance("nope", "x"))
        .await
        .unwrap();
    assert!(!missing);
}

#[tokio::test]
async fn watermark_writes_keep_one_row_on_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    let manager = SessionManager::new(store.clone());
    let wm = cognee_session::SESSION_PERSIST_WATERMARK;
    wm.write_count(&manager, Some("s1"), Some("u"), 4)
        .await
        .unwrap();
    wm.write_count(&manager, Some("s1"), Some("u"), 7)
        .await
        .unwrap();
    assert_eq!(
        wm.read_count(&manager, Some("s1"), Some("u"))
            .await
            .unwrap(),
        7
    );
    assert_eq!(
        manager
            .get_session_context_entries(Some("s1"), Some("u"))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn delete_session_removes_context_rows() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    store
        .create_session_context_entry("s1", Some("u"), guidance("e1", "first"))
        .await
        .unwrap();
    store
        .create_session_context_entry("s2", Some("u"), guidance("e1", "other"))
        .await
        .unwrap();

    // A session holding only context rows still existed.
    assert!(store.delete_session("s1", Some("u")).await.unwrap());
    assert!(
        store
            .get_session_context_entries("s1", Some("u"))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .get_session_context_entries("s2", Some("u"))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(!store.delete_session("s1", Some("u")).await.unwrap());

    store.prune().await.unwrap();
    assert!(
        store
            .get_session_context_entries("s2", Some("u"))
            .await
            .unwrap()
            .is_empty()
    );
}

/// The fs store appends like Python's `FsCacheAdapter`; an update targets the
/// first row holding the id.
#[tokio::test]
async fn create_context_row_appends() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    store
        .create_session_context_entry("s1", Some("u"), guidance("e1", "first"))
        .await
        .unwrap();
    store
        .create_session_context_entry("s1", Some("u"), guidance("e1", "again"))
        .await
        .unwrap();
    assert_eq!(
        store
            .get_session_context_entries("s1", Some("u"))
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn delete_session_waits_for_an_in_flight_turn() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(SessionManager::new(setup_store(dir.path())));
    manager
        .save_qa(Some("s1"), Some("turn-user"), "q", "a", None, None, None)
        .await
        .unwrap();

    // A turn in flight holds the session's turn lock.
    let turn = cognee_session::lock_session_turn("turn-user", "s1").await;
    let deleter = Arc::clone(&manager);
    let delete = tokio::spawn(async move {
        deleter
            .delete_session(Some("s1"), Some("turn-user"))
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!delete.is_finished(), "delete must wait for the turn");
    assert_eq!(
        manager
            .get_session(Some("s1"), Some("turn-user"))
            .await
            .unwrap()
            .len(),
        1,
        "the session is intact while the turn runs"
    );

    drop(turn);
    assert!(delete.await.unwrap());
    assert!(
        manager
            .get_session(Some("s1"), Some("turn-user"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn userless_delete_does_not_take_the_turn_lock() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let manager = SessionManager::new(setup_store(dir.path()));
    manager
        .save_qa(Some("s1"), None, "q", "a", None, None, None)
        .await
        .unwrap();
    // Python's session_turn_lock does not lock without a user.
    let _held = cognee_session::lock_session_turn("", "s1").await;
    let deleted = tokio::time::timeout(
        Duration::from_millis(500),
        manager.delete_session(Some("s1"), None),
    )
    .await
    .expect("a userless delete must not wait on a lock")
    .unwrap();
    assert!(deleted);
}

#[tokio::test]
async fn zero_latest_entries_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let manager = SessionManager::new(setup_store(dir.path()));
    manager
        .save_qa(Some("s1"), Some("u"), "q", "a", None, None, None)
        .await
        .unwrap();
    assert!(
        manager
            .get_latest_session_entries(Some("s1"), Some("u"), 0)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn delete_session_does_not_wait_for_another_sessions_turn() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let manager = SessionManager::new(setup_store(dir.path()));
    manager
        .save_qa(Some("s2"), Some("turn-user"), "q", "a", None, None, None)
        .await
        .unwrap();
    let _other_turn = cognee_session::lock_session_turn("turn-user", "s1").await;
    let deleted = tokio::time::timeout(
        Duration::from_millis(500),
        manager.delete_session(Some("s2"), Some("turn-user")),
    )
    .await
    .expect("an unrelated turn must not block the delete")
    .unwrap();
    assert!(deleted);
}

// SDK-1048: the default trace count and newest-n read (the fs store keeps the
// trait defaults).
#[tokio::test]
async fn fs_trace_steps_are_counted_and_read_from_the_tail() {
    let dir = tempfile::tempdir().unwrap();
    let store = cognee_session::FsSessionStore::new(dir.path());
    for i in 0..3 {
        store
            .save_trace_step(
                "u",
                "s",
                cognee_session::SessionTraceStep {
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
    assert_eq!(store.count_trace_steps("u", "s").await.unwrap(), 3);
    let last = store.read_last_trace_steps("u", "s", 2).await.unwrap();
    assert_eq!(last[0].trace_id, "t1");
    assert_eq!(last[1].trace_id, "t2");
}

/// Every regular file under `dir`, recursively.
fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

/// Traversing and absolute user and session ids stay inside the store root
/// on every file kind (Q&A, traces, session context, legacy graph context),
/// and still address their own data (SDK-1999).
#[tokio::test]
async fn traversing_ids_stay_under_the_store_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let store = setup_store(&root);
    let abs_user = tmp.path().join("abs_user");
    let abs_user = abs_user.to_str().unwrap();
    let abs_session = tmp.path().join("abs_session").join("x");
    let abs_session = abs_session.to_str().unwrap();

    // Q&A files.
    for (session, user) in [
        ("../../escape", Some("u")),
        ("s", Some("..")),
        ("s", Some(abs_user)),
        (abs_session, None),
    ] {
        store
            .create_qa_entry(session, user, "q", "a", None)
            .await
            .unwrap();
        let entries = store.get_all_qa_entries(session, user).await.unwrap();
        assert_eq!(
            entries.len(),
            1,
            "{session:?}/{user:?} reads its entry back"
        );
    }

    // Trace files.
    for (user, session) in [("..", "t"), ("u", "../../trace"), (abs_user, "t")] {
        store
            .save_trace_step(user, session, make_step("tr", "f"))
            .await
            .unwrap();
        let steps = store.read_trace_steps(user, session).await.unwrap();
        assert_eq!(steps.len(), 1, "{user:?}/{session:?} reads its step back");
    }

    // Session-context files.
    for (session, user) in [("../../ctx", Some("u")), ("c", Some(".."))] {
        store
            .create_session_context_entry(session, user, guidance("g1", "rule"))
            .await
            .unwrap();
        let rows = store
            .get_session_context_entries(session, user)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{session:?}/{user:?} reads its row back");
    }

    // Deletes must not reach files outside the root: these are what the
    // traversing ids used to resolve to.
    let sentinels = [
        tmp.path().join("_graph_context_x.json"),
        tmp.path().join("x.json"),
        tmp.path().join("x.context.json"),
        tmp.path().join("x.traces.json"),
    ];
    for s in &sentinels {
        std::fs::write(s, "[]").unwrap();
    }
    let deleted = store.delete_session("x", Some("..")).await.unwrap();
    assert!(!deleted, "the encoded user has no session x");
    for s in &sentinels {
        assert!(s.exists(), "{} must survive the delete", s.display());
    }

    for file in files_under(tmp.path()) {
        assert!(
            file.starts_with(&root) || sentinels.contains(&file),
            "{} was written outside the store root",
            file.display()
        );
    }
}

/// A session id cannot name another session's file of another kind: the
/// trace file of `s` is not the Q&A file of `s.traces`, its context file is
/// not the Q&A file of `s.context`, and deleting `X` leaves the Q&A of
/// `_graph_context_X` alone (SDK-1999).
#[tokio::test]
async fn session_files_do_not_alias_across_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());
    let u = Some("u");

    store
        .save_trace_step("u", "s", make_step("tr", "f"))
        .await
        .unwrap();
    store.delete_session("s.traces", u).await.unwrap();
    assert_eq!(store.read_trace_steps("u", "s").await.unwrap().len(), 1);

    store
        .create_session_context_entry("s", u, guidance("g1", "rule"))
        .await
        .unwrap();
    assert!(
        store
            .get_all_qa_entries("s.context", u)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .get_session_context_entries("s", u)
            .await
            .unwrap()
            .len(),
        1
    );

    store
        .create_qa_entry("_graph_context_X", u, "q", "a", None)
        .await
        .unwrap();
    store.delete_session("X", u).await.unwrap();
    assert_eq!(
        store
            .get_all_qa_entries("_graph_context_X", u)
            .await
            .unwrap()
            .len(),
        1
    );

    // An ordinary id keeps the plain layout.
    store.create_qa_entry("s", u, "q", "a", None).await.unwrap();
    assert!(dir.path().join("u").join("s.json").exists());
    assert!(dir.path().join("u").join("s.traces.json").exists());
    assert!(dir.path().join("u").join("s.context.json").exists());
}

/// Session and user ids that were valid Unix file names before the
/// containment fix (`chat:42`, ISO timestamps) keep their plain file names,
/// so a session written by an older release is still found (SDK-1999).
#[cfg(unix)]
#[tokio::test]
async fn unix_valid_ids_keep_their_file_names() {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_store(dir.path());

    store
        .create_qa_entry("chat:42", Some("u"), "q", "a", None)
        .await
        .unwrap();
    store
        .create_qa_entry("2026-12-08T10:00", Some("team:7"), "q", "a", None)
        .await
        .unwrap();
    assert!(dir.path().join("u").join("chat:42.json").exists());
    assert!(
        dir.path()
            .join("team:7")
            .join("2026-12-08T10:00.json")
            .exists()
    );

    // A file an older release wrote at the plain path is read back.
    std::fs::copy(
        dir.path().join("u").join("chat:42.json"),
        dir.path().join("u").join("con.json"),
    )
    .unwrap();
    assert_eq!(
        store
            .get_all_qa_entries("con", Some("u"))
            .await
            .unwrap()
            .len(),
        1
    );
}
