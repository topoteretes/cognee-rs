#![cfg(feature = "fs")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! `publish_session_summary` over a real (filesystem) session store, a
//! scripted LLM and a recording publisher — port of Python's
//! `tests/unit/modules/session_distillation/test_session_summary.py`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_llm::{GenerationOptions, GenerationResponse, Llm, LlmError, LlmResult, Message};
use cognee_session::{
    FsSessionStore, SESSION_SUMMARY_PROMPT, SessionManager, SessionSummaryPublisher,
    SummaryPublishError, SummaryReplace, latest_session_summary, publish_session_summary,
    session_summary_watermark,
};
use serde_json::{Value, json};
use uuid::Uuid;

const USER: &str = "u";
const SESSION: &str = "s";
const DATASET: &str = "11111111-1111-4111-8111-111111111111";

fn summary(outcome: &str) -> Value {
    json!({
        "goal": "Safe delivery",
        "outcome": outcome,
        "decisions": ["Use a shared transaction to avoid loss"],
        "open_items": ["Run crash recovery test"],
    })
}

/// Answers every structured call with `answer` (or a 402), recording the
/// system and user prompt of each call.
struct ScriptedLlm {
    answer: Mutex<Value>,
    payment_required: Mutex<bool>,
    calls: Mutex<Vec<(String, String)>>,
}

