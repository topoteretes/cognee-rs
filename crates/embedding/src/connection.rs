//! The embedding connection test: one tiny embed that proves an engine is
//! reachable and configured before a pipeline writes anything that depends on
//! it.
//!
//! Port of Python's `test_embedding_connection`
//! (`cognee/infrastructure/llm/utils.py`) and of the embeddings half of
//! `setup_and_check_environment`
//! (`cognee/modules/pipelines/layers/setup_and_check_environment.py`): embed
//! `["test"]` under a 30 s timeout, refuse an empty answer, and remember a
//! success so the probe runs once.
//!
//! Two deliberate differences from Python:
//!
//! - A success is remembered per engine instance, not by one process-wide
//!   flag. One Rust process can hold several engines (a binding with several
//!   handles, a server with per-tenant components); a flag would let a
//!   working engine vouch for a broken one. For a process with one engine,
//!   as Python has, it is the same "once per process".
//! - A vector whose width differs from the engine's declared
//!   [`EmbeddingEngine::dimension`] fails the probe. Python's
//!   `determine_embedding_dimensions` instead adopts the detected width when
//!   `EMBEDDING_DIMENSIONS` is unset; a Rust engine's width is fixed when it
//!   is built and the vector stores are sized from it, so the first vector
//!   write would be refused anyway.
//!
//! Whether to probe at all (`skip_connection_test`) is the caller's decision:
//! this module reads no configuration.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use thiserror::Error;

use crate::engine::EmbeddingEngine;
use crate::error::EmbeddingError;

/// How long the probe waits for the engine (Python's
/// `CONNECTION_TEST_TIMEOUT_SECONDS`).
pub const CONNECTION_TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The text the probe embeds (Python embeds `["test"]`).
const PROBE_TEXT: &str = "test";

/// The hint every probe failure ends with, as Python's messages do.
const SKIP_HINT: &str = "Set COGNEE_SKIP_CONNECTION_TEST=true to bypass this check.";

/// Why the embedding connection test failed.
#[derive(Debug, Error)]
pub enum EmbeddingConnectionError {
    /// The engine did not answer within the timeout.
    #[error(
        "Embedding connection test timed out after {}s. Check that your embedding \
         endpoint is reachable. {SKIP_HINT}",
        .0.as_secs()
    )]
    Timeout(Duration),

    /// The engine returned an error.
    #[error("Connection to the embedding engine could not be established: {0}. {SKIP_HINT}")]
    Failed(#[source] EmbeddingError),

    /// The engine answered without a vector (Python's "Embedding test did
    /// not return a valid vector.").
    #[error("Embedding test did not return a valid vector. {SKIP_HINT}")]
    EmptyVector,

    /// The vector is not as wide as the engine says its vectors are.
    #[error(
        "Embedding connection test returned a {actual}-dimensional vector, but the \
         embedding engine is configured for {expected} dimensions. Set \
         EMBEDDING_DIMENSIONS to the model's width. {SKIP_HINT}"
    )]
    DimensionMismatch { expected: usize, actual: usize },
}

/// Embed one tiny text through `engine` and return the vector's width.
///
/// # Errors
///
/// [`EmbeddingConnectionError`] when the engine errors, does not answer
/// within `timeout`, answers without a vector, or answers with a vector
/// whose width differs from [`EmbeddingEngine::dimension`]. The last one is
/// a deliberate difference from Python, which adopts the detected width: a
/// Rust engine's width is fixed when it is built and the vector stores
/// refuse vectors of another width, so the probe reports it up front.
pub async fn test_embedding_connection(
    engine: &dyn EmbeddingEngine,
    timeout: Duration,
) -> Result<usize, EmbeddingConnectionError> {
    tracing::info!("Testing connection to Embedding endpoint...");
    let vectors = tokio::time::timeout(timeout, engine.embed(&[PROBE_TEXT]))
        .await
        .map_err(|_| EmbeddingConnectionError::Timeout(timeout))?
        .map_err(EmbeddingConnectionError::Failed)?;
    let width = vectors
        .first()
        .map(Vec::len)
        .filter(|width| *width > 0)
        .ok_or(EmbeddingConnectionError::EmptyVector)?;
    let expected = engine.dimension();
    if width != expected {
        return Err(EmbeddingConnectionError::DimensionMismatch {
            expected,
            actual: width,
        });
    }
    Ok(width)
}

