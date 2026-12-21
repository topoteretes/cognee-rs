//! Re-embed a dataset's stored vectors with the configured embedding model.
//! Port of Python's `cognee/modules/data/methods/reembed_dataset.py`
//! (SDK-1731, SDK-2172).
//!
//! Every collection of the dataset's vector store is rebuilt from the text
//! its rows hold, so no document is read, nothing is extracted and no LLM is
//! called; the cost is one embedding per stored row. The graph is not
//! touched. Afterwards the dataset records the configured model, and is used
//! with it like a dataset built with it.
//!
//! No collection is dropped before its replacement is complete (see
//! [`collections`]), and the dataset's `dataset_database` row carries the
//! progress ([`cognee_components::reembed_state`]):
//!
//! * A failure before the first collection is replaced (the embedding
//!   provider, a row with no text) leaves the dataset as it was; what was
//!   embedded so far is discarded.
//! * While a call runs, and after one that was interrupted or failed later,
//!   every bind of the dataset is refused with
//!   [`DatasetReembedIncomplete`](cognee_components::DatasetReembedIncomplete).
//!   Calling this again with the same model continues where that call
//!   stopped.
//!
//! Runs under the dataset lock, like a pipeline run, and checks no
//! permission. An operation already inside the dataset when this starts (in
//! another process, or one holding its engines in this one) is not stopped:
//! a row it writes is still embedded, but one it deletes or changes after its
//! collection was staged is written back as staged. Run it where nothing else
//! uses the dataset.
//!
//! Not ported from Python: the per-call `embedding_config` (the configured
//! model is always the target), the dataset routing rows (Rust has no
//! `DatasetRoute_text` yet, SDK-2144), and the data migration that calls it
//! (`reembed_local_default_embedding_model`, with the runner it needs and
//! Python's new keyless default model; see the Linear follow-ups).

pub mod collections;

use cognee_components::{
    DatasetStorage, EMBEDDING_DIMENSIONS_KEY, EMBEDDING_MODEL_KEY, EMBEDDING_REEMBED_KEY,
    ReembedSession, STAGED_COLLECTIONS_KEY,
};
use cognee_core::DatasetLocks;
use cognee_embedding::{EmbeddingEngine, EmbeddingError};
use cognee_truth_subspace::TRUTH_CENTROID_COLLECTION;
use cognee_vector::{VectorDB, VectorDBError};
use serde::Serialize;
use serde_json::{Map, Value, json};
use thiserror::Error;
use tracing::info;
use uuid::Uuid;

use crate::{ComponentError, ComponentManager, PipelineContext};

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

    /// No dataset has this id (Python's `DatasetNotFoundError`, a
    /// `CogneeValidationError` at HTTP 404, raised on entering the dataset's
    /// context).
    #[error("Dataset {dataset_id} does not exist.")]
    DatasetNotFound {
        /// The id asked for.
        dataset_id: Uuid,
    },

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
            Self::DatasetNotFound { .. } => "DatasetNotFoundError",
            Self::AccessControlOff
            | Self::TruthSubspace { .. }
            | Self::UnfinishedWithAnotherModel { .. } => "CogneeValidationError",
            _ => "CogneeSystemError",
        }
    }

    /// Python's HTTP status for it: 404 for an unknown dataset, 422 for the
    /// other refusals of the caller's input, 500 for everything else.
    pub fn status_code(&self) -> u16 {
        match self {
            Self::DatasetNotFound { .. } => 404,
            Self::AccessControlOff
            | Self::TruthSubspace { .. }
            | Self::UnfinishedWithAnotherModel { .. }
            | Self::CollectionNotReembeddable { .. } => 422,
            _ => 500,
        }
    }
}

impl From<EmbeddingError> for ReembedError {
    fn from(error: EmbeddingError) -> Self {
        Self::Embedding(error.to_string())
    }
}

/// What [`reembed_dataset`] left a dataset with (Python's `ReembeddedDataset`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReembeddedDataset {
    /// The model the dataset is now recorded as embedded with.
    pub embedding_model: String,
    /// That model's width.
    pub embedding_dimensions: usize,
    /// The collections whose vectors were computed again.
    pub collections: Vec<String>,
    /// Rows this call embedded: fewer than the dataset holds when it
    /// continued an earlier call, none when that call had only the replacing
    /// left.
    pub rows_embedded: usize,
}

