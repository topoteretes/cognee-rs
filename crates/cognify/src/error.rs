//! Error types for the cognify pipeline.

use thiserror::Error;

use crate::failure::FailureReport;

#[derive(Debug, Error)]
pub enum CognifyError {
    #[error("Configuration error: {0}")]
    ConfigError(String),

    /// Strict ontology mode over an ontology with no classes or individuals
    /// (Python's `EmptyOntologyInStrictModeError`): refused before any work,
    /// because strict mode would drop every extracted entity.
    #[error("{0}")]
    EmptyOntologyInStrictMode(String),

    #[error("Chunking error: {0}")]
    ChunkingError(String),

    #[error("Graph extraction error: {0}")]
    GraphExtractionError(String),

    #[error("Summarization error: {0}")]
    SummarizationError(String),

    #[error("Storage error: {0}")]
    StorageError(String),

    #[error("LLM error: {0}")]
    LlmError(String),

    /// The LLM provider rejected the call because the budget is exhausted
    /// (HTTP 402, [`cognee_llm::LlmError::PaymentRequired`]). Kept apart from
    /// [`Self::LlmError`] so callers such as the improve orchestrator can stop
    /// on it without matching on text (Python's `LLMPaymentRequiredError`).
    #[error("LLM payment required: {0}")]
    PaymentRequired(String),

    #[error("Fact extraction error: {0}")]
    FactExtractionError(String),

    #[error("Graph database query failed: {0}")]
    GraphDatabaseError(String),

    #[error("Failed to store graph: {0}")]
    GraphStorageError(String),

    #[error("Embedding generation error: {0}")]
    EmbeddingError(String),

    #[error("Vector database error: {0}")]
    VectorDBError(String),

    /// A collection holds vectors of another length than the ones a write
    /// gave it (Python's `CollectionVectorLengthMismatchError`, HTTP 409).
    /// Kept apart from [`Self::VectorDBError`] so the HTTP layer can answer
    /// it with its remediation; see [`Self::from_vector`]. Displays as the
    /// bare message, as Python's `str(error)`.
    #[error(transparent)]
    CollectionVectorLengthMismatch(#[from] cognee_vector::CollectionVectorLengthMismatch),

    #[error("Dataset resolution error: {0}")]
    DatasetResolutionError(String),

    #[error("Database error: {0}")]
    DatabaseError(String),

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("Unsupported document type: {0}")]
    UnsupportedDocumentType(String),

    #[error("Task context build failed: {0}")]
    ContextBuild(String),

    #[error("Pipeline execution failed: {0}")]
    Execute(String),

    /// The run collected one or more stage failures and the configured
    /// failure policy judged them fatal. The report carries which chunks and
    /// which files failed, which stage produced each failure, and the error
    /// text — plus a total count when the entry list was capped.
    ///
    /// Boxed to keep [`CognifyError`] small (clippy's `result_large_err`).
    #[error("cognify run failed: {report}")]
    RunFailed { report: Box<FailureReport> },

    /// A data item no route accepts (see [`crate::routing`]).
    #[error(transparent)]
    Route(#[from] crate::routing::CognifyRouteError),

    /// The CODE_REPO route failed: enola, its snapshot, the repo item, or the
    /// code graph write. Kept typed so callers can read Python's exception
    /// name and status ([`cognee_code_graph::CodeGraphError::name`]).
    #[error(transparent)]
    CodeGraph(#[from] cognee_code_graph::CodeGraphError),

    #[error("Output type mismatch: expected {expected}, got {actual}")]
    OutputTypeMismatch {
        expected: &'static str,
        actual: &'static str,
    },
}

impl CognifyError {
    /// The cognify-side form of an LLM error: [`Self::PaymentRequired`] for an
    /// exhausted budget, [`Self::LlmError`] for everything else.
    pub fn from_llm(error: cognee_llm::LlmError) -> Self {
        match error {
            cognee_llm::LlmError::PaymentRequired(message) => Self::PaymentRequired(message),
            other => Self::LlmError(other.to_string()),
        }
    }

    /// The cognify-side form of a vector store error:
    /// [`Self::CollectionVectorLengthMismatch`] for a collection of another
    /// vector length, [`Self::VectorDBError`] for everything else.
    pub fn from_vector(error: cognee_vector::VectorDBError) -> Self {
        match error.collection_length_mismatch() {
            Some(mismatch) => Self::CollectionVectorLengthMismatch(mismatch),
            None => Self::VectorDBError(error.to_string()),
        }
    }

    /// [`Self::from_llm`] for the extractors that report their LLM failures
    /// as [`Self::FactExtractionError`]: an exhausted budget stays typed.
    pub fn from_fact_extraction_llm(error: cognee_llm::LlmError) -> Self {
        match error {
            cognee_llm::LlmError::PaymentRequired(message) => Self::PaymentRequired(message),
            other => Self::FactExtractionError(other.to_string()),
        }
    }

    /// What became of each data item of a run that failed on its items
    /// ([`Self::RunFailed`]), in input order: see
    /// [`FailureReport::item_outcomes`]. `None` for every other error, which
    /// names no item.
    pub fn item_outcomes(&self) -> Option<&[crate::pipeline::ItemOutcome]> {
        match self {
            Self::RunFailed { report } => Some(report.item_outcomes()),
            _ => None,
        }
    }

    /// The collection of another vector length this error reports, if any:
    /// the typed [`Self::CollectionVectorLengthMismatch`], the code graph's
    /// own ([`cognee_code_graph::CodeGraphError::CollectionVectorLengthMismatch`]),
    /// or the first one among the failures a failed run's report collected.
    pub fn collection_length_mismatch(
        &self,
    ) -> Option<&cognee_vector::CollectionVectorLengthMismatch> {
        match self {
            Self::CollectionVectorLengthMismatch(mismatch) => Some(mismatch),
            Self::CodeGraph(cognee_code_graph::CodeGraphError::CollectionVectorLengthMismatch(
                mismatch,
            )) => Some(mismatch),
            Self::RunFailed { report } => report.collection_length_mismatch(),
            _ => None,
        }
    }

    /// Whether this error signals an exhausted LLM budget: the typed
    /// [`Self::PaymentRequired`], or a run that failed with a budget failure
    /// among the ones its report collected.
    pub fn is_budget_exhausted(&self) -> bool {
        match self {
            Self::PaymentRequired(_) => true,
            Self::RunFailed { report } => report.budget_exhausted(),
            _ => false,
        }
    }
}

/// Convert GraphDBError to CognifyError
impl From<cognee_graph::GraphDBError> for CognifyError {
    fn from(err: cognee_graph::GraphDBError) -> Self {
        CognifyError::GraphDatabaseError(err.to_string())
    }
}

/// Convert a graph-backend failure into a cognify error.
///
/// Folded into the existing [`CognifyError::GraphExtractionError`] rather than
/// given a variant of its own: to everything above the seam a backend failure
/// *is* a graph-extraction failure, and the backend name is already in the
/// message.
impl From<crate::graph_backend::GraphBackendError> for CognifyError {
    fn from(err: crate::graph_backend::GraphBackendError) -> Self {
        CognifyError::GraphExtractionError(err.to_string())
    }
}

/// Convert cognee_database::DatabaseError to CognifyError
impl From<cognee_database::DatabaseError> for CognifyError {
    fn from(err: cognee_database::DatabaseError) -> Self {
        CognifyError::DatabaseError(err.to_string())
    }
}
