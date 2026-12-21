//! Rebuild the vectors of a vector store's collections with another embedding
//! model. Port of Python's `cognee/tasks/storage/reembed_collections.py`.
//!
//! A collection's rows are index rows: each holds the text its vector was
//! computed from (`IndexSchema.text`), so the vector can be computed again
//! from the store alone, without the source documents and without an LLM.
//!
//! A collection's vector width is fixed when it is created, so a collection
//! is replaced, never changed in place, and it is not dropped before its
//! replacement is complete. The work is two steps, and the caller records
//! between them which one a store is in ([`super::reembed_dataset`]):
//!
//! 1. [`stage_collections`] embeds every row's text with the new model into a
//!    *staging* collection next to each collection. The collections
//!    themselves are only read, so stopping here loses nothing. A second call
//!    makes each staging collection match its collection again: it embeds the
//!    rows that are not staged and removes the staged rows that are gone.
//! 2. [`replace_collections`] drops each collection and writes it again from
//!    its staging collection, which holds every payload and the new vector. A
//!    second call finishes the collections the first did not reach.
//!
//! Nothing else should write to the store between the first call and the
//! last. A row written meanwhile is not lost (it is embedded before its
//! collection is replaced), but a row deleted or changed after
//! [`stage_collections`] returned is written back as it was staged.
//!
//! Collections are named here as the store names them, `<data_type>_<field>`
//! (Python's collection names); [`split_collection_name`] turns a name back
//! into the pair the [`VectorDB`] methods take. Every in-tree store keys a
//! collection by that joined name, so any split of it reaches the same one.

use std::collections::HashSet;

use cognee_embedding::{EmbeddingEngine, embed_in_batches};
use cognee_vector::{VectorDB, VectorPoint};
use sha1::{Digest, Sha1};
use tracing::info;
use uuid::Uuid;

use super::ReembedError;

/// The prefix of a staging collection's name (Python's `STAGING_PREFIX`). No
/// collection cognee writes can have it: collections are named
/// `<Type>_<field>` after a data point type.
pub const STAGING_PREFIX: &str = "__reembed_";

/// Rows read, embedded and written per step (Python's `ROWS_PER_STEP`). A
/// step looks its rows up by id, which on LanceDB reads the whole collection,
/// so a small step makes a large collection slow.
pub const ROWS_PER_STEP: usize = 1000;