/// Compute a dataset's vectors again with the configured embedding model
/// (Python's `reembed_dataset(dataset_id)`); see the [module docs](self).
///
/// A dataset that exists but has no storage yet has nothing to re-embed: it
/// is left unprovisioned and the result names no collection. An id that
/// names no dataset is refused, as Python's context entry refuses it.
///
/// # Errors
/// * [`ReembedError::AccessControlOff`]: backend access control is off, so
///   the datasets share one vector store.
/// * [`ReembedError::DatasetNotFound`]: no dataset has this id.
/// * [`ReembedError::TruthSubspace`]: the dataset has truth-subspace
///   centroids, which are computed from vectors and not rebuilt here.
/// * [`ReembedError::UnfinishedWithAnotherModel`]: an unfinished re-embed of
///   the dataset used another model.
/// * [`ReembedError::CollectionNotReembeddable`]: a collection holds a row
///   with no text.
/// * [`ReembedError::Vector`]: the store failed, or cannot list its rows.
pub async fn reembed_dataset(
    cm: &ComponentManager,
    dataset_id: Uuid,
) -> Result<ReembeddedDataset, ReembedError> {
    let storage = cm
        .dataset_storage()
        .await?
        .ok_or(ReembedError::AccessControlOff)?;
    let embedding = cm.embedding_engine().await?;
    let database = cm.database().await?;
    DatasetLocks::global()
        .hold([dataset_id], async {
            require_dataset(database.as_ref(), dataset_id).await?;
            Reembed::new(&storage, embedding.as_ref())
                .run(dataset_id)
                .await
        })
        .await
}

/// Refuse an id that names no dataset (Python's `DatasetNotFoundError`, which
/// `DatabaseContextManager` raises before it provisions anything).
async fn require_dataset(
    database: &dyn cognee_database::RelationalDb,
    dataset_id: Uuid,
) -> Result<(), ReembedError> {
    let dataset = cognee_database::IngestDb::get_dataset(database, dataset_id)
        .await
        .map_err(|error| ComponentError::Database(error.to_string()))?;
    match dataset {
        Some(_) => Ok(()),
        None => Err(ReembedError::DatasetNotFound { dataset_id }),
    }
}

/// One re-embed: the storage, the model, and the step size.
pub(crate) struct Reembed<'a> {
    storage: &'a DatasetStorage,
    embedding: &'a dyn EmbeddingEngine,
    rows_per_step: usize,
    /// Fails the replace before it starts: a process that died there.
    #[cfg(test)]
    pub(crate) die_before_replace: bool,
}

impl<'a> Reembed<'a> {
    pub(crate) fn new(storage: &'a DatasetStorage, embedding: &'a dyn EmbeddingEngine) -> Self {
        Self {
            storage,
            embedding,
            rows_per_step: collections::ROWS_PER_STEP,
            #[cfg(test)]
            die_before_replace: false,
        }
    }

    #[cfg(test)]
    #[allow(dead_code, reason = "used by the LanceDB-backed tests only")]
    pub(crate) fn rows_per_step(mut self, rows: usize) -> Self {
        self.rows_per_step = rows;
        self
    }

    /// Re-embed `dataset_id`; the caller holds the dataset lock.
    pub(crate) async fn run(self, dataset_id: Uuid) -> Result<ReembeddedDataset, ReembedError> {
        let (model, dimensions) = self.storage.embedding_record();
        if self.embedding.dimension() != dimensions {
            return Err(ReembedError::Embedding(format!(
                "the embedding engine produces {} numbers, but the configured embedding model \
                 {model} has {dimensions}",
                self.embedding.dimension()
            )));
        }
        let Some(mut session) = self.storage.begin_reembed(dataset_id).await? else {
            return Ok(ReembeddedDataset {
                embedding_model: model,
                embedding_dimensions: dimensions,
                collections: Vec::new(),
                rows_embedded: 0,
            });
        };
        let result = self.in_session(&mut session, model, dimensions).await;
        self.storage.end_reembed(session).await;
        result
    }