impl ScriptedLlm {
    fn new() -> Self {
        Self {
            answer: Mutex::new(summary("Atomic cursor update implemented")),
            payment_required: Mutex::new(false),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn answer(&self, value: Value) {
        *self.answer.lock().unwrap() = value;
    }
}

#[async_trait]
impl Llm for ScriptedLlm {
    async fn generate(
        &self,
        _messages: Vec<Message>,
        _options: Option<GenerationOptions>,
    ) -> LlmResult<GenerationResponse> {
        Err(LlmError::ApiError("generate is not scripted".to_string()))
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        messages: Vec<Message>,
        _json_schema: &Value,
        _options: Option<GenerationOptions>,
    ) -> LlmResult<Value> {
        let system = messages
            .first()
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let user = messages
            .last()
            .map(|m| m.content.clone())
            .unwrap_or_default();
        self.calls.lock().unwrap().push((system, user));
        if *self.payment_required.lock().unwrap() {
            return Err(LlmError::PaymentRequired("out of credit".to_string()));
        }
        Ok(self.answer.lock().unwrap().clone())
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("scripted")
    }
}

/// Records every add / cognify / replace; each can be scripted to fail.
#[derive(Default)]
struct Publisher {
    data_id: Mutex<Option<Uuid>>,
    adds: Mutex<Vec<(String, Vec<String>)>>,
    cognifies: Mutex<usize>,
    replaces: Mutex<Vec<(Uuid, String)>>,
    fail_cognify: Mutex<bool>,
    fail_replace: Mutex<bool>,
    replace_not_found: Mutex<bool>,
    /// What recall read while a replace ran.
    seen_during_replace: Mutex<Vec<Option<Value>>>,
    manager: Mutex<Option<SessionManager>>,
}

impl Publisher {
    fn adds(&self) -> usize {
        self.adds.lock().unwrap().len()
    }
    fn replaces(&self) -> Vec<(Uuid, String)> {
        self.replaces.lock().unwrap().clone()
    }
}

#[async_trait]
impl SessionSummaryPublisher for Publisher {
    async fn add(
        &self,
        document: String,
        node_set: Vec<String>,
    ) -> Result<Uuid, SummaryPublishError> {
        self.adds.lock().unwrap().push((document, node_set));
        let id = Uuid::new_v4();
        *self.data_id.lock().unwrap() = Some(id);
        Ok(id)
    }

    async fn cognify(&self) -> Result<(), SummaryPublishError> {
        *self.cognifies.lock().unwrap() += 1;
        if *self.fail_cognify.lock().unwrap() {
            return Err(SummaryPublishError::new("offline"));
        }
        Ok(())
    }

    async fn replace(
        &self,
        data_id: Uuid,
        document: String,
    ) -> Result<SummaryReplace, SummaryPublishError> {
        self.replaces.lock().unwrap().push((data_id, document));
        let manager = self.manager.lock().unwrap().clone();
        if let Some(manager) = manager {
            let seen = latest_session_summary(&manager, SESSION, USER)
                .await
                .unwrap();
            self.seen_during_replace.lock().unwrap().push(seen);
        }
        if *self.replace_not_found.lock().unwrap() {
            return Ok(SummaryReplace::NotFound);
        }
        if *self.fail_replace.lock().unwrap() {
            return Err(SummaryPublishError::new("Boom"));
        }
        Ok(SummaryReplace::Replaced)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    manager: SessionManager,
    llm: ScriptedLlm,
    publisher: Publisher,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(Arc::new(FsSessionStore::new(dir.path())))
            .with_auto_feedback(false);
        let fixture = Self {
            _dir: dir,
            manager,
            llm: ScriptedLlm::new(),
            publisher: Publisher::default(),
        };
        fixture.turn("Make outbox delivery safe").await;
        fixture
    }

    async fn turn(&self, question: &str) {
        self.manager
            .save_qa(
                Some(SESSION),
                Some(USER),
                question,
                "done",
                None,
                None,
                None,
            )
            .await
            .unwrap();
    }

    async fn publish(&self) -> Result<bool, cognee_session::SessionSummaryError> {
        publish_session_summary(
            &self.manager,
            &self.llm,
            &self.publisher,
            SESSION,
            USER,
            DATASET,
        )
        .await
    }

    async fn latest(&self) -> Option<Value> {
        latest_session_summary(&self.manager, SESSION, USER)
            .await
            .unwrap()
    }

    async fn state(&self) -> Value {
        session_summary_watermark(DATASET)
            .read_value(&self.manager, Some(SESSION), Some(USER))
            .await
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn publishes_the_summary_document_and_records_its_state() {
    let f = Fixture::new().await;

    assert!(f.publish().await.unwrap());

    let calls = f.llm.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, SESSION_SUMMARY_PROMPT);
    assert_eq!(
        calls[0].1,
        r#"[{"question": "Make outbox delivery safe", "answer": "done"}]"#
    );
    let adds = f.publisher.adds.lock().unwrap().clone();
    assert_eq!(
        adds,
        [(
            "# Session summary (s)\n\nGoal: Safe delivery Outcome: Atomic cursor update implemented \
             Decisions: Use a shared transaction to avoid loss Open items: Run crash recovery test"
                .to_string(),
            vec!["session_summaries".to_string(), "session_learnings:s".to_string()],
        )]
    );
    assert_eq!(*f.publisher.cognifies.lock().unwrap(), 1);

    let state = f.state().await;
    let data_id = f.publisher.data_id.lock().unwrap().unwrap().to_string();
    assert_eq!(state["data_id"], json!(data_id));
    assert_eq!(
        state["summary"],
        summary("Atomic cursor update implemented")
    );
    assert_eq!(state["input_hash"].as_str().unwrap().len(), 64);
    assert!(state["updated_at"].is_string());
    assert_eq!(
        f.latest().await,
        Some(summary("Atomic cursor update implemented"))
    );
}

#[tokio::test]
async fn an_unchanged_session_is_not_summarized_again() {
    let f = Fixture::new().await;
    assert!(f.publish().await.unwrap());

    assert!(!f.publish().await.unwrap());

    assert_eq!(f.llm.calls(), 1);
    assert_eq!(f.publisher.adds(), 1);
    assert!(f.publisher.replaces().is_empty());
}

#[tokio::test]
async fn a_session_without_qa_publishes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let manager = SessionManager::new(Arc::new(FsSessionStore::new(dir.path())));
    let (llm, publisher) = (ScriptedLlm::new(), Publisher::default());

    let published = publish_session_summary(&manager, &llm, &publisher, SESSION, USER, DATASET)
        .await
        .unwrap();

    assert!(!published);
    assert_eq!(llm.calls(), 0);
    assert_eq!(publisher.adds(), 0);
}

#[tokio::test]
async fn retry_after_failed_cognify_updates_the_same_document() {
    let f = Fixture::new().await;
    *f.publisher.fail_cognify.lock().unwrap() = true;
    let error = f.publish().await.unwrap_err();
    assert!(error.to_string().contains("offline"));
    // Only the document id is staged; nothing is published yet.
    assert_eq!(f.latest().await, None);
    assert!(f.state().await["data_id"].is_string());

    *f.publisher.fail_cognify.lock().unwrap() = false;
    assert!(f.publish().await.unwrap());
    assert!(!f.publish().await.unwrap());

    // Nothing is staged: the retry summarizes again, then updates the same
    // document.
    assert_eq!(f.llm.calls(), 2);
    assert_eq!(f.publisher.adds(), 1);
    let first = f.publisher.data_id.lock().unwrap().unwrap();
    assert_eq!(
        f.publisher
            .replaces()
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        [first]
    );
    assert_eq!(
        f.latest().await.unwrap()["open_items"],
        json!(["Run crash recovery test"])
    );
}

#[tokio::test]
async fn a_failed_update_keeps_the_previous_summary() {
    let f = Fixture::new().await;
    assert!(f.publish().await.unwrap());
    f.turn("Add crash recovery test").await;
    f.llm.answer(summary("Recovery test added"));
    *f.publisher.fail_replace.lock().unwrap() = true;

    let error = f.publish().await.unwrap_err();
    assert!(error.to_string().contains("Boom"));
    assert_eq!(
        f.latest().await.unwrap()["outcome"],
        "Atomic cursor update implemented"
    );

    *f.publisher.fail_replace.lock().unwrap() = false;
    assert!(f.publish().await.unwrap());
    assert_eq!(f.latest().await.unwrap()["outcome"], "Recovery test added");
    assert_eq!(f.llm.calls(), 3);
}

#[tokio::test]
async fn recall_shows_the_previous_summary_while_republishing() {
    let f = Fixture::new().await;
    *f.publisher.manager.lock().unwrap() = Some(f.manager.clone());
    assert!(f.publish().await.unwrap());
    f.turn("Add crash recovery test").await;
    f.llm.answer(summary("Recovery test added"));

    assert!(f.publish().await.unwrap());

    let seen = f.publisher.seen_during_replace.lock().unwrap().clone();
    assert_eq!(
        seen[0].as_ref().unwrap()["outcome"],
        "Atomic cursor update implemented"
    );
    assert_eq!(f.latest().await.unwrap()["outcome"], "Recovery test added");
}

#[tokio::test]
async fn a_new_turn_replaces_the_summary_in_place() {
    let f = Fixture::new().await;
    assert!(f.publish().await.unwrap());
    f.turn("Add crash recovery test").await;

    assert!(f.publish().await.unwrap());

    assert_eq!(f.publisher.adds(), 1);
    let replaces = f.publisher.replaces();
    assert_eq!(replaces.len(), 1);
    assert_eq!(Some(replaces[0].0), *f.publisher.data_id.lock().unwrap());
    assert!(replaces[0].1.starts_with("# Session summary (s)\n\n"));
    assert_eq!(f.state().await["data_id"], json!(replaces[0].0.to_string()));
}

#[tokio::test]
async fn a_deleted_summary_document_is_written_again() {
    let f = Fixture::new().await;
    assert!(f.publish().await.unwrap());
    let first = f.publisher.data_id.lock().unwrap().unwrap();
    f.turn("Add crash recovery test").await;
    *f.publisher.replace_not_found.lock().unwrap() = true;

    assert!(f.publish().await.unwrap());

    assert_eq!(f.publisher.adds(), 2);
    let second = f.publisher.data_id.lock().unwrap().unwrap();
    assert_ne!(first, second);
    assert_eq!(f.state().await["data_id"], json!(second.to_string()));
}

#[tokio::test]
async fn an_exhausted_llm_budget_is_reported_as_such() {
    let f = Fixture::new().await;
    *f.llm.payment_required.lock().unwrap() = true;

    let error = f.publish().await.unwrap_err();

    assert!(error.is_budget_exhausted());
    assert_eq!(f.publisher.adds(), 0);
}

#[tokio::test]
async fn the_summary_state_is_kept_per_dataset() {
    let f = Fixture::new().await;
    assert!(f.publish().await.unwrap());

    // Another dataset has no state row yet: the session is summarized for it.
    let other = publish_session_summary(
        &f.manager,
        &f.llm,
        &f.publisher,
        SESSION,
        USER,
        "22222222-2222-4222-8222-222222222222",
    )
    .await
    .unwrap();

    assert!(other);
    assert_eq!(f.publisher.adds(), 2);
}