/// The staging collection of `collection_name` (Python's
/// `staging_collection_name`): [`STAGING_PREFIX`] and the first 16 hex digits
/// of the SHA-1 of the name. A hash, not the name with a suffix: Postgres cuts
/// a table name at 63 bytes, and two long collection names would then share
/// one staging table.
pub fn staging_collection_name(collection_name: &str) -> String {
    let digest = Sha1::digest(collection_name.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{STAGING_PREFIX}{}", &hex[..16])
}

/// A collection name as the `(data_type, field_name)` pair the [`VectorDB`]
/// methods take: split at its first `_`, as the stores split the names they
/// list. A staging collection splits into an empty data type.
pub fn split_collection_name(name: &str) -> Result<(&str, &str), ReembedError> {
    name.split_once('_')
        .ok_or_else(|| ReembedError::NotACollectionName(name.to_string()))
}

/// The store's collections by name, sorted, without the staging collections
/// of an earlier run (Python's `get_reembeddable_collection_names`).
pub async fn reembeddable_collection_names(
    vector_db: &dyn VectorDB,
) -> Result<Vec<String>, ReembedError> {
    let mut names: Vec<String> = collection_names(vector_db)
        .await?
        .into_iter()
        .filter(|name| !name.starts_with(STAGING_PREFIX))
        .collect();
    names.sort();
    Ok(names)
}

/// Every collection of the store, by name.
pub async fn collection_names(vector_db: &dyn VectorDB) -> Result<Vec<String>, ReembedError> {
    Ok(vector_db
        .list_collections()
        .await?
        .into_iter()
        .map(|(data_type, field_name)| format!("{data_type}_{field_name}"))
        .collect())
}

/// The ids of a collection's rows, by collection name.
async fn point_ids(vector_db: &dyn VectorDB, name: &str) -> Result<Vec<Uuid>, ReembedError> {
    let (data_type, field_name) = split_collection_name(name)?;
    Ok(vector_db.list_point_ids(data_type, field_name).await?)
}

/// Make each collection's staging collection hold its rows, embedded with
/// `embedding` (Python's `stage_collections`). Returns the number of rows this
/// call embedded.
///
/// Only for collections that [`replace_collections`] has not started on: a
/// staged row with no row in its collection is removed here, and a collection
/// half replaced lacks rows.
///
/// # Errors
/// [`ReembedError::CollectionNotReembeddable`], with every collection as it
/// was, for a row whose payload has no `text` string: its vector was not
/// computed from text.
pub async fn stage_collections(
    vector_db: &dyn VectorDB,
    embedding: &dyn EmbeddingEngine,
    collection_names: &[String],
) -> Result<usize, ReembedError> {
    stage_collections_in_steps(vector_db, embedding, collection_names, ROWS_PER_STEP).await
}

/// [`stage_collections`], `rows_per_step` rows at a time.
pub(crate) async fn stage_collections_in_steps(
    vector_db: &dyn VectorDB,
    embedding: &dyn EmbeddingEngine,
    collection_names: &[String],
    rows_per_step: usize,
) -> Result<usize, ReembedError> {
    let mut embedded = 0;
    for collection_name in collection_names {
        let staging_name = staging_collection_name(collection_name);
        let (staging_type, staging_field) = split_collection_name(&staging_name)?;
        let row_ids: HashSet<Uuid> = point_ids(vector_db, collection_name)
            .await?
            .into_iter()
            .collect();
        let mut deleted_ids: Vec<Uuid> = point_ids(vector_db, &staging_name)
            .await?
            .into_iter()
            .filter(|id| !row_ids.contains(id))
            .collect();
        if !deleted_ids.is_empty() {
            deleted_ids.sort();
            vector_db
                .delete_points(staging_type, staging_field, &deleted_ids)
                .await?;
        }
        embedded +=
            stage_unstaged_rows(vector_db, embedding, collection_name, rows_per_step).await?;
        // An empty collection gets an empty staging collection, so it is
        // replaced too: left alone it would keep the old width and refuse its
        // first write.
        if !vector_db
            .has_collection(staging_type, staging_field)
            .await?
        {
            vector_db
                .create_collection(staging_type, staging_field, embedding.dimension())
                .await?;
        }
    }
    Ok(embedded)
}

/// Replace each collection with its staging collection, then drop the
/// staging one (Python's `replace_collections`). Returns the number of rows
/// this call embedded: the rows written to a collection since
/// [`stage_collections`].
///
/// A collection without a staging collection was replaced by an earlier
/// call. One dropped by a call that then stopped is written again from its
/// staging collection, which is removed only after the copy.
///
/// A collection is dropped only when its staging collection holds every one
/// of its rows. Rows written to it since [`stage_collections`] are embedded
/// first; if one is still missing after that,
/// [`ReembedError::CollectionInUse`] is returned with the collection untouched.
pub async fn replace_collections(
    vector_db: &dyn VectorDB,
    embedding: &dyn EmbeddingEngine,
    collection_names: &[String],
) -> Result<usize, ReembedError> {
    replace_collections_in_steps(vector_db, embedding, collection_names, ROWS_PER_STEP).await
}

/// [`replace_collections`], `rows_per_step` rows at a time.
pub(crate) async fn replace_collections_in_steps(
    vector_db: &dyn VectorDB,
    embedding: &dyn EmbeddingEngine,
    collection_names: &[String],
    rows_per_step: usize,
) -> Result<usize, ReembedError> {
    let existing: HashSet<String> = self::collection_names(vector_db)
        .await?
        .into_iter()
        .collect();
    let mut embedded = 0;
    for collection_name in collection_names {
        let staging_name = staging_collection_name(collection_name);
        if !existing.contains(&staging_name) {
            continue;
        }
        let (data_type, field_name) = split_collection_name(collection_name)?;
        let (staging_type, staging_field) = split_collection_name(&staging_name)?;
        embedded +=
            stage_unstaged_rows(vector_db, embedding, collection_name, rows_per_step).await?;
        let staged_ids = point_ids(vector_db, &staging_name).await?;
        let staged: HashSet<Uuid> = staged_ids.iter().copied().collect();
        let unstaged = point_ids(vector_db, collection_name)
            .await?
            .into_iter()
            .filter(|id| !staged.contains(id))
            .count();
        if unstaged > 0 {
            return Err(ReembedError::CollectionInUse {
                collection: collection_name.clone(),
                rows: unstaged,
            });
        }
        vector_db.delete_collection(data_type, field_name).await?;
        vector_db
            .create_collection(data_type, field_name, embedding.dimension())
            .await?;
        for chunk in staged_ids.chunks(rows_per_step.max(1)) {
            let rows = vector_db
                .retrieve_points(staging_type, staging_field, chunk)
                .await?;
            vector_db
                .upsert_raw_vectors(data_type, field_name, &rows)
                .await?;
        }
        vector_db
            .delete_collection(staging_type, staging_field)
            .await?;
    }
    Ok(embedded)
}

/// Remove every staging collection: undo a [`stage_collections`] that was not
/// replaced (Python's `drop_staging_collections`).
pub async fn drop_staging_collections(vector_db: &dyn VectorDB) -> Result<(), ReembedError> {
    for (data_type, field_name) in vector_db.list_collections().await? {
        if format!("{data_type}_{field_name}").starts_with(STAGING_PREFIX) {
            vector_db.delete_collection(&data_type, &field_name).await?;
        }
    }
    Ok(())
}

/// Embed the collection's rows that its staging collection lacks; returns
/// how many (Python's `_stage_unstaged_rows`).
async fn stage_unstaged_rows(
    vector_db: &dyn VectorDB,
    embedding: &dyn EmbeddingEngine,
    collection_name: &str,
    rows_per_step: usize,
) -> Result<usize, ReembedError> {
    let staging_name = staging_collection_name(collection_name);
    let (data_type, field_name) = split_collection_name(collection_name)?;
    let (staging_type, staging_field) = split_collection_name(&staging_name)?;
    let staged: HashSet<Uuid> = point_ids(vector_db, &staging_name)
        .await?
        .into_iter()
        .collect();
    let unstaged: Vec<Uuid> = point_ids(vector_db, collection_name)
        .await?
        .into_iter()
        .filter(|id| !staged.contains(id))
        .collect();
    if !unstaged.is_empty() {
        info!(
            "Re-embedding {} row(s) of {collection_name}",
            unstaged.len()
        );
    }
    let mut done = 0;
    for chunk in unstaged.chunks(rows_per_step.max(1)) {
        let rows = vector_db.retrieve(data_type, field_name, chunk).await?;
        let texts = rows
            .iter()
            .map(|row| embedded_text(collection_name, row.id, &row.metadata))
            .collect::<Result<Vec<&str>, _>>()?;
        let vectors = embed_in_batches(embedding, &texts).await?;
        if vectors.len() != rows.len() {
            return Err(ReembedError::Embedding(format!(
                "the embedding model returned {} vector(s) for {} text(s)",
                vectors.len(),
                rows.len()
            )));
        }
        let points: Vec<VectorPoint> = rows
            .into_iter()
            .zip(vectors)
            .map(|(row, vector)| VectorPoint {
                id: row.id,
                vector,
                metadata: row.metadata,
            })
            .collect();
        vector_db
            .upsert_raw_vectors(staging_type, staging_field, &points)
            .await?;
        done += chunk.len();
        info!(
            "Re-embedded {done} of {} row(s) of {collection_name}",
            unstaged.len()
        );
    }
    Ok(unstaged.len())
}

/// The text an index write embedded for this row (Python's `_embedded_text`,
/// `DataPoint.get_embeddable_data`): its payload's `text`, trimmed.
fn embedded_text<'a>(
    collection_name: &str,
    id: Uuid,
    metadata: &'a std::collections::HashMap<String, serde_json::Value>,
) -> Result<&'a str, ReembedError> {
    metadata
        .get("text")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .ok_or_else(|| ReembedError::CollectionNotReembeddable {
            collection: collection_name.to_string(),
            data_point_id: id,
        })
}

#[cfg(all(
    test,
    feature = "lancedb",
    feature = "pgvector",
    not(target_os = "android")
))]
#[path = "collections_tests.rs"]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests;
