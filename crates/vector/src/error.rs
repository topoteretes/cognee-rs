use thiserror::Error;

/// Error type for vector database operations.
#[derive(Error, Debug)]
pub enum VectorDBError {
    /// The requested collection does not exist.
    #[error("Collection not found: {0}")]
    CollectionNotFound(String),

    /// A collection with the given name already exists.
    #[error("Collection already exists: {0}")]
    CollectionExists(String),

    /// A vector's length does not match the length the collection stores.
    ///
    /// The carrier of Python's `CollectionVectorLengthMismatchError`: read it
    /// as a [`CollectionVectorLengthMismatch`](crate::CollectionVectorLengthMismatch)
    /// through [`VectorDBError::collection_length_mismatch`].
    #[error("Dimension mismatch in collection '{collection}': expected {expected}, got {actual}")]
    DimensionMismatch {
        /// Collection name.
        collection: String,
        /// The length of the vectors the collection stores.
        expected: usize,
        /// The length of the vector it was asked to take (a query's or a
        /// written point's).
        actual: usize,
    },

    /// A generic storage-level error.
    #[error("Storage error: {0}")]
    StorageError(String),

    /// An I/O error occurred.
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    /// A serialization or deserialization error occurred.
    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),

    /// The embedded store is already open: by another live engine in this
    /// process, or by another process (its lock file is held). Refused
    /// before anything is opened; see [`cognee_utils::store_claim`].
    #[error(transparent)]
    StoreInUse(#[from] cognee_utils::StoreInUse),
}

/// Convenience `Result` alias for vector database operations.
pub type VectorDBResult<T> = Result<T, VectorDBError>;