/// Remembers which engines passed the connection test, so each is probed
/// once (Python's `_embeddings_checked`, recorded only on success).
///
/// Engines are held weakly, so the record never keeps an engine alive.
/// Entries of dropped engines are pruned on every lookup, so a later engine
/// allocated at the same address is never mistaken for a dropped one.
#[derive(Debug, Default)]
pub struct EmbeddingConnectionCheck {
    checked: Mutex<Vec<Weak<dyn EmbeddingEngine>>>,
}

static GLOBAL: EmbeddingConnectionCheck = EmbeddingConnectionCheck::new();

impl EmbeddingConnectionCheck {
    /// An empty record.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            checked: Mutex::new(Vec::new()),
        }
    }

    /// The process-wide record.
    #[must_use]
    pub fn global() -> &'static Self {
        &GLOBAL
    }

    /// Whether `engine` already passed the test. Prunes dropped engines.
    #[must_use]
    pub fn is_checked(&self, engine: &Arc<dyn EmbeddingEngine>) -> bool {
        let target = Arc::downgrade(engine);
        #[allow(clippy::unwrap_used, reason = "lock poison is unrecoverable")]
        let mut checked = self.checked.lock().unwrap(); // lock poison is unrecoverable
        checked.retain(|seen| seen.strong_count() > 0);
        checked.iter().any(|seen| Weak::ptr_eq(seen, &target))
    }

    /// Probe `engine` unless it already passed, and remember a success.
    /// Returns whether a probe ran. Concurrent first calls may both probe;
    /// the probe is idempotent.
    ///
    /// # Errors
    ///
    /// The [`EmbeddingConnectionError`] of a failed probe; nothing is
    /// remembered then, so the next call probes again.
    pub async fn ensure(
        &self,
        engine: &Arc<dyn EmbeddingEngine>,
        timeout: Duration,
    ) -> Result<bool, EmbeddingConnectionError> {
        if self.is_checked(engine) {
            return Ok(false);
        }
        let width = test_embedding_connection(engine.as_ref(), timeout).await?;
        tracing::debug!(dimensions = width, "embedding connection test passed");
        #[allow(clippy::unwrap_used, reason = "lock poison is unrecoverable")]
        let mut checked = self.checked.lock().unwrap(); // lock poison is unrecoverable
        checked.retain(|seen| seen.strong_count() > 0);
        let target = Arc::downgrade(engine);
        if !checked.iter().any(|seen| Weak::ptr_eq(seen, &target)) {
            checked.push(target);
        }
        Ok(true)
    }
}

#[cfg(test)]
impl EmbeddingConnectionCheck {
    /// The number of remembered entries, dropped engines included.
    fn len(&self) -> usize {
        self.checked
            .lock()
            .map(|checked| checked.len())
            .unwrap_or(0)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::*;
    use crate::error::EmbeddingResult;

    /// Answers with `width`-wide vectors (none when `width` is 0), or fails
    /// while `fail` is set; counts its calls.
    struct Probe {
        width: usize,
        declared: usize,
        fail: std::sync::atomic::AtomicBool,
        calls: AtomicUsize,
        delay: Option<Duration>,
    }

    impl Probe {
        fn new(width: usize, declared: usize) -> Self {
            Self {
                width,
                declared,
                fail: std::sync::atomic::AtomicBool::new(false),
                calls: AtomicUsize::new(0),
                delay: None,
            }
        }
    }

    #[async_trait]
    impl EmbeddingEngine for Probe {
        async fn embed(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(EmbeddingError::HttpError("connection refused".into()));
            }
            if self.width == 0 {
                return Ok(Vec::new());
            }
            Ok(texts.iter().map(|_| vec![0.5; self.width]).collect())
        }
        fn dimension(&self) -> usize {
            self.declared
        }
        fn batch_size(&self) -> usize {
            8
        }
        fn max_sequence_length(&self) -> usize {
            512
        }
    }

