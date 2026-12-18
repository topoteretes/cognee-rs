//! Errors of the code graph.

/// Errors raised while running enola, reading its snapshot or writing the
/// code graph.
///
/// The first two mirror Python's `cognee.tasks.code_graph.enola` exceptions;
/// the HTTP status each one carries in Python is
/// [`CodeGraphError::status_code`]. Graph and ledger failures propagate as
/// Python lets the engine's own exception propagate.
#[derive(Debug, thiserror::Error)]
pub enum CodeGraphError {
    /// Python's `EnolaNotInstalledError` (a `CogneeConfigurationError`, HTTP
    /// 500): no enola binary at the configured path or on `PATH`.
    #[error("{0}")]
    EnolaNotInstalled(String),
    /// Python's `EnolaSnapshotError` (a `CogneeSystemError`, HTTP 500): enola
    /// failed, timed out or left no snapshot, or the snapshot is missing,
    /// unreadable, or in a format this reader does not understand.
    #[error("{0}")]
    EnolaSnapshot(String),
    /// A code graph setting is unusable (for example a negative timeout).
    #[error("{0}")]
    InvalidConfig(String),
    /// A code repo data item cannot be loaded: its stored manifest is
    /// unreadable, or the repository directory it points at is gone. Python
    /// raises a `ValueError` (`extract_code_repo_graph`).
    #[error("{0}")]
    InvalidRepoItem(String),
    /// A per-file code data item cannot be loaded: it is not stamped as a
    /// code file, or its stored text is not UTF-8. Python raises a
    /// `ValueError` (`extract_code_files_graph`; a `UnicodeDecodeError` is
    /// one).
    #[error("{0}")]
    InvalidCodeItem(String),
    /// Staging a code file for its enola run failed on the filesystem.
    /// Python lets the `OSError` propagate (`_stage_code_file`).
    #[error("{0}")]
    Staging(String),
    /// The graph database failed a read or write.
    #[error("graph database error: {0}")]
    Graph(#[from] cognee_graph::GraphDBError),
    /// The relational provenance ledger failed a write.
    #[error("provenance ledger error: {0}")]
    Ledger(#[from] cognee_database::DatabaseError),
    /// The embedding engine failed while indexing the code graph's vectors
    /// (`index_vectors`).
    #[error("embedding error: {0}")]
    Embedding(String),
    /// The vector store failed while indexing the code graph's vectors
    /// (`index_vectors`).
    #[error("vector database error: {0}")]
    Vector(String),
    /// A collection of the code graph's vectors holds vectors of another
    /// length than the ones written to it (Python's
    /// `CollectionVectorLengthMismatchError`, HTTP 409). Displays as the
    /// bare message. See [`CodeGraphError::from_vector`].
    #[error(transparent)]
    CollectionVectorLengthMismatch(#[from] cognee_vector::CollectionVectorLengthMismatch),
    /// Reading a dataset's code graph for a CODE search failed. Carries the
    /// underlying error's text: one load is shared by every concurrent
    /// caller ([`crate::query::CodeGraphSnapshotCache`]).
    #[error("code graph snapshot load failed: {0}")]
    SnapshotLoad(String),
}

impl CodeGraphError {
    /// The Python exception class name this error stands for.
    pub fn name(&self) -> &'static str {
        match self {
            Self::EnolaNotInstalled(_) => "EnolaNotInstalledError",
            Self::EnolaSnapshot(_) => "EnolaSnapshotError",
            Self::InvalidConfig(_) => "CogneeConfigurationError",
            Self::InvalidRepoItem(_) | Self::InvalidCodeItem(_) => "ValueError",
            Self::Staging(_) => "OSError",
            Self::Graph(_) | Self::SnapshotLoad(_) => "GraphDatabaseError",
            Self::Ledger(_) => "RelationalDatabaseError",
            Self::Embedding(_) => "EmbeddingException",
            Self::Vector(_) => "VectorDatabaseError",
            Self::CollectionVectorLengthMismatch(_) => {
                cognee_vector::CollectionVectorLengthMismatch::NAME
            }
        }
    }

    /// The HTTP status Python attaches to this error. Every one of them but
    /// a collection of another vector length (409) is a 500 in Python:
    /// `EnolaNotInstalledError` is a configuration error raised while
    /// serving, not a client mistake.
    pub fn status_code(&self) -> u16 {
        match self {
            Self::CollectionVectorLengthMismatch(_) => 409,
            _ => 500,
        }
    }

    /// The code graph's form of a vector store error:
    /// [`Self::CollectionVectorLengthMismatch`] for a collection of another
    /// vector length, [`Self::Vector`] for everything else.
    pub fn from_vector(error: cognee_vector::VectorDBError) -> Self {
        match error.collection_length_mismatch() {
            Some(mismatch) => Self::CollectionVectorLengthMismatch(mismatch),
            None => Self::Vector(error.to_string()),
        }
    }
}

/// Result alias for code graph operations.
pub type CodeGraphResult<T> = Result<T, CodeGraphError>;

#[cfg(test)]
mod tests {
    use super::*;

    /// A store's `DimensionMismatch` is the code graph's typed
    /// `CollectionVectorLengthMismatch`, named and statused as Python's
    /// `CollectionVectorLengthMismatchError` (409); any other store failure
    /// stays `Vector` (500).
    #[test]
    fn from_vector_keeps_the_length_mismatch_typed() {
        let typed = CodeGraphError::from_vector(cognee_vector::VectorDBError::DimensionMismatch {
            collection: "CodeNode_text".to_string(),
            expected: 3,
            actual: 8,
        });
        assert!(
            matches!(&typed, CodeGraphError::CollectionVectorLengthMismatch(m)
                if m.collection == "CodeNode_text" && m.stored == 3 && m.configured == 8),
            "{typed:?}"
        );
        assert_eq!(typed.name(), "CollectionVectorLengthMismatchError");
        assert_eq!(typed.status_code(), 409);

        let other =
            CodeGraphError::from_vector(cognee_vector::VectorDBError::StorageError("down".into()));
        assert!(matches!(&other, CodeGraphError::Vector(_)), "{other:?}");
        assert_eq!(other.name(), "VectorDatabaseError");
        assert_eq!(other.status_code(), 500);
    }
}
