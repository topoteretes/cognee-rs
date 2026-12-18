//! Vector database abstraction for Cognee-Rust.
//!
//! Provides vector storage and similarity search for embeddings.

/// Pure-Rust in-memory brute-force vector database (OSS default fallback).
pub mod brute_force_vector_db;
/// A collection's stored vector length, the error for a vector of another
/// length (Python's `CollectionVectorLengthMismatchError`), and the
/// `VECTOR_COLLECTION_DIMENSIONS` setting.
pub mod collection_vector_length;
/// The per-dataset routing engine (`ENABLE_BACKEND_ACCESS_CONTROL`).
pub mod dataset_routed;
/// Cosine distance and the NaN-last ascending distance order shared by the
/// in-process stores and the retrievers.
pub mod distance;
/// Error types for vector database operations.
pub mod error;
/// Data models for vector points, search results, and collection configuration.
pub mod models;
/// Server-side `belongs_to_set` (NodeSet) membership predicate for filtered search.
mod node_filter;
/// Vector database trait definition.
pub mod vector_db_trait;
/// Zero-norm (all-zero) embedding vector detection, and the warnings that
/// make an otherwise-silent unsearchable write or query visible.
mod zero_norm;

#[cfg(feature = "pgvector")]
pub mod pgvector_adapter;

/// Embedded file-backed vector store via the LanceDB crate.
///
/// Requires the `lancedb` feature. Also disabled on Android — the LanceDB +
/// Arrow native stack does not cross-compile cleanly to mobile targets, so
/// `BruteForceVectorDB` remains the Android default.
#[cfg(all(feature = "lancedb", not(target_os = "android")))]
pub mod lancedb_adapter;

#[cfg(feature = "testing")]
pub mod mock_vector_db;

pub use brute_force_vector_db::BruteForceVectorDB;
pub use collection_vector_length::{
    CollectionDimensions, CollectionDimensionsError, CollectionVectorLengthMismatch, ShortenError,
    raw_batch_width, raw_vector_size_error, require_collection_lengths_apply, shorten_vector,
};
pub use dataset_routed::{DatasetRoutedVectorDB, DatasetVectorResolver};
pub use distance::{cmp_distance, cosine_distance};
pub use error::{VectorDBError, VectorDBResult};
pub use models::{
    CollectionConfig, DATASET_ID_KEY, DATASET_IDS_KEY, DistanceMetric, SearchResult, VectorPoint,
    WRITE_WINDOW_BYTES, dedup_points_by_id, dedup_points_by_id_last_wins, unique_ids,
    write_window_points,
};
pub use vector_db_trait::{BulkLoadGuard, VectorDB, VectorIndexBackfill};

#[cfg(feature = "pgvector")]
pub use pgvector_adapter::{PgVectorAdapter, PgVectorConfig, PgVectorTuning};

#[cfg(all(feature = "lancedb", not(target_os = "android")))]
pub use lancedb_adapter::LanceDbAdapter;

#[cfg(feature = "testing")]
pub use mock_vector_db::MockVectorDB;
