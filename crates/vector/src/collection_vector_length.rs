//! A collection's stored vector length, and the error for a vector of
//! another length.
//!
//! Port of Python's `CollectionVectorLengthMismatchError`
//! (`cognee/infrastructure/databases/vector/exceptions/exceptions.py`). A
//! collection keeps the length it was created with; a write or a query whose
//! vectors have another length is refused with it, and the HTTP layer answers
//! 409 with [`CollectionVectorLengthMismatch::remediation`].
//!
//! The stores report it as [`VectorDBError::DimensionMismatch`], which stays
//! the carrier; [`VectorDBError::collection_length_mismatch`] reads it back.

use thiserror::Error;

use crate::VectorDBError;

/// A collection holds vectors of another length than the one it is asked to
/// take now (Python's `CollectionVectorLengthMismatchError`, HTTP 409).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Collection '{collection}' holds vectors of {stored} numbers, but it is set to take \
     {configured} (its VECTOR_COLLECTION_DIMENSIONS entry, or the embedding model's length \
     when it has none). A collection keeps the length it was created with."
)]
pub struct CollectionVectorLengthMismatch {
    /// The collection's name (`<Class>_<field>`, such as `Entity_name`).
    pub collection: String,
    /// The length of the vectors the collection holds.
    pub stored: usize,
    /// The length of the vectors it was asked to take: a query's or a
    /// written point's.
    pub configured: usize,
}

impl CollectionVectorLengthMismatch {
    /// Python's error name, as the HTTP layer tags the message with it.
    pub const NAME: &'static str = "CollectionVectorLengthMismatchError";

    /// Python's HTTP status for it (`409 Conflict`).
    pub const STATUS_CODE: u16 = 409;

    /// What the caller can do about it.
    ///
    /// Python names `reembed_dataset` here; until it is ported (SDK-2172)
    /// this asks for the dataset to be deleted and rebuilt instead. Only
    /// LanceDB and pgvector take `VECTOR_COLLECTION_DIMENSIONS` (the other
    /// stores refuse it at start-up), so the remediation says so and also
    /// offers setting the embedding model back, which works on every store.
    pub fn remediation(&self) -> String {
        format!(
            "Set '{}' back to {} in VECTOR_COLLECTION_DIMENSIONS (or remove the entry, if that \
             is the model's length; LanceDB and pgvector only), or set the embedding model back \
             to the one that built the collection, or delete and rebuild the dataset at the \
             lengths now set.",
            self.collection, self.stored
        )
    }

    /// The error as Python's `str(CogneeApiError)` renders it:
    /// `"<NAME>: <message> (Status code: 409) Fix: <remediation>"`. The
    /// `" Fix: "` marker is Python's `REMEDIATION_MARKER`, which clients look
    /// for to split the remediation off.
    pub fn python_str(&self) -> String {
        format!(
            "{}: {} (Status code: {}) Fix: {}",
            Self::NAME,
            self,
            Self::STATUS_CODE,
            self.remediation()
        )
    }
}

impl VectorDBError {
    /// The [`CollectionVectorLengthMismatch`] this error reports, if it is
    /// one: a [`VectorDBError::DimensionMismatch`], whose `expected` is the
    /// stored length and `actual` the length it was asked to take.
    pub fn collection_length_mismatch(&self) -> Option<CollectionVectorLengthMismatch> {
        match self {
            VectorDBError::DimensionMismatch {
                collection,
                expected,
                actual,
            } => Some(CollectionVectorLengthMismatch {
                collection: collection.clone(),
                stored: *expected,
                configured: *actual,
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mismatch() -> CollectionVectorLengthMismatch {
        CollectionVectorLengthMismatch {
            collection: "Entity_name".to_string(),
            stored: 3,
            configured: 2,
        }
    }

    #[test]
    fn message_is_pythons() {
        assert_eq!(
            mismatch().to_string(),
            "Collection 'Entity_name' holds vectors of 3 numbers, but it is set to take 2 \
             (its VECTOR_COLLECTION_DIMENSIONS entry, or the embedding model's length when it \
             has none). A collection keeps the length it was created with."
        );
        assert_eq!(
            CollectionVectorLengthMismatch::NAME,
            "CollectionVectorLengthMismatchError"
        );
    }

    #[test]
    fn remediation_names_the_stored_length() {
        assert_eq!(
            mismatch().remediation(),
            "Set 'Entity_name' back to 3 in VECTOR_COLLECTION_DIMENSIONS (or remove the entry, \
             if that is the model's length; LanceDB and pgvector only), or set the embedding \
             model back to the one that built the collection, or delete and rebuild the dataset \
             at the lengths now set."
        );
    }

    #[test]
    fn python_str_is_cognee_api_errors_str() {
        let mismatch = mismatch();
        assert_eq!(
            mismatch.python_str(),
            format!(
                "CollectionVectorLengthMismatchError: {mismatch} (Status code: 409) Fix: {}",
                mismatch.remediation()
            )
        );
    }

    #[test]
    fn dimension_mismatch_reads_as_the_mismatch() {
        let error = VectorDBError::DimensionMismatch {
            collection: "Entity_name".to_string(),
            expected: 3,
            actual: 2,
        };
        assert_eq!(error.collection_length_mismatch(), Some(mismatch()));
        assert_eq!(
            VectorDBError::CollectionNotFound("Entity_name".to_string())
                .collection_length_mismatch(),
            None
        );
    }
}
