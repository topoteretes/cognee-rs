use thiserror::Error;

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("invalid hybrid search config: {0}")]
    InvalidHybridSearchConfig(String),

    /// The request's `response_schema` is outside the supported subset.
    #[error(transparent)]
    InvalidResponseSchema(#[from] crate::response_schema::ResponseSchemaError),

    #[error("vector error: {0}")]
    VectorError(String),

    /// A collection holds vectors of another length than the query's
    /// (Python's `CollectionVectorLengthMismatchError`, HTTP 409). In a
    /// search of several datasets it fails the whole search, as in Python.
    #[error(transparent)]
    CollectionVectorLengthMismatch(#[from] cognee_vector::CollectionVectorLengthMismatch),

    #[error("graph error: {0}")]
    GraphError(String),

    #[error("llm error: {0}")]
    LlmError(String),

    #[error("embedding error: {0}")]
    EmbeddingError(String),

    #[error("database error: {0}")]
    DatabaseError(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("dataset not found: {0}")]
    DatasetNotFound(String),

    /// The caller asked for at least one dataset it may not read. Mirrors
    /// Python's `PermissionDeniedError` (`get_specific_user_permission_datasets.py:35-38`):
    /// one error for the whole batch, raised whether the id belongs to
    /// someone else or does not exist at all, so a caller cannot probe which
    /// ids are real.
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    /// The request is valid but asks for something Rust does not implement
    /// yet, such as recall's `tools` and `code` scopes (SDK-1537). The
    /// message is shown to the caller as is.
    #[error("{0}")]
    NotSupported(String),

    /// The query's arguments do not fit together, such as a `node_name`
    /// filter the search type cannot apply. Mirrors Python's
    /// `QueryValidationError` (HTTP 422). The message is shown to the caller
    /// as is.
    #[error("{0}")]
    QueryValidation(String),

    /// A `CODE` operation failed: Python's `CodeSearchValidationError`
    /// family, with its stable `error_code` and `error_param`
    /// ([`CodeQueryError::code`](cognee_code_graph::query::CodeQueryError),
    /// `param`). Displays as the bare message. In a search of several
    /// datasets a seed miss ([`CodeQueryError::is_seed_miss`]) is reported
    /// as that dataset's result instead of failing the search.
    #[error(transparent)]
    Code(#[from] cognee_code_graph::query::CodeQueryError),

    #[error("unsupported search type: {0:?}")]
    UnsupportedSearchType(crate::types::SearchType),

    #[error("serialization error: {0}")]
    SerializationError(String),
}

impl From<cognee_vector::VectorDBError> for SearchError {
    fn from(value: cognee_vector::VectorDBError) -> Self {
        match value.collection_length_mismatch() {
            Some(mismatch) => Self::CollectionVectorLengthMismatch(mismatch),
            None => Self::VectorError(value.to_string()),
        }
    }
}

impl From<cognee_graph::GraphDBError> for SearchError {
    fn from(value: cognee_graph::GraphDBError) -> Self {
        Self::GraphError(value.to_string())
    }
}

impl From<cognee_llm::LlmError> for SearchError {
    fn from(value: cognee_llm::LlmError) -> Self {
        Self::LlmError(value.to_string())
    }
}

impl From<cognee_embedding::EmbeddingError> for SearchError {
    fn from(value: cognee_embedding::EmbeddingError) -> Self {
        Self::EmbeddingError(value.to_string())
    }
}

impl From<serde_json::Error> for SearchError {
    fn from(value: serde_json::Error) -> Self {
        Self::SerializationError(value.to_string())
    }
}

impl From<cognee_database::DatabaseError> for SearchError {
    fn from(value: cognee_database::DatabaseError) -> Self {
        Self::DatabaseError(value.to_string())
    }
}

impl From<cognee_session::SessionError> for SearchError {
    fn from(value: cognee_session::SessionError) -> Self {
        Self::DatabaseError(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cognee_vector::{CollectionVectorLengthMismatch, VectorDBError};

    #[test]
    fn a_dimension_mismatch_stays_typed() {
        let error = SearchError::from(VectorDBError::DimensionMismatch {
            collection: "Entity_name".to_string(),
            expected: 3,
            actual: 2,
        });
        match error {
            SearchError::CollectionVectorLengthMismatch(mismatch) => assert_eq!(
                mismatch,
                CollectionVectorLengthMismatch {
                    collection: "Entity_name".to_string(),
                    stored: 3,
                    configured: 2,
                }
            ),
            other => panic!("expected CollectionVectorLengthMismatch, got {other:?}"),
        }
    }

    #[test]
    fn other_vector_errors_stay_text() {
        let error = SearchError::from(VectorDBError::StorageError("down".to_string()));
        assert!(
            matches!(&error, SearchError::VectorError(message) if message == "Storage error: down"),
            "{error:?}"
        );
    }
}