    async fn in_session(
        &self,
        session: &mut ReembedSession,
        model: String,
        dimensions: usize,
    ) -> Result<ReembeddedDataset, ReembedError> {
        let dataset_id = session.dataset_id();
        let vector_db = session.vector_db();
        // Read first: a dataset that is refused stays as it is. This is also
        // where a store that cannot list its rows refuses. One that keeps
        // `list_collections`' empty default looks empty instead: nothing is
        // staged, and the dataset is still recorded with the new model.
        require_no_truth_subspace(vector_db.as_ref(), dataset_id).await?;

        let unfinished = session.vector_info().get(EMBEDDING_REEMBED_KEY).cloned();
        if let Some(unfinished) = &unfinished {
            let unfinished_model = unfinished.get(EMBEDDING_MODEL_KEY).and_then(Value::as_str);
            let unfinished_dimensions = unfinished
                .get(EMBEDDING_DIMENSIONS_KEY)
                .and_then(Value::as_u64);
            if unfinished_model != Some(model.as_str())
                || unfinished_dimensions != Some(dimensions as u64)
            {
                return Err(ReembedError::UnfinishedWithAnotherModel {
                    dataset_id,
                    model: unfinished_model.unwrap_or("None").to_string(),
                    dimensions: unfinished_dimensions.unwrap_or_default(),
                });
            }
        }
        let target = json!({EMBEDDING_MODEL_KEY: model, EMBEDDING_DIMENSIONS_KEY: dimensions});

        // From here every other bind of the dataset is refused.
        if unfinished.is_none() {
            self.record(session, progress(&target, None), &[]).await?;
        }
        self.storage.release_reembed_gate(session);

        let mut rows_embedded = 0;
        let staged = unfinished
            .as_ref()
            .and_then(|u| u.get(STAGED_COLLECTIONS_KEY))
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            });
        let collection_names = match staged {
            Some(names) => names,
            None => match self.stage(vector_db.as_ref()).await {
                Ok((names, embedded)) => {
                    rows_embedded = embedded;
                    self.record(session, progress(&target, Some(&names)), &[])
                        .await?;
                    names
                }
                Err(error) => {
                    // Every collection is still as it was: undo, so the dataset
                    // stays usable.
                    collections::drop_staging_collections(vector_db.as_ref()).await?;
                    self.record(session, Map::new(), &[EMBEDDING_REEMBED_KEY])
                        .await?;
                    return Err(error);
                }
            },
        };

        #[cfg(test)]
        if self.die_before_replace {
            return Err(ReembedError::Embedding("the process died".to_string()));
        }

        // Holds no rows (see `require_no_truth_subspace`) and has the old
        // width: the next truth-subspace build creates it again.
        let (centroid_type, centroid_field) = TRUTH_CENTROID_COLLECTION;
        vector_db
            .delete_collection(centroid_type, centroid_field)
            .await?;
        rows_embedded += collections::replace_collections_in_steps(
            vector_db.as_ref(),
            self.embedding,
            &collection_names,
            self.rows_per_step,
        )
        .await?;

        let finished = match target {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        self.record(session, finished, &[EMBEDDING_REEMBED_KEY])
            .await?;
        info!(
            "Dataset {dataset_id} is now embedded with {model} ({dimensions} dimensions): {} \
             collection(s)",
            collection_names.len()
        );
        Ok(ReembeddedDataset {
            embedding_model: model,
            embedding_dimensions: dimensions,
            collections: collection_names,
            rows_embedded,
        })
    }

    /// List the collections to re-embed and stage them.
    async fn stage(&self, vector_db: &dyn VectorDB) -> Result<(Vec<String>, usize), ReembedError> {
        let centroids = centroid_collection_name();
        let names: Vec<String> = collections::reembeddable_collection_names(vector_db)
            .await?
            .into_iter()
            .filter(|name| !name.eq_ignore_ascii_case(&centroids))
            .collect();
        let embedded = collections::stage_collections_in_steps(
            vector_db,
            self.embedding,
            &names,
            self.rows_per_step,
        )
        .await?;
        Ok((names, embedded))
    }

    async fn record(
        &self,
        session: &mut ReembedSession,
        merge: Map<String, Value>,
        remove: &[&str],
    ) -> Result<(), ReembedError> {
        Ok(self.storage.record_reembed(session, merge, remove).await?)
    }
}

/// The [`EMBEDDING_REEMBED_KEY`] record of a re-embed to `target`, with the
/// staged collections once there are some.
fn progress(target: &Value, staged: Option<&[String]>) -> Map<String, Value> {
    let mut reembed = target.clone();
    if let (Some(staged), Value::Object(map)) = (staged, &mut reembed) {
        map.insert(STAGED_COLLECTIONS_KEY.to_string(), json!(staged));
    }
    let mut merge = Map::new();
    merge.insert(EMBEDDING_REEMBED_KEY.to_string(), reembed);
    merge
}

fn centroid_collection_name() -> String {
    let (data_type, field_name) = TRUTH_CENTROID_COLLECTION;
    format!("{data_type}_{field_name}")
}

/// Refuse a dataset that holds truth-subspace centroids (Python's
/// `_require_no_truth_subspace`). They are computed from vectors, not from
/// text, and the chunks' coordinates in the graph are relative to them.
async fn require_no_truth_subspace(
    vector_db: &dyn VectorDB,
    dataset_id: Uuid,
) -> Result<(), ReembedError> {
    let centroids = centroid_collection_name();
    for (data_type, field_name) in vector_db.list_collections().await? {
        if !format!("{data_type}_{field_name}").eq_ignore_ascii_case(&centroids) {
            continue;
        }
        if !vector_db
            .list_point_ids(&data_type, &field_name)
            .await?
            .is_empty()
        {
            return Err(ReembedError::TruthSubspace { dataset_id });
        }
    }
    Ok(())
}

#[cfg(all(
    test,
    feature = "lancedb",
    feature = "ladybug",
    feature = "sqlite",
    not(target_os = "android")
))]
#[path = "reembed_tests.rs"]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests;
