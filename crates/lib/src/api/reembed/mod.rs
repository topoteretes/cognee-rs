//! Re-embed a dataset's stored vectors with the configured embedding model.
//! Port of Python's `cognee/modules/data/methods/reembed_dataset.py`
//! (SDK-1731, SDK-2172).

pub mod collections;

use cognee_embedding::EmbeddingError;
use cognee_vector::VectorDBError;
use thiserror::Error;
use uuid::Uuid;

use crate::ComponentError;

/// Why a re-embed was refused or did not finish.
#[derive(Debug, Error)]
pub enum ReembedError {
    /// Backend access control is off, so every dataset shares one vector
    /// store (Python's `CogneeValidationError`).
    #[error(
        "A single dataset cannot be re-embedded with backend access control off: every \
         dataset shares one vector store."
    )]
    AccessControlOff,

    /// The dataset has truth-subspace centroids, which are computed from its
    /// vectors and not rebuilt (Python's `CogneeValidationError`).
    #[error(
        "Dataset {dataset_id} has a truth subspace (improve() built it from session \
         learnings). It is computed from the dataset's vectors and re-embedding does not \
         rebuild it, so the dataset was not changed."
    )]
    TruthSubspace {
        /// The dataset refused.
        dataset_id: Uuid,
    },

    /// An unfinished re-embed of the dataset used another model (Python's
    /// `CogneeValidationError`).
    #[error(
        "Dataset {dataset_id} has an unfinished re-embed with '{model}' ({dimensions} \
         dimensions). Finish it with that model before re-embedding with another one."
    )]
    UnfinishedWithAnotherModel {
        /// The dataset refused.
        dataset_id: Uuid,
        /// The model the unfinished re-embed moves the dataset to.
        model: String,
        /// That model's width.
        dimensions: u64,
    },

    /// A collection holds a row that was not embedded from its own `text`
    /// (Python's `CollectionNotReembeddableError`, HTTP 422).
    #[error(
        "Row {data_point_id} of collection '{collection}' has no text in its payload, so its \
         vector cannot be computed again from the store. No collection was changed."
    )]
    CollectionNotReembeddable {
        /// The collection's name (`<Type>_<field>`).
        collection: String,
        /// The row without text.
        data_point_id: Uuid,
    },

    /// Rows were written to a collection while it was being replaced
    /// (Python's `CogneeSystemError`).
    #[error(
        "Collection '{collection}' holds {rows} row(s) its staging collection lacks, so \
         something is writing to it. It was not changed; run the re-embed again when nothing \
         else uses the store."
    )]
    CollectionInUse {
        /// The collection's name.
        collection: String,
        /// How many rows its staging collection lacks.
        rows: usize,
    },

    /// A name a store listed that is not `<data_type>_<field>`.
    #[error("'{0}' is not a collection name (<data_type>_<field>)")]
    NotACollectionName(String),

    /// The embedding model failed.
    #[error("Embedding failed: {0}")]
    Embedding(String),

    /// The vector store failed, or cannot list its rows.
    #[error(transparent)]
    Vector(#[from] VectorDBError),

    /// The dataset's storage could not be reached or recorded.
    #[error(transparent)]
    Storage(#[from] ComponentError),
}

impl ReembedError {
    /// Python's error class name for this refusal.
    pub fn python_name(&self) -> &'static str {
        match self {
            Self::CollectionNotReembeddable { .. } => "CollectionNotReembeddableError",
            Self::AccessControlOff
            | Self::TruthSubspace { .. }
            | Self::UnfinishedWithAnotherModel { .. } => "CogneeValidationError",
            _ => "CogneeSystemError",
        }
    }
}

impl From<EmbeddingError> for ReembedError {
    fn from(error: EmbeddingError) -> Self {
        Self::Embedding(error.to_string())
    }
}