    #[tokio::test]
    async fn the_probe_returns_the_vector_width() {
        // py: test_embedding_connection_returns_detected_dimensions
        let engine = Probe::new(4, 4);
        let width = test_embedding_connection(&engine, CONNECTION_TEST_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(width, 4);
        assert_eq!(engine.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_engine_error_fails_the_probe() {
        let engine = Probe::new(4, 4);
        engine.fail.store(true, Ordering::SeqCst);
        let error = test_embedding_connection(&engine, CONNECTION_TEST_TIMEOUT)
            .await
            .unwrap_err();
        assert!(
            matches!(error, EmbeddingConnectionError::Failed(_)),
            "{error:?}"
        );
        assert!(error.to_string().contains("COGNEE_SKIP_CONNECTION_TEST"));
    }

    #[tokio::test]
    async fn an_empty_answer_fails_the_probe() {
        // py: "Embedding test did not return a valid vector."
        let error = test_embedding_connection(&Probe::new(0, 4), CONNECTION_TEST_TIMEOUT)
            .await
            .unwrap_err();
        assert!(
            matches!(error, EmbeddingConnectionError::EmptyVector),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_vector_of_another_width_fails_the_probe() {
        let error = test_embedding_connection(&Probe::new(3, 4), CONNECTION_TEST_TIMEOUT)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                EmbeddingConnectionError::DimensionMismatch {
                    expected: 4,
                    actual: 3
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_silent_engine_times_out() {
        let mut engine = Probe::new(4, 4);
        engine.delay = Some(Duration::from_secs(30));
        let timeout = Duration::from_millis(20);
        let error = test_embedding_connection(&engine, timeout)
            .await
            .unwrap_err();
        assert!(
            matches!(error, EmbeddingConnectionError::Timeout(t) if t == timeout),
            "{error:?}"
        );
        assert!(error.to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn a_success_is_remembered_and_a_failure_is_not() {
        // py: _embeddings_checked is set only after a successful probe.
        let check = EmbeddingConnectionCheck::new();
        let probe = Arc::new(Probe::new(4, 4));
        probe.fail.store(true, Ordering::SeqCst);
        let engine: Arc<dyn EmbeddingEngine> = Arc::clone(&probe) as Arc<dyn EmbeddingEngine>;

        assert!(
            check
                .ensure(&engine, CONNECTION_TEST_TIMEOUT)
                .await
                .is_err()
        );
        assert!(!check.is_checked(&engine));
        probe.fail.store(false, Ordering::SeqCst);
        assert!(
            check
                .ensure(&engine, CONNECTION_TEST_TIMEOUT)
                .await
                .unwrap()
        );
        assert!(
            !check
                .ensure(&engine, CONNECTION_TEST_TIMEOUT)
                .await
                .unwrap()
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);

        // Another engine is probed on its own.
        let other: Arc<dyn EmbeddingEngine> = Arc::new(Probe::new(4, 4));
        assert!(!check.is_checked(&other));
        assert!(check.ensure(&other, CONNECTION_TEST_TIMEOUT).await.unwrap());
    }

    #[tokio::test]
    async fn a_dropped_engine_is_pruned() {
        let check = EmbeddingConnectionCheck::new();
        let dropped: Arc<dyn EmbeddingEngine> = Arc::new(Probe::new(4, 4));
        assert!(
            check
                .ensure(&dropped, CONNECTION_TEST_TIMEOUT)
                .await
                .unwrap()
        );
        drop(dropped);
        assert_eq!(check.len(), 1);

        // A lookup of any engine, and a failed probe, prune it.
        let live: Arc<dyn EmbeddingEngine> = Arc::new(Probe::new(4, 4));
        assert!(!check.is_checked(&live));
        assert_eq!(check.len(), 0);

        let dropped: Arc<dyn EmbeddingEngine> = Arc::new(Probe::new(4, 4));
        assert!(
            check
                .ensure(&dropped, CONNECTION_TEST_TIMEOUT)
                .await
                .unwrap()
        );
        drop(dropped);
        let failing = Arc::new(Probe::new(4, 4));
        failing.fail.store(true, Ordering::SeqCst);
        let failing: Arc<dyn EmbeddingEngine> = failing;
        assert!(
            check
                .ensure(&failing, CONNECTION_TEST_TIMEOUT)
                .await
                .is_err()
        );
        assert_eq!(check.len(), 0);
    }
}
