//! Ingest pipeline built on the cognee-core [`Pipeline`] framework.
//!
//! Public surface:
//! - [`ProcessedInput`] — intermediate type between the two pipeline tasks
//! - [`process_input`] — Task 1: stream input to storage, compute hash
//! - [`persist_data`] — Task 2: resolve dataset, deduplicate, persist record
//! - [`make_process_input_task`] / [`make_persist_data_task`] — [`TypedTask`] wrappers
//! - [`build_add_pipeline`] — build a composable cognee-core [`Pipeline`]
//! - [`AddPipeline`] — convenience wrapper with a simple `add()` API

use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, instrument, warn};
use uuid::Uuid;

use cognee_core::CpuPool;
#[cfg(test)]
use cognee_core::RayonThreadPool;
use cognee_core::pipeline::DataIdFn;
use cognee_core::pipeline_run_registry::DbPipelineWatcher;
use cognee_core::task::{TaskError, Value};
use cognee_core::{Pipeline, PipelineBuilder, PipelineContext, TaskContextBuilder, TypedTask};
use cognee_database::ops::data::{DataRowRefresh, DataRowSnapshot, RowRefresh};
use cognee_database::{AclDb, DatabaseError, IngestDb, PipelineRunRepository, RelationalDb};
use cognee_graph::GraphDBTrait;
use cognee_models::{Data, DataInput, DataPoint, Dataset, Document};
use cognee_storage::{ClaimScope, StorageTrait};
use cognee_vector::VectorDB;

use crate::content_hasher::HashAlgorithm;
use crate::dataset_locks::DatasetLocks;
use crate::id_generation::generate_dataset_id;
use crate::loader_registry::get_loader_name;
use crate::loaders::{DocumentLoader, LoaderOutput, LoaderRegistry};
use crate::url_resolver::UrlMetadata;
#[cfg(feature = "html-loader")]
use crate::url_resolver::resolve_url_input;

// ---------------------------------------------------------------------------
// AddParams
// ---------------------------------------------------------------------------

/// Optional parameters for the [`AddPipeline::add`] method.
///
/// All fields default to `None`/sensible values. Use the builder methods or
/// struct literal syntax to configure.
#[derive(Debug, Clone, Default)]
pub struct AddParams {
    /// List of node-set names for graph organisation and access control
    /// grouping. Stored as a JSON array in `Data.node_set` and under
    /// `external_metadata["node_set"]`, where cognify reads it back. Every
    /// name must be non-empty (Python's `validate_node_set_names`); an empty
    /// list means no node set, exactly like `None`.
    pub node_set: Option<Vec<String>>,

    /// Target an existing dataset by UUID instead of name.
    pub dataset_id: Option<Uuid>,

    /// Loaders to try before the default priority order, as Python's
    /// `preferred_loaders`. The KEYS are Python loader names (`text_loader`,
    /// `pypdf_loader`, `image_loader`, `audio_loader`, `csv_loader`,
    /// `code_loader`, `unstructured_loader`), tried in the order given (Python's
    /// dict order, `LoaderEngine.py:103-114`); Python's per-loader config (the
    /// value) is not used. The first one that is
    /// registered and accepts the file's type reads it; a name that is not
    /// registered is skipped, as Python's "Preferred Loader not registered".
    pub preferred_loaders: Option<Vec<(String, String)>>,

    /// Importance weight (0.0 to 1.0) for relevance scoring.
    pub importance_weight: Option<f64>,

    /// When `true`, skip content that is already present in the dataset
    /// (deduplication by content hash). Matches Python's `incremental_loading`
    /// parameter. Defaults to `false`; callers that want Python-parity should
    /// set this to `true`.
    pub incremental_loading: bool,

    /// Pin the one item of the call to an existing data id (Python's
    /// `DataItem(data, data_id=...)`, which `update()` uses). The id is
    /// resolved first (exact, then `legacy_id`; see
    /// [`IngestDb::resolve_data_id`]) and an unknown id is kept as the new
    /// row's id. A pinned item skips the content-hash lookup and refreshes the
    /// row in place: name, locations, extensions, MIME types, loader, both
    /// hashes, size and metadata (a PATCH: absent keeps the stored value), and
    /// the cognify completion marker is cleared when the content changed. A
    /// row that belongs to another dataset is refused. A pinned add takes
    /// exactly one input (`update()` replaces one document).
    pub pinned_id: Option<Uuid>,

    /// The branch to clone for each GitHub/GitLab repository URL among the
    /// inputs, instead of the remote's default (Python `add(branch=...)`).
    /// Each branch is cloned into a directory of its own; a dataset still
    /// holds one row per URL, so adding it on another branch replaces that
    /// row's code graph. Checked ([`crate::resolve_repo::check_branch_name`])
    /// before anything is stored; inputs that are no repository URL ignore
    /// it.
    pub branch: Option<String>,
}

// ---------------------------------------------------------------------------
// ProcessedInput
// ---------------------------------------------------------------------------

/// Metadata extracted from a [`DataInput`] during streaming processing.
///
/// Contains everything needed by [`persist_data`] to create a [`Data`] record
/// without needing the original `DataInput`.
#[derive(Debug, Clone)]
pub struct ProcessedInput {
    pub content_hash: String,
    /// MD5 of the EXTRACTED-text file (Python parity, `ingest_data.py:195`).
    /// Equals `content_hash` only when extracted text == raw bytes (plain text).
    pub raw_content_hash: String,
    /// The id a **new** row gets: a random `uuid4`, as in Python's `add`
    /// (`ingest_data.py`). When the dataset already holds this content for
    /// the same owner and tenant, [`persist_data`] reuses that row and its id
    /// instead, so the returned [`Data::id`] is the one to use.
    pub data_id: Uuid,
    pub storage_location: String,
    pub label: Option<String>,
    pub stored_extension: String,
    pub stored_mime_type: String,
    pub original_extension: String,
    pub original_mime_type: String,
    pub loader_engine: String,
    pub data_size: i64,
    pub name: String,
    pub raw_data_uri: String,
    pub original_location: String,
    pub raw_source_uri: Option<String>,
    pub owner_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub external_metadata: Option<String>,
    /// The item's own `external_metadata` text, before the source URI is merged
    /// in. A re-add of existing content patches the stored metadata from it
    /// (Python `merge_existing_row_metadata`): absent keeps the stored value.
    pub item_external_metadata: Option<String>,
    /// The item's own `system_metadata` (the cognee-owned route stamp of a
    /// [`DataInput::DataItem`]), written to `Data.system_metadata` and never
    /// merged into `external_metadata` (Python `DataItem.system_metadata`,
    /// `ingest_data.py:437-444`); only a JSON object, `null` reading as
    /// none. On a re-add it follows the content: a value replaces the stored
    /// stamp, absent keeps it unless the content changed.
    pub system_metadata: Option<String>,
    /// Where the content came from (`_cognee.source_uri`), if anywhere.
    pub source_uri: Option<String>,
    /// Node-set names for graph organisation — the add call's
    /// [`AddParams::node_set`]. [`persist_data`] writes them to the
    /// `Data.node_set` column and under `external_metadata["node_set"]`; an
    /// empty list is the same as `None`.
    pub node_set: Option<Vec<String>>,
    /// Importance weight for ranking (0.0 to 1.0).
    pub importance_weight: Option<f64>,
    /// The call's [`AddParams::pinned_id`]: when set, [`persist_data`]
    /// refreshes (or creates under that id) the pinned row instead of
    /// deduplicating by content hash.
    pub pinned_id: Option<Uuid>,
    /// Claims on the files this input stored (see [`ClaimScope`]): a delete
    /// keeps them until the last clone of this value is dropped, after its
    /// row is saved, whether it ran through `add`, `build_add_pipeline` or
    /// a direct `process_input*` call.
    #[allow(
        dead_code,
        reason = "held only for its Drop, which releases the claims"
    )]
    claims: Arc<ClaimScope>,
}

// ---------------------------------------------------------------------------
// Task 1 implementation: DataInput → ProcessedInput
// ---------------------------------------------------------------------------

/// Process a single [`DataInput`]: resolve URLs, stream to storage, compute
/// content hash, and extract all metadata needed to create a [`Data`] record.
///
/// This is the first step of the ingest pipeline (Task 1). It extracts text
/// with [`LoaderRegistry::default_registry`], which has no image or audio
/// loader; use [`process_input_with_loaders`] to pass a registry that has them.
pub async fn process_input(
    input: &DataInput,
    storage: &dyn StorageTrait,
    hash_algorithm: HashAlgorithm,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> Result<ProcessedInput, Box<dyn std::error::Error>> {
    process_input_with_loaders(
        input,
        storage,
        &LoaderRegistry::default_registry(),
        hash_algorithm,
        owner_id,
        tenant_id,
    )
    .await
}

/// Like [`process_input`], but extracts text with `loaders`.
///
/// As in Python's `ingest_data`, the loader for the input's document type runs
/// at `add`: an image or audio file is stored as its description or transcript
/// (`text_<content_hash>.txt`, `txt` / `text/plain`), and
/// `original_data_location` keeps the raw file. The loader is chosen by the
/// sniffed content type, as Python's `LoaderEngine.get_loader` does
/// (`file_type.rs`): a file no loader claims fails with
/// [`IngestionError::NoLoaderForFile`], and one whose document type has no
/// loader in `loaders` fails with [`IngestionError::UnsupportedDocumentType`].
pub async fn process_input_with_loaders(
    input: &DataInput,
    storage: &dyn StorageTrait,
    loaders: &LoaderRegistry,
    hash_algorithm: HashAlgorithm,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> Result<ProcessedInput, Box<dyn std::error::Error>> {
    process_input_preferring(
        input,
        storage,
        loaders,
        hash_algorithm,
        owner_id,
        tenant_id,
        &[],
    )
    .await
}

/// Like [`process_input_with_loaders`], trying the Python loader names in
/// `preferred_loaders` first (see [`AddParams::preferred_loaders`]).
pub async fn process_input_preferring(
    input: &DataInput,
    storage: &dyn StorageTrait,
    loaders: &LoaderRegistry,
    hash_algorithm: HashAlgorithm,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    preferred_loaders: &[String],
) -> Result<ProcessedInput, Box<dyn std::error::Error>> {
    process_input_reusing(
        input,
        storage,
        loaders,
        hash_algorithm,
        owner_id,
        tenant_id,
        preferred_loaders,
        None,
        None,
    )
    .await
}

/// Doc types whose loader calls a paid model at add time, with that loader's
/// engine name. Running it again costs another request and can change the
/// text, so a re-add reuses what an earlier add stored.
const REUSES_STORED_TEXT: &[(&str, &str)] = &[("audio", "audio_loader")];

/// Where a re-add finds the text an earlier add of the same content stored:
/// the row [`persist_data`] deduplicates against, in the dataset the add
/// writes to.
#[derive(Clone)]
struct StoredTextLookup {
    database: Arc<dyn IngestDb>,
    dataset_name: String,
    target_dataset_id: Option<Uuid>,
}

/// The stored text of an earlier add, reused instead of running the loader.
struct StoredText {
    location: String,
    raw_content_hash: String,
    extension: String,
    mime_type: String,
}

/// The text `engine` stored for this content in the add's dataset, if it is
/// still in storage.
///
/// Re-adding content rewrites its row from the re-add (see
/// [`persist_data_with_acl_and_locks`]), so a reused transcript keeps the row
/// as it is, while one that is gone is transcribed again and the row pointed
/// at the new file. The probe only decides whether the loader can be skipped,
/// so a storage error transcribes again instead of failing the add. Re-adds in
/// one `add` and in sequence see the row; two concurrent adds of the same new
/// file can both transcribe it, since the content lock is taken in persist.
async fn reusable_stored_text(
    lookup: &StoredTextLookup,
    storage: &dyn StorageTrait,
    content_hash: &str,
    engine: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    claims: &ClaimScope,
) -> Result<Option<StoredText>, Box<dyn std::error::Error>> {
    let database = &*lookup.database;
    let dataset = match lookup.target_dataset_id {
        Some(id) => database.get_dataset(id).await?,
        None => {
            database
                .get_dataset_by_name_in_tenant(&lookup.dataset_name, owner_id, tenant_id)
                .await?
        }
    };
    let Some(dataset) = dataset else {
        return Ok(None);
    };
    let Some(row) = database
        .find_data_in_dataset(dataset.id, content_hash, owner_id, tenant_id)
        .await?
    else {
        return Ok(None);
    };
    // A URL add of an audio file stores its raw bytes, so only a text file
    // the loader wrote is a transcript.
    if row.extension != "txt" || row.loader_engine.as_deref() != Some(engine) {
        return Ok(None);
    }
    let Some(raw_content_hash) = row.raw_content_hash else {
        return Ok(None);
    };
    // Claimed before the check: a delete after it keeps the file for this
    // add's row, and one before it is seen by the check.
    claims
        .claim(&storage.get_full_path(&row.raw_data_location))
        .await;
    match storage.exists(&row.raw_data_location).await {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(error) => {
            warn!(data_id = %row.id, %error, "stored text could not be checked, extracting again");
            return Ok(None);
        }
    }
    Ok(Some(StoredText {
        location: uri_to_storage_location(storage.base_path(), &row.raw_data_location),
        raw_content_hash,
        extension: row.extension,
        mime_type: row.mime_type,
    }))
}

/// Run `loader` over `bytes` and return its text as stored: rows joined by
/// blank lines.
async fn extract_text(
    loader: &Arc<dyn DocumentLoader>,
    bytes: &[u8],
    descriptor: &Document,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let text = match loader.extract(bytes, descriptor).await? {
        LoaderOutput::Text(t) => t,
        LoaderOutput::Rows(rows) => rows.join("\n\n"),
        LoaderOutput::SingleChunk { text, .. } => text,
    };
    Ok(text.into_bytes())
}

/// The loader text an earlier add stored as `name`, if it is there,
/// claimed first so a delete running meanwhile keeps it for this add.
async fn kept_loader_text(
    storage: &dyn StorageTrait,
    claims: &ClaimScope,
    name: &str,
) -> Result<Option<Vec<u8>>, cognee_storage::StorageError> {
    claims.claim(&storage.get_full_path(name)).await;
    match storage.retrieve(name).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(cognee_storage::StorageError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Store `data` as `name`, first claiming the file in `claims`, so a delete
/// running meanwhile keeps it until the add's row points at it (see
/// [`ClaimScope`]). `overwrite` is Python's flag: `true` for content fixed
/// by its hash (`save_data_to_file`), `false` for a loader's text, which a
/// second run may word differently (`store_derived_text`).
async fn store_claimed(
    storage: &dyn StorageTrait,
    claims: &ClaimScope,
    data: &[u8],
    name: &str,
    overwrite: bool,
) -> Result<String, cognee_storage::StorageError> {
    claims.claim(&storage.get_full_path(name)).await;
    if !overwrite {
        return storage.store_if_absent(data, name).await;
    }
    match storage.store(data, name).await {
        // A replace that failed (on Windows, a reader in another process
        // can block the rename) loses nothing when the file already there
        // holds exactly these bytes; anything else at the name (another
        // file, a folder) keeps the error.
        Err(error @ cognee_storage::StorageError::IoError(_))
            if storage.retrieve(name).await.is_ok_and(|kept| kept == data) =>
        {
            warn!(%name, %error, "could not replace a stored file; keeping the existing copy");
            Ok(name.to_string())
        }
        stored => stored,
    }
}

/// Store a `Binary` upload as it arrived, at `<content_hash>/<file_name>`,
/// overwriting an earlier copy, and return the stored file's URI.
/// `file_name` is one [`upload_file_name`] accepted.
async fn store_original_upload(
    storage: &dyn StorageTrait,
    claims: &ClaimScope,
    data: &[u8],
    content_hash: &str,
    file_name: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let key = format!("{content_hash}/{file_name}");
    let location = store_claimed(storage, claims, data, &key, true).await?;
    Ok(storage_location_to_uri(storage.base_path(), &location))
}

/// The file name part of an upload's name, what follows the last `/` or `\`,
/// when it can be stored as one file (see [`IngestionError::InvalidUploadName`]).
fn upload_file_name(name: &str) -> Result<&str, IngestionError> {
    let file_name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let refused = match file_name {
        "" => Some("no file name"),
        "." | ".." => Some("not a file name"),
        _ if file_name.contains('\0') => Some("contains a NUL byte"),
        _ if file_name.len() > 255 => Some("file name longer than 255 bytes"),
        _ => None,
    };
    match refused {
        Some(reason) => Err(IngestionError::InvalidUploadName {
            name: name.to_string(),
            reason,
        }),
        None => Ok(file_name),
    }
}

/// [`process_input_preferring`] that, with `stored_text`, reuses the text an
/// earlier add of the same content stored (see [`reusable_stored_text`]).
#[allow(clippy::too_many_arguments)]
#[instrument(
    name = "ingestion.process_input",
    skip(input, storage, loaders, stored_text, upload_root)
)]
async fn process_input_reusing(
    input: &DataInput,
    storage: &dyn StorageTrait,
    loaders: &LoaderRegistry,
    hash_algorithm: HashAlgorithm,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    preferred_loaders: &[String],
    stored_text: Option<&StoredTextLookup>,
    upload_root: Option<&Path>,
) -> Result<ProcessedInput, Box<dyn std::error::Error>> {
    use tokio::sync::Mutex;

    // Before anything is fetched or stored, as Python's `ingest_data` checks
    // a DataItem's `external_metadata["node_set"]` up front.
    validate_item_node_set(input)?;
    // Every file stored below is claimed here first; the scope travels in
    // the returned `ProcessedInput` until its row is saved.
    let claims = Arc::new(ClaimScope::default());

    let (effective_input, resolved_url_metadata, resolved_label, data_item_metadata) =
        resolve_input_for_processing(input).await?;
    let mut item_system_metadata = match input {
        DataInput::DataItem {
            system_metadata, ..
        } => item_system_metadata_object(system_metadata.as_deref())?,
        _ => None,
    };

    // Determine filename and metadata before streaming.
    // For URL inputs the Content-Type-derived metadata takes precedence.
    let (
        file_name,
        stored_extension,
        stored_mime_type,
        original_extension,
        original_mime_type,
        label,
        loader_engine,
    ) = if let Some(metadata) = resolved_url_metadata.as_ref() {
        let fname = format!("text_placeholder.{}", metadata.stored_extension);
        (
            fname,
            metadata.stored_extension.clone(),
            metadata.stored_mime_type.clone(),
            metadata.source_extension.clone(),
            metadata.source_mime_type.clone(),
            resolved_label,
            metadata.loader_engine.clone(),
        )
    } else {
        let (fname, ext, mime, lbl) = extract_file_metadata(input);
        let loader = get_loader_name(&ext).to_string();
        (fname, ext.clone(), mime.clone(), ext, mime, lbl, loader)
    };

    // A fetched binary body (image, audio, PDF) is stored verbatim and read
    // at cognify by the loader its extension names. One whose type maps to
    // no loader (`bin`: a subtype the URL resolver does not know and whose
    // bytes sniff as none of those types) is refused here, as a file no
    // loader claims is refused below, rather than stored as a row cognify
    // would read as text and fail on (SDK-1694 O10).
    if let Some(metadata) = resolved_url_metadata.as_ref()
        && matches!(effective_input, DataInput::Binary { .. })
        && cognee_models::doc_type_for_extension(&metadata.stored_extension).is_none()
    {
        return Err(Box::new(IngestionError::NoLoaderForFile {
            extension: metadata.stored_extension.clone(),
            mime_type: metadata.stored_mime_type.clone(),
        }));
    }

    // S3 ingestion is not yet implemented (decision D3): the loader-dispatch
    // path below must NOT silently store raw S3 bytes. Surface a clear error
    // instead. The `original_*` metadata above still carries the placeholder.
    if matches!(unwrap_data_item(input), DataInput::S3Path(_)) {
        return Err(Box::new(IngestionError::S3IngestionUnavailable));
    }

    // Rebindable stored-file metadata. For non-URL inputs the loader runs at
    // ADD time (Python parity, ingest_data.py:103) and the stored artifact
    // becomes extracted text, so these are overridden to txt/text/plain below.
    let mut stored_extension = stored_extension;
    let mut stored_mime_type = stored_mime_type;
    let mut loader_engine = loader_engine;
    // For files the row records the SNIFFED extension and MIME type, as
    // Python's `get_file_metadata` does; set below once the bytes are in hand.
    let mut original_extension = original_extension;
    let mut original_mime_type = original_mime_type;
    // The name's own suffix, before the sniffed type replaces
    // `original_extension`: a code file's stored name keeps it.
    let path_extension = original_extension.clone();

    // Buffer the (effective) input bytes. For URL inputs `effective_input` is
    // the fetched content (a page as its raw HTML text); for everything else
    // it is the raw original bytes, which we hash (UNCHANGED — sacred) and
    // then feed to the loader.
    let size_counter: Arc<Mutex<i64>> = Arc::new(Mutex::new(0i64));
    let raw_bytes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

    let size_clone = size_counter.clone();
    let raw_bytes_clone = raw_bytes.clone();

    effective_input
        .process_by_chunks(move |chunk| {
            let size = size_clone.clone();
            let bytes = raw_bytes_clone.clone();
            let chunk_owned = chunk.to_vec();
            async move {
                *size.lock().await += chunk_owned.len() as i64;
                bytes.lock().await.extend_from_slice(&chunk_owned);
                Ok::<(), Box<dyn std::error::Error>>(())
            }
        })
        .await?;

    // Finalise hash — content-only, no owner_id (Python compatible). For
    // non-URL inputs this is the MD5 of the RAW original bytes. It is SACRED
    // and must not change: it names the stored file and is the dedup key.
    let collected = Arc::try_unwrap(raw_bytes)
        .map_err(|_| "Failed to unwrap bytes")?
        .into_inner();
    let content_hash =
        crate::content_hasher::ContentHasher::hash_content(&collected, hash_algorithm);
    let data_size = Arc::try_unwrap(size_counter)
        .map_err(|_| "Failed to unwrap size counter")?
        .into_inner();

    // The id a new row gets: a random uuid4, as in Python's `add`
    // (`ingest_data.py:364-389`). `persist_data` swaps it for the existing
    // row's id when the dataset already holds this content.
    let data_id = Uuid::new_v4();

    // An in-memory upload is kept as it arrived, under Python's
    // `<content_hash>/<file name>` key (`save_data_to_file.py`), and the row
    // points `original_data_location` at it. Its name is checked here, before
    // a loader runs; the file is stored only once the loader has succeeded,
    // so a failed add leaves nothing behind. A fetched URL is not a `Binary`
    // here: `input` is still the URL.
    let upload_name = match unwrap_data_item(input) {
        DataInput::Binary { name, .. } => Some(upload_file_name(name)?),
        _ => None,
    };

    // Store the artifact + compute `raw_content_hash` (MD5 of the stored
    // extracted-text file — Python parity, ingest_data.py:195).
    //
    // A fetched HTML page is the exception that follows Python: the page is
    // kept as `text_<content_hash>.html` and goes through the regular text
    // branch below, so `text_loader` stores it as `text_<content_hash>.txt`
    // (`save_data_item_to_storage.py:82-89`, `ingest_data.py:315-331`).
    let is_html_url = resolved_url_metadata
        .as_ref()
        .is_some_and(is_html_url_metadata);
    let raw_source_uri = if is_html_url {
        let raw_file_name = format!("text_{content_hash}.html");
        let raw_location =
            store_claimed(storage, &claims, &collected, &raw_file_name, true).await?;
        Some(storage_location_to_uri(storage.base_path(), &raw_location))
    } else {
        None
    };
    let (storage_location, raw_content_hash) = if resolved_url_metadata.is_some() && !is_html_url {
        // Other URL types: the content is stored verbatim, named by its hash
        // with the metadata-derived extension, so two different fetches
        // never share a file. The `fetched_` prefix keeps a `text/plain`
        // fetch off `text_<hash>.txt`, where a loader keeps its own text
        // under the opposite overwrite rule. `raw_content_hash` is the MD5
        // of that stored file, which equals `content_hash` here.
        let stored_name = format!("fetched_{content_hash}.{stored_extension}");
        let location = store_claimed(storage, &claims, &collected, &stored_name, true).await?;
        (location, content_hash.clone())
    } else {
        // Non-URL path: run the document loader at ADD time and store the
        // EXTRACTED text as `text_<content_hash>.txt` (Python text_loader.py:76
        // names the file with the ORIGINAL file's content hash).
        let registry = loaders;

        // Route by content type, as Python's `LoaderEngine.get_loader` does:
        // sniff the bytes (`guess_file_type`), then take the first loader
        // whose `can_handle` accepts the path or the sniffed extension with
        // the sniffed MIME type. A file no loader claims fails the add
        // (Python: "No loader found"). Non-UTF-8 bytes routed to the text
        // loader fail in it (D15; Python: `UnreadableFileContentError`), so
        // there is no raw-blob fallback.
        let doc_type = if resolved_url_metadata.is_some() {
            // A fetched HTML page: its raw markup goes through `text_loader`
            // (D14), and its metadata comes from the response.
            "text".to_string()
        } else {
            let sniffed = crate::file_type::guess_file_type(&collected, &original_extension);
            // A loader that is not registered is skipped, as Python's
            // `LoaderEngine.get_loader` does: a registry without the code
            // loader reads a `.py` file as text. When no registered loader
            // claims the file, the route an unregistered one would take is
            // kept, so the add fails naming that loader (or reuses audio
            // transcribed before) rather than with "no loader found".
            let doc_type = crate::file_type::route_loader_preferring(
                &original_extension,
                &sniffed,
                preferred_loaders,
                |doc_type| registry.get(doc_type).is_some(),
            )
            .or_else(|| {
                crate::file_type::route_loader_preferring(
                    &original_extension,
                    &sniffed,
                    preferred_loaders,
                    |_| true,
                )
            })
            .ok_or_else(|| {
                Box::new(IngestionError::NoLoaderForFile {
                    extension: sniffed.extension.clone(),
                    mime_type: sniffed.mime.clone(),
                }) as Box<dyn std::error::Error>
            })?;
            // Python's vision call takes the MIME type from the NAME
            // (`mimetypes.guess_type`, `native_adapter.py:633-638`), so an
            // image whose name does not say "image" is routed to the image
            // loader and then fails there.
            let name_is_image = mime_guess::from_path(&file_name)
                .first()
                .is_some_and(|mime| mime.type_() == mime_guess::mime::IMAGE);
            if doc_type == "image" && !name_is_image {
                return Err(Box::new(IngestionError::ImageMimeTypeUndetermined {
                    name: file_name,
                }));
            }
            // A local HTML file keeps the path's metadata (D14); every other
            // file is described by what the bytes are.
            if doc_type != "html" {
                original_extension = sniffed.extension;
                original_mime_type = sniffed.mime;
            }
            doc_type.to_string()
        };

        // Checked before a loader is needed: audio transcribed before is reused
        // even when no transcriber is configured now.
        let engine = REUSES_STORED_TEXT
            .iter()
            .find(|(reused, _)| *reused == doc_type)
            .map(|(_, engine)| *engine);
        let reused = match (stored_text, engine) {
            (Some(lookup), Some(engine)) => reusable_stored_text(
                lookup,
                storage,
                &content_hash,
                engine,
                owner_id,
                tenant_id,
                &claims,
            )
            .await?
            .map(|stored| (stored, engine)),
            _ => None,
        };

        if let Some((stored, engine)) = reused {
            stored_extension = stored.extension;
            stored_mime_type = stored.mime_type;
            loader_engine = engine.to_string();
            (stored.location, stored.raw_content_hash)
        } else {
            let loader = registry.get(&doc_type).ok_or_else(|| {
                Box::new(IngestionError::UnsupportedDocumentType {
                    document_type: doc_type.clone(),
                }) as Box<dyn std::error::Error>
            })?;

            // Minimal Document descriptor for the loader (only metadata fields
            // the loaders read; the bytes are passed separately).
            let descriptor = build_loader_descriptor(
                data_id,
                &extract_name(input, &content_hash),
                &doc_type,
                &original_extension,
                &original_mime_type,
            );

            // A loader's text is kept once stored (Python `overwrite=False`):
            // when an earlier add, in any dataset, stored it, use it instead
            // of calling the loader again, which may be a paid model whose
            // answer would be thrown away anyway. A code file's text keeps
            // its own extension (`code_loader.py:96-98`).
            let is_code = doc_type == "code";
            let stored_name = if is_code {
                crate::loaders::code::code_storage_file_name(&content_hash, &path_extension)
            } else {
                format!("text_{content_hash}.txt")
            };
            let (location, text_bytes) = match kept_loader_text(storage, &claims, &stored_name)
                .await?
            {
                Some(kept) => (stored_name, kept),
                None => {
                    let extracted = extract_text(loader, &collected, &descriptor).await?;
                    let location =
                        store_claimed(storage, &claims, &extracted, &stored_name, false).await?;
                    (location, extracted)
                }
            };

            // Stored-file metadata now describes the stored text.
            if is_code {
                // Python describes the stored code text as reading it back
                // would (`describe_derived_text`): sniffed, under its
                // `code_<hash>.<ext>` name, so plain text in practice.
                let described = crate::file_type::guess_file_type(&text_bytes, &path_extension);
                stored_extension = described.extension;
                stored_mime_type = described.mime;
                // The loader's route stamp, unless the item carries its own
                // (Python `ingest_data.py`: `if loader_result.system_metadata
                // is not None and item_system_metadata is None`).
                if item_system_metadata.is_none() {
                    item_system_metadata =
                        Some(crate::loaders::code::CODE_SYSTEM_METADATA.to_string());
                }
            } else {
                stored_extension = "txt".to_string();
                stored_mime_type = "text/plain".to_string();
            }
            loader_engine = loader.engine_name().to_string();

            let raw_content_hash =
                crate::content_hasher::ContentHasher::hash_content(&text_bytes, hash_algorithm);
            (location, raw_content_hash)
        }
    };

    // The loader has succeeded: keep the upload (see `upload_name` above).
    let original_upload_uri = match upload_name {
        Some(file_name) => Some(
            store_original_upload(storage, &claims, &collected, &content_hash, file_name).await?,
        ),
        None => None,
    };

    // Compute derived fields that previously lived in add()
    let raw_data_uri = storage_location_to_uri(storage.base_path(), &storage_location);
    let name = extract_name(input, &content_hash);
    let original_location = raw_source_uri
        .clone()
        .or(original_upload_uri)
        .unwrap_or_else(|| extract_original_location(input, &raw_data_uri));
    let source_uri = source_uri_from_input(input, upload_root);
    let external_metadata =
        merge_external_metadata(data_item_metadata.clone(), source_uri.as_deref())?;

    Ok(ProcessedInput {
        content_hash,
        raw_content_hash,
        data_id,
        storage_location,
        label,
        stored_extension,
        stored_mime_type,
        original_extension,
        original_mime_type,
        loader_engine: loader_engine.to_string(),
        data_size,
        name,
        raw_data_uri,
        original_location,
        raw_source_uri,
        owner_id,
        tenant_id,
        external_metadata,
        item_external_metadata: data_item_metadata,
        system_metadata: item_system_metadata,
        source_uri,
        node_set: None,
        importance_weight: None,
        pinned_id: None,
        claims,
    })
}

// ---------------------------------------------------------------------------
// Task 2 implementation: ProcessedInput → Data
// ---------------------------------------------------------------------------

/// Persist a [`ProcessedInput`] as a [`Data`] record: resolve or create the
/// dataset, then reuse the row that already holds this content in that
/// dataset for the same owner and tenant, or create a new dataset-scoped row
/// with the input's fresh `uuid4` (Python `ingest_data`: dedup by
/// `(content_hash, dataset_id, owner, tenant)`).
///
/// Dataset resolution uses a deterministic UUID5 ID so the lookup + optional
/// `INSERT OR IGNORE` is idempotent and cheap — safe to call once per item.
///
/// This is the second step of the ingest pipeline (Task 2).
#[instrument(
    name = "ingestion.persist_data",
    skip(processed, storage, database),
    fields(new_data_id = %processed.data_id)
)]
pub async fn persist_data(
    processed: &ProcessedInput,
    storage: &dyn StorageTrait,
    database: &dyn IngestDb,
    dataset_name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> Result<Data, Box<dyn std::error::Error>> {
    persist_data_with_acl_and_locks(
        processed,
        storage,
        database,
        dataset_name,
        owner_id,
        tenant_id,
        None,
        None,
        None,
    )
    .await
}

/// Like [`persist_data`], but optionally grants all four ACL permissions
/// (read, write, delete, share) to the owner when a new dataset is created.
///
/// Unsynchronised: equivalent to
/// [`persist_data_with_acl_and_locks`] with no locks, which is what every
/// single-caller embedder (the CLI, the library facade) wants. Serving
/// concurrent requests? Use [`persist_data_with_acl_and_locks`].
#[allow(
    clippy::too_many_arguments,
    reason = "the same independent dimensions as `persist_data_with_acl_and_locks`, \
              minus the locks"
)]
pub async fn persist_data_with_acl(
    processed: &ProcessedInput,
    storage: &dyn StorageTrait,
    database: &dyn IngestDb,
    dataset_name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    acl_db: Option<&dyn AclDb>,
    target_dataset_id: Option<Uuid>,
) -> Result<Data, Box<dyn std::error::Error>> {
    persist_data_with_acl_and_locks(
        processed,
        storage,
        database,
        dataset_name,
        owner_id,
        tenant_id,
        acl_db,
        target_dataset_id,
        None,
    )
    .await
}

/// Like [`persist_data_with_acl`], but serializes the dataset
/// create-and-grant against concurrent writers of the same dataset identity.
///
/// When `acl_db` is `Some`, the owner is ensured as a principal and receives
/// all permissions on newly created datasets, matching Python's
/// `create_authorized_dataset()` behavior.
///
/// When `target_dataset_id` is `Some`, the pipeline looks up the dataset by UUID
/// instead of name, allowing callers to target a specific existing dataset.
///
/// When `dataset_locks` is `Some`, the by-name "look it up, create it if
/// missing, grant the owner" sequence runs under the lock for that dataset
/// identity, serializing it against every other writer of the same identity in
/// this process — most importantly `POST /v1/datasets`, whose compensating
/// rollback would otherwise be able to delete the dataset out from under data
/// this call just attached to it. See [`crate::dataset_locks`]. `None` keeps
/// the previous unsynchronised behaviour, which is what every single-threaded
/// caller (the CLI, the library facade) wants.
#[instrument(
    name = "ingestion.persist_data_with_acl",
    skip(processed, storage, database, acl_db, dataset_locks),
    fields(new_data_id = %processed.data_id)
)]
#[allow(
    clippy::too_many_arguments,
    reason = "every argument is one independent dimension of \"persist this item\" \
              — the store, the identity, and three orthogonal opt-ins; bundling \
              them into a struct would only move the same list one level out"
)]
pub async fn persist_data_with_acl_and_locks(
    processed: &ProcessedInput,
    storage: &dyn StorageTrait,
    database: &dyn IngestDb,
    dataset_name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    acl_db: Option<&dyn AclDb>,
    target_dataset_id: Option<Uuid>,
    dataset_locks: Option<&DatasetLocks>,
) -> Result<Data, Box<dyn std::error::Error>> {
    persist_data_granting(
        processed,
        storage,
        database,
        dataset_name,
        owner_id,
        tenant_id,
        DatasetGrants {
            acl_db,
            parent_user_id: None,
        },
        target_dataset_id,
        dataset_locks,
    )
    .await
}

/// Who a dataset created by [`persist_data_granting`] is granted to.
#[derive(Clone, Copy)]
struct DatasetGrants<'a> {
    /// The ACL the grants are written through; `None` grants nothing.
    acl_db: Option<&'a dyn AclDb>,
    /// [`AddPipeline::with_parent_user`].
    parent_user_id: Option<Uuid>,
}

/// [`persist_data_with_acl_and_locks`], with the agent caller's parent user
/// also granted on a dataset this call creates.
///
/// The parent is granted after the owner, under the same dataset guard, and
/// only when the dataset was just created by name — an existing dataset and
/// the by-id path keep their ACL untouched, as Python's
/// `load_or_create_datasets` → `create_authorized_dataset` does. A parent
/// equal to the owner, or a pipeline with no ACL, grants nothing more.
#[allow(
    clippy::too_many_arguments,
    reason = "`persist_data_with_acl_and_locks`' dimensions, with the ACL and \
              the parent bundled as the grants"
)]
async fn persist_data_granting(
    processed: &ProcessedInput,
    storage: &dyn StorageTrait,
    database: &dyn IngestDb,
    dataset_name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    grants: DatasetGrants<'_>,
    target_dataset_id: Option<Uuid>,
    dataset_locks: Option<&DatasetLocks>,
) -> Result<Data, Box<dyn std::error::Error>> {
    let acl_db = grants.acl_db;
    // The node set is written here, where the row is built, rather than by
    // the `AddPipeline` task closure — so every entry point that hands a
    // `ProcessedInput` with a node set to a `persist_data*` function gets the
    // same two writes, and so does the re-add path below. Python stores
    // `None`, not `[]`, for an empty set (`json.dumps(...) if effective_node_set
    // else None`), so an empty list writes no node set; on a re-add it still
    // clears the stored one (see the re-add path).
    //
    // Checked before the dataset is resolved: a rejected name must not leave
    // behind an empty dataset (with its owner grants) that nothing attached
    // to. `AddPipeline::add_with_params` already refused the call up front;
    // this is for direct callers of the `persist_data*` entry points.
    let node_set = processed
        .node_set
        .as_deref()
        .filter(|names| !names.is_empty());
    if let Some(names) = node_set {
        validate_node_set_names(names)?;
    }
    let node_set_column = node_set
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| format!("Failed to serialize node_set: {e}"))?;

    // Take the identity lock before looking anything up, on *both* resolution
    // paths.
    //
    // The by-id path needs it just as much as the by-name one, which is not
    // obvious: it creates nothing and grants nothing, so there is no
    // insert-to-grant window of its own. But the window this guards is not
    // about what *this* call creates — it is about attaching data to a row
    // somebody else is about to roll back. A caller can reach a half-created
    // row by id: `uuid5(name, owner, tenant)` is derivable by anyone who knows
    // the name, so the id needs no listing to be observable mid-window. (Until
    // SDK-637 the listing handed it over too, because `GET /v1/datasets` read
    // through to ownership when the ACL returned nothing; it now does that only
    // with no `AclDb` wired, which is still every OSS deployment.) Resolving by
    // id without the lock would walk straight into the case the by-name lock
    // exists to prevent.
    //
    // Acquired here rather than inside the branches so the guard outlives both
    // the resolve and the grant below — releasing between them would reopen
    // exactly the window this closes.
    let dataset_guard = match dataset_locks {
        Some(locks) => Some(match target_dataset_id {
            Some(ds_id) => locks.lock(ds_id).await,
            None => {
                crate::dataset_locks::lock_dataset_identity(
                    locks,
                    dataset_name,
                    owner_id,
                    tenant_id,
                )
                .await
            }
        }),
        None => None,
    };

    // Resolve the dataset: prefer explicit UUID, fall back to name-based lookup.
    let is_new_dataset;
    let dataset = if let Some(ds_id) = target_dataset_id {
        match database.get_dataset(ds_id).await? {
            Some(ds) => {
                is_new_dataset = false;
                ds
            }
            None => {
                return Err(format!("Dataset with id {ds_id} not found").into());
            }
        }
    } else {
        let generated_id = generate_dataset_id(dataset_name, owner_id, tenant_id);
        match database
            .get_dataset_by_name_in_tenant(dataset_name, owner_id, tenant_id)
            .await?
        {
            Some(ds) => {
                is_new_dataset = false;
                ds
            }
            None => {
                is_new_dataset = true;
                let new_dataset =
                    Dataset::new(dataset_name.to_string(), owner_id, tenant_id, generated_id);
                database.create_dataset(new_dataset).await?
            }
        }
    };
    info!(dataset_id = %dataset.id, "dataset resolved");

    // Grant all permissions to the owner when a new dataset is created.
    if is_new_dataset && let Some(acl) = acl_db {
        cognee_database::ops::acl::grant_all_permissions_on_dataset_via_trait(
            acl, owner_id, dataset.id,
        )
        .await?;
        info!(
            dataset_id = %dataset.id,
            owner_id = %owner_id,
            "ACL permissions granted on new dataset"
        );
        // An agent caller's parent user gets the same four grants, so the
        // dataset is visible to the human who owns the agent (Python's
        // `create_authorized_dataset`). Still under the dataset guard: a
        // concurrent writer must not find the row before both grants exist.
        if let Some(parent) = grants.parent_user_id
            && parent != owner_id
        {
            cognee_database::ops::acl::grant_all_permissions_on_dataset_via_trait(
                acl, parent, dataset.id,
            )
            .await?;
            info!(
                dataset_id = %dataset.id,
                parent_user_id = %parent,
                "ACL permissions granted to the parent user on new dataset"
            );
        }
    }

    // The dataset now exists with its grants committed, so the window is shut
    // and nothing below can be invalidated by a concurrent create: a create
    // that arrives from here on finds the row and short-circuits, and its
    // rollback only ever deletes a row it wrote itself. Release rather than
    // holding to the end of the function — the remaining work is this item's
    // own data write, and keeping the lock would serialize every concurrent
    // `add` into one dataset behind a single file at a time.
    drop(dataset_guard);

    // Serialize the dedup lookup and the read-modify-write of this content's
    // row against every other `persist_data*` call for the same content in
    // the same dataset (and owner, tenant) in this process. Without it two
    // concurrent adds of the same content could both miss the lookup and
    // create two rows. The re-add refresh below also derives the
    // `external_metadata` and `node_set` it writes from the row it read here;
    // under the lock two re-adds of the same content in this process refresh
    // one after the other, each from the row the previous one wrote.
    //
    // The lock is not what keeps those merges from losing each other,
    // though: it is in-process only, like `DatasetLocks` (and keyed the same
    // way), so two processes re-adding the same content to a shared database
    // still overlap, and a pinned re-add of the same row locks its pin, not
    // this content. Both refreshes are therefore a compare-and-swap on the row
    // as read (`DataRowSnapshot`): a refresh whose row changed since its read
    // writes nothing, and the row is read and merged again.
    //
    // A code repository's manifest is pinned to (user, dataset, repo path),
    // as Python pins it in `resolve_code_repository`: a re-add of a changed
    // repository refreshes the one row (and clears its cognify marker, so the
    // next cognify reloads it) instead of adding a row per version. The pin
    // is derived here, where the dataset is known. Python also clears the
    // row's add stamp first, so its incremental `add` reaches ingestion; this
    // `add` never skips an item as already added, so there is none to clear.
    let pinned_id = processed.pinned_id.or_else(|| {
        crate::code_repo::code_repo_stamp_identity(processed.system_metadata.as_deref()).map(
            |repo_path| {
                crate::code_repo::code_repo_data_id(&repo_path, owner_id, tenant_id, dataset.id)
            },
        )
    });

    // A pinned item has an identity instead of a lookup: it is locked by its
    // id, and skips the dedup lookup below.
    let _data_guard = match pinned_id {
        Some(pin) => data_id_locks().lock(pin).await,
        None => {
            data_id_locks()
                .lock(content_lock_key(
                    dataset.id,
                    &processed.content_hash,
                    owner_id,
                    tenant_id,
                ))
                .await
        }
    };

    // A pinned item refreshes its row in place (see
    // `persist_pinned_row`); a pin that matches no row creates one under the
    // pinned id.
    let mut new_row_id = processed.data_id;
    if let Some(pin) = pinned_id {
        let resolved = database
            .resolve_data_id(dataset.id, pin)
            .await?
            .unwrap_or(pin);
        // The refresh is a compare-and-swap on the row as read here: a write
        // to it since (an unpinned add of the same content locks its content
        // key, not this pin, and another process locks nothing) makes it
        // stale, and the row is read and merged again.
        let mut attempts = 0;
        while let Some(row) = database.get_data(resolved).await? {
            if let Some(saved) =
                persist_pinned_row(processed, storage, database, dataset.id, row).await?
            {
                return Ok(saved);
            }
            attempts += 1;
            if attempts == ROW_REFRESH_ATTEMPTS {
                return Err(row_kept_changing(resolved));
            }
        }
        new_row_id = resolved;
    }

    // Dedup is a lookup, not an identity (Python `identify_many`): the row
    // holding this content in this dataset for this owner and tenant, if any.
    // The same content in another dataset is another row. A refresh that finds
    // the row changed since this lookup (see `refresh_deduplicated_row`) looks
    // it up again: a pinned re-add may have merged into it, or moved it on to
    // other content. A row deleted since the lookup is looked up again too: it
    // is not found, and the content gets a new row below (Python's merge
    // re-inserts it).
    if pinned_id.is_none() {
        let mut attempts = 0;
        while let Some(existing) = database
            .find_data_in_dataset(dataset.id, &processed.content_hash, owner_id, tenant_id)
            .await?
        {
            let existing_id = existing.id;
            if let Some(saved) = refresh_deduplicated_row(
                processed,
                storage,
                database,
                existing,
                node_set,
                node_set_column.as_deref(),
            )
            .await?
            {
                return Ok(saved);
            }
            attempts += 1;
            if attempts == ROW_REFRESH_ATTEMPTS {
                return Err(row_kept_changing(existing_id));
            }
        }
    }

    let data_id = new_row_id;
    let external_metadata = match node_set {
        Some(names) => {
            with_node_set_in_external_metadata(processed.external_metadata.as_deref(), names)
                .map_err(|e| format!("Failed to record node_set in external_metadata: {e}"))?
        }
        None => processed.external_metadata.clone(),
    };

    let mut data_builder = Data::builder(
        data_id,
        processed.name.clone(),
        processed.raw_data_uri.clone(),
        processed.original_location.clone(),
        processed.stored_extension.clone(),
        processed.stored_mime_type.clone(),
        processed.content_hash.clone(),
        processed.owner_id,
    )
    .dataset_id(dataset.id)
    .original_extension(processed.original_extension.clone())
    .original_mime_type(processed.original_mime_type.clone())
    .loader_engine(processed.loader_engine.clone())
    .raw_content_hash(processed.raw_content_hash.clone())
    .data_size(processed.data_size);
    if let Some(tid) = processed.tenant_id {
        data_builder = data_builder.tenant_id(tid);
    }
    if let Some(ref lbl) = processed.label {
        data_builder = data_builder.label(lbl.clone());
    }
    if let Some(meta) = external_metadata {
        data_builder = data_builder.external_metadata(meta);
    }
    if let Some(meta) = &processed.system_metadata {
        data_builder = data_builder.system_metadata(meta.clone());
    }
    if let Some(column) = node_set_column {
        data_builder = data_builder.node_set(column);
    }
    if let Some(w) = processed.importance_weight {
        data_builder = data_builder.importance_weight(w);
    }
    let data = data_builder.build();

    let saved_data = database.create_data(data).await?;

    info!(data_id = %data_id, is_duplicate = false, "input processed");
    Ok(saved_data)
}

// ---------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------

/// Refresh `existing_data`, the row an unpinned add's dedup lookup found
/// holding its content, from the re-added item — the update branch of
/// Python's `ingest_data`. Returns the row as stored, or `None` when the row
/// changed since the lookup read it: the refresh is a compare-and-swap on that
/// read ([`DataRowSnapshot`]), since what it writes is merged from it, and the
/// caller looks the row up again.
async fn refresh_deduplicated_row(
    processed: &ProcessedInput,
    storage: &dyn StorageTrait,
    database: &dyn IngestDb,
    mut existing_data: Data,
    node_set: Option<&[String]>,
    node_set_column: Option<&str>,
) -> Result<Option<Data>, Box<dyn std::error::Error>> {
    let data_id = existing_data.id;
    // Python's `ingest_data` update branch rewrites the existing row from
    // the re-add (`ingest_data.py` ~470-545): name, raw / original
    // locations, extensions and mime types, loader engine, hashes, size,
    // the label when the item carries one, and `external_metadata` and
    // `node_set` through `merge_existing_row_metadata` (a PATCH: absent
    // keeps the stored value, a value replaces it). `pipeline_status` is
    // reset only when the content changed, which a dedup hit by content
    // hash never is. A re-add without a node set leaves the stored tags
    // alone. The write is skipped when the row already carries every one
    // of these values, which is the common re-add (improve's session
    // persist re-adds under one fixed set). "Carries" is decided on the
    // parsed JSON for the two JSON columns, not the stored text: a row
    // Python wrote spells the same set `["a", "b"]` (json.dumps spacing)
    // and may order metadata keys differently, and must not be rewritten
    // on every re-add.
    //
    // The write is a targeted update of these columns, not a full-row
    // write of the snapshot read above: a `token_count`, `last_accessed`
    // or `pipeline_status` a concurrent cognify or search wrote in between
    // has to survive.
    //
    // The cognify completion marker is deliberately left in place, so an
    // incremental cognify will not re-process the item and the graph keeps
    // the tags it was built with — the same as Python, where a plain
    // `add()` skips already-added content (`run_tasks_data_item_incremental`)
    // and `ingest_data` resets `pipeline_status` only when the content
    // changed. Clearing the marker here would not be a clean re-tag
    // either: the next cognify would run a full LLM re-extraction of the
    // item on top of its existing memory, and whatever the old extraction
    // produced that the new one does not reproduce (entities, edges,
    // summaries) would stay in the graph and vector stores. In both SDKs
    // `update()` is the way to re-tag cognified content: it drops the
    // item's memory and completion marker, re-adds it pinned to the same
    // id and re-cognifies it.
    // PATCH rule for the node set (Python `requested_node_set`,
    // `ingest_data.py:551-555`): absent keeps the stored set, an explicit
    // empty list clears it, a list replaces it.
    let clears_node_set = processed
        .node_set
        .as_ref()
        .is_some_and(|names| names.is_empty());
    let requested_node_set: Option<&[String]> = if clears_node_set { Some(&[]) } else { node_set };
    let node_set_column_to_write = match requested_node_set {
        Some(_) => node_set_column.map(str::to_owned),
        None => existing_data.node_set.clone(),
    };
    let external_metadata = merge_existing_row_metadata(
        existing_data.external_metadata.as_deref(),
        existing_data.node_set.as_deref(),
        processed.item_external_metadata.as_deref(),
        processed.source_uri.as_deref(),
        requested_node_set,
    )
    .map_err(|e| format!("Failed to merge external_metadata on re-add: {e}"))?;
    let refresh = DataRowRefresh {
        name: processed.name.clone(),
        raw_data_location: processed.raw_data_uri.clone(),
        original_data_location: processed.original_location.clone(),
        extension: processed.stored_extension.clone(),
        mime_type: processed.stored_mime_type.clone(),
        original_extension: Some(processed.original_extension.clone()),
        original_mime_type: Some(processed.original_mime_type.clone()),
        loader_engine: Some(processed.loader_engine.clone()),
        raw_content_hash: Some(processed.raw_content_hash.clone()),
        data_size: processed.data_size,
        label: processed.label.clone(),
        node_set: node_set_column_to_write,
        external_metadata,
        // A dedup hit is the same content (`content_changed` is false), so
        // the column is written only when the item carries its own stamp
        // (Python `ingest_data.py:589-590`: `if item_system_metadata is
        // not None or content_changed`). `None` leaves the stored stamp
        // untouched in the database, not rewritten from this snapshot,
        // so a stamp written since the read above survives.
        system_metadata: processed.system_metadata.clone(),
    };
    let unchanged = existing_data.name == refresh.name
        && existing_data.raw_data_location == refresh.raw_data_location
        && existing_data.original_data_location == refresh.original_data_location
        && existing_data.extension == refresh.extension
        && existing_data.mime_type == refresh.mime_type
        && existing_data.original_extension == refresh.original_extension
        && existing_data.original_mime_type == refresh.original_mime_type
        && existing_data.loader_engine == refresh.loader_engine
        && existing_data.raw_content_hash == refresh.raw_content_hash
        && existing_data.data_size == refresh.data_size
        && refresh
            .label
            .as_ref()
            .is_none_or(|l| existing_data.label.as_ref() == Some(l))
        && same_json(
            existing_data.node_set.as_deref(),
            refresh.node_set.as_deref(),
        )
        && same_json(
            existing_data.external_metadata.as_deref(),
            refresh.external_metadata.as_deref(),
        )
        && refresh
            .system_metadata
            .as_deref()
            .is_none_or(|stamp| same_json(existing_data.system_metadata.as_deref(), Some(stamp)));
    if !unchanged {
        let replaced = replaced_locations(
            storage,
            &existing_data,
            &refresh.raw_data_location,
            &refresh.original_data_location,
        );
        // A row changed since the read above writes nothing and is looked up
        // again; so is one deleted since (`NotFound`), which the caller then
        // adds anew rather than report a row that no longer exists.
        let expected = DataRowSnapshot::from(&existing_data);
        let updated_at = match database
            .refresh_data_row(data_id, &expected, &refresh)
            .await
        {
            Ok(RowRefresh::Written(updated_at)) => updated_at,
            Ok(RowRefresh::Stale) | Err(DatabaseError::NotFound(_)) => {
                info!(data_id = %data_id, "row changed or gone since its lookup, looking it up again");
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        info!(data_id = %data_id, "row refreshed on re-add");
        // Patch the snapshot with exactly what was written rather than
        // reading the row back: these are the only columns the refresh
        // touches, and `updated_at` is the value stored.
        existing_data.name = refresh.name;
        existing_data.raw_data_location = refresh.raw_data_location;
        existing_data.original_data_location = refresh.original_data_location;
        existing_data.extension = refresh.extension;
        existing_data.mime_type = refresh.mime_type;
        existing_data.original_extension = refresh.original_extension;
        existing_data.original_mime_type = refresh.original_mime_type;
        existing_data.loader_engine = refresh.loader_engine;
        existing_data.raw_content_hash = refresh.raw_content_hash;
        existing_data.data_size = refresh.data_size;
        if refresh.label.is_some() {
            existing_data.label = refresh.label;
        }
        existing_data.node_set = refresh.node_set;
        existing_data.external_metadata = refresh.external_metadata;
        if refresh.system_metadata.is_some() {
            existing_data.system_metadata = refresh.system_metadata;
        }
        existing_data.updated_at = Some(updated_at);
        release_replaced_files(storage, database, &replaced).await?;
    }
    info!(data_id = %data_id, is_duplicate = true, "input processed");
    Ok(Some(existing_data))
}

/// How many times a re-add re-reads and re-merges a row whose guarded refresh
/// found it changed ([`RowRefresh::Stale`]) before giving up.
const ROW_REFRESH_ATTEMPTS: usize = cognee_database::ops::data::DATA_ROW_REFRESH_ATTEMPTS;

/// The error of a re-add whose refresh of `data_id` stayed stale for
/// [`ROW_REFRESH_ATTEMPTS`] reads.
fn row_kept_changing(data_id: Uuid) -> Box<dyn std::error::Error> {
    format!(
        "Data {data_id} kept changing under {ROW_REFRESH_ATTEMPTS} attempts to refresh it on \
         re-add"
    )
    .into()
}

/// Refresh the pinned row `row` in place with the re-ingested item — the
/// existing-row branch of Python's `ingest_data` for a pinned `DataItem`
/// (`ingest_data.py:517-581`).
///
/// A row of another dataset is refused and never mutated. Everything the item
/// describes is rewritten (name, locations, extensions, MIME types, loader,
/// both hashes, size, owner, tenant); the metadata and node set are a PATCH
/// ([`merge_pinned_row_metadata`]); `label` and `importance_weight` follow the
/// same rule (absent keeps the stored value). The cognify completion marker is
/// cleared only when the content changed.
///
/// Returns the row as stored, or `None` when it changed since `row` was read:
/// the write is a compare-and-swap on that read ([`DataRowSnapshot`]), since
/// what it writes is merged from it, and the caller reads the row again.
async fn persist_pinned_row(
    processed: &ProcessedInput,
    storage: &dyn StorageTrait,
    database: &dyn IngestDb,
    dataset_id: Uuid,
    mut row: Data,
) -> Result<Option<Data>, Box<dyn std::error::Error>> {
    if row.dataset_id != Some(dataset_id) {
        info!(
            data_id = %row.id,
            owning_dataset = ?row.dataset_id,
            pinned_from = %dataset_id,
            "foreign pin refused"
        );
        return Err(IngestionError::PinnedIdNotInDataset {
            data_id: row.id,
            dataset_id,
        }
        .into());
    }

    let expected = DataRowSnapshot::from(&row);
    let content_changed = row.content_hash != processed.content_hash;
    let requested_node_set = processed.node_set.as_deref();
    let (external_metadata, row_node_set) = merge_pinned_row_metadata(
        row.external_metadata.as_deref(),
        row.node_set.as_deref(),
        processed.item_external_metadata.as_deref(),
        processed.source_uri.as_deref(),
        requested_node_set,
        content_changed,
    )?;

    let replaced = replaced_locations(
        storage,
        &row,
        &processed.raw_data_uri,
        &processed.original_location,
    );
    row.name = processed.name.clone();
    row.raw_data_location = processed.raw_data_uri.clone();
    row.original_data_location = processed.original_location.clone();
    row.extension = processed.stored_extension.clone();
    row.mime_type = processed.stored_mime_type.clone();
    row.original_extension = Some(processed.original_extension.clone());
    row.original_mime_type = Some(processed.original_mime_type.clone());
    row.loader_engine = Some(processed.loader_engine.clone());
    row.owner_id = processed.owner_id;
    row.content_hash = processed.content_hash.clone();
    row.raw_content_hash = Some(processed.raw_content_hash.clone());
    row.data_size = processed.data_size;
    row.tenant_id = processed.tenant_id;
    row.external_metadata = external_metadata;
    row.node_set = row_node_set;
    // The route stamp follows the content (Python `ingest_data.py:583-590`):
    // new content gets the stamp its own item carries, including none, so a
    // replacement of another kind is not routed down the old route.
    if processed.system_metadata.is_some() || content_changed {
        row.system_metadata = processed.system_metadata.clone();
    }
    if let Some(label) = &processed.label {
        row.label = Some(label.clone());
    }
    if let Some(weight) = processed.importance_weight {
        row.importance_weight = Some(weight);
    }
    if content_changed {
        row.pipeline_status = None;
    }

    // A targeted write, not the whole row: the completion markers, token
    // count and last access a concurrent cognify or search wrote since the
    // read above survive (the dataset lock was released before this write,
    // and it is in-process anyway). The markers are cleared only when the
    // content changed. And a guarded one: an unpinned add of the same
    // content (which locks its content, not this pin) or another process
    // that refreshed the row since the read makes it stale rather than lose
    // its write under this merge.
    // A row deleted since the read (`NotFound`) is read again as well: it is
    // not found, and the caller creates the row under the pinned id.
    let updated_at = match database
        .refresh_pinned_data_row(&row, &expected, content_changed)
        .await
    {
        Ok(RowRefresh::Written(updated_at)) => updated_at,
        Ok(RowRefresh::Stale) | Err(DatabaseError::NotFound(_)) => {
            info!(data_id = %row.id, "pinned row changed or gone since its read, reading it again");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    row.updated_at = Some(updated_at);
    info!(data_id = %row.id, content_changed, "pinned row refreshed");
    release_replaced_files(storage, database, &replaced).await?;
    Ok(Some(row))
}

/// The files `row` points at now and will not once it holds `raw` and
/// `original` (Python `ingest_data`'s `replaced_locations`). A location
/// spelled differently from a new one but naming the same file on disk is
/// kept: on a case-insensitive file system `<hash>/Notes.txt` and
/// `<hash>/notes.txt` are one file, which the re-add just overwrote.
fn replaced_locations(
    storage: &dyn StorageTrait,
    row: &Data,
    raw: &str,
    original: &str,
) -> Vec<String> {
    let same_file = |old: &str, new: &str| {
        old == new
            || same_file::is_same_file(storage.get_full_path(old), storage.get_full_path(new))
                .unwrap_or(false)
    };
    let mut replaced: Vec<String> = Vec::new();
    for old in [&row.raw_data_location, &row.original_data_location] {
        if !same_file(old, raw) && !same_file(old, original) && !replaced.contains(old) {
            replaced.push(old.clone());
        }
    }
    replaced
}

/// Remove each of `locations` that is under the storage root, claimed by no
/// add in progress and pointed at by no row (Python
/// `remove_unreferenced_files`). Called once a row has moved on to new files.
async fn release_replaced_files(
    storage: &dyn StorageTrait,
    database: &dyn IngestDb,
    locations: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    if locations.is_empty() {
        return Ok(());
    }
    let removal = cognee_storage::removing_stored_files().await;
    // Every file is tried; the ones that could not be removed are reported
    // together (Python `StoredFileNotRemovedError`).
    let mut failures: Vec<String> = Vec::new();
    for location in locations {
        if !cognee_storage::is_storage_managed(storage.base_path(), location)
            || removal.is_claimed(&storage.get_full_path(location))
            || database.count_data_location_references(location).await? > 0
        {
            continue;
        }
        match cognee_storage::remove_stored_file(storage, &removal, location).await {
            Ok(()) => {}
            Err(cognee_storage::StorageError::NotFound(_)) => {
                warn!(%location, "replaced file was already gone");
            }
            Err(error) => failures.push(format!("{location}: {error}")),
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    Err(format!(
        "The new content was stored, but its replaced files could not be removed: {}",
        failures.join("; ")
    )
    .into())
}

/// The `external_metadata` and `node_set` column a re-ingested (pinned) row
/// ends up with: Python's `merge_existing_row_metadata`
/// (`ingest_data.py:60-113`), a PATCH.
///
/// * `item_metadata` is the item's own metadata, as the caller gave it:
///   absent (`None`, blank or `null`) keeps the stored metadata, an explicit
///   `{}` clears it, an object replaces it (other JSON is kept under
///   `data_item_external_metadata_raw`, as for a new row).
/// * `source_uri` (where the new content came from) is written to
///   `_cognee.source_uri` on top. When the content changed and there is no
///   new source (raw text, an upload), the stored one described the old
///   content and is dropped; unchanged content keeps it.
/// * `node_set`: `None` keeps the stored one, a list replaces it (the union of
///   the call's and the item's own), an empty one clears it. It is mirrored
///   under `external_metadata["node_set"]`.
fn merge_pinned_row_metadata(
    stored_metadata: Option<&str>,
    stored_node_set: Option<&str>,
    item_metadata: Option<&str>,
    source_uri: Option<&str>,
    node_set: Option<&[String]>,
    content_changed: bool,
) -> Result<(Option<String>, Option<String>), Box<dyn std::error::Error>> {
    // Stored metadata that is not an object (older versions could write it)
    // counts as empty, as in Python.
    let stored = match stored_metadata.map(serde_json::from_str::<serde_json::Value>) {
        Some(Ok(serde_json::Value::Object(map))) => map,
        _ => serde_json::Map::new(),
    };
    let item = match classify_item_metadata(item_metadata) {
        ItemMetadata::Absent => None,
        other => Some(item_metadata_map(other)),
    };
    let mut metadata = match &item {
        None => stored,
        Some(item) => item.clone(),
    };

    if source_uri.is_some() || content_changed {
        let mut cognee = match metadata.get("_cognee") {
            Some(serde_json::Value::Object(map)) => map.clone(),
            _ => serde_json::Map::new(),
        };
        match source_uri {
            Some(uri) => {
                cognee.insert("source_uri".to_string(), serde_json::json!(uri));
            }
            None => {
                cognee.remove("source_uri");
            }
        }
        if cognee.is_empty() {
            metadata.remove("_cognee");
        } else {
            metadata.insert("_cognee".to_string(), serde_json::Value::Object(cognee));
        }
    }

    // The item's own node set (a list in its metadata) counts as passed.
    let item_node_set: Option<Vec<String>> = item
        .as_ref()
        .and_then(|item| item.get("node_set"))
        .and_then(|v| {
            v.as_array().map(|names| {
                names
                    .iter()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .collect()
            })
        });
    let requested: Option<Vec<String>> = match (node_set, item_node_set) {
        (None, None) => None,
        (call, item) => {
            let mut union: Vec<String> = Vec::new();
            for name in call
                .unwrap_or_default()
                .iter()
                .cloned()
                .chain(item.unwrap_or_default())
            {
                if !union.contains(&name) {
                    union.push(name);
                }
            }
            Some(union)
        }
    };
    let resolved: Option<Vec<String>> = match requested {
        None => stored_node_set
            .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
            .filter(|names| !names.is_empty()),
        Some(names) => Some(names).filter(|names| !names.is_empty()),
    };
    match &resolved {
        Some(names) => {
            metadata.insert("node_set".to_string(), serde_json::json!(names));
        }
        None => {
            metadata.remove("node_set");
        }
    }
    let node_set_column = resolved.as_ref().map(serde_json::to_string).transpose()?;
    let metadata_column = serde_json::to_string(&serde_json::Value::Object(metadata))?;
    Ok((Some(metadata_column), node_set_column))
}

/// The process-wide per-content locks [`persist_data_with_acl_and_locks`]
/// holds across its dedup lookup and its read-modify-write of one data row,
/// keyed by [`content_lock_key`].
///
/// Process-wide rather than an `AddPipeline` option: the race it closes —
/// two concurrent re-adds of the same content — needs no server to happen
/// (any embedder can run two `add`s at once), and every `persist_data*` entry
/// point must take the same lock for it to mean anything. Contention is only
/// ever between calls for the same content in the same dataset. A registry of
/// its own, separate from any [`DatasetLocks`] a caller wires for datasets.
fn data_id_locks() -> &'static DatasetLocks {
    static LOCKS: std::sync::LazyLock<DatasetLocks> = std::sync::LazyLock::new(DatasetLocks::new);
    &LOCKS
}

/// The [`data_id_locks`] key of one content in one dataset: the dedup scope
/// of `find_data_in_dataset` — `(dataset, content_hash, owner, tenant)` —
/// folded into a `uuid5`, since the registry is keyed by `Uuid`.
fn content_lock_key(
    dataset_id: Uuid,
    content_hash: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> Uuid {
    let tenant = tenant_id.map_or_else(|| "None".to_string(), |t| t.to_string());
    Uuid::new_v5(
        &cognee_utils::NAMESPACE_OID,
        format!("{dataset_id}:{content_hash}:{owner_id}:{tenant}").as_bytes(),
    )
}

/// Resolve the MIME type for a file extension.
///
/// If the extension maps to `"text_loader"` or `"code_loader"` in the loader
/// registry, return `"text/plain"` to match Python's behaviour (Python's
/// `filetype.guess()` returns `text/plain` for `.md`, `.json`, `.py`, etc.
/// because they have no magic bytes). Otherwise fall back to `mime_guess`.
fn resolve_mime(extension: &str, path_for_guess: &str) -> String {
    if matches!(get_loader_name(extension), "text_loader" | "code_loader") {
        "text/plain".to_string()
    } else {
        mime_guess::from_path(path_for_guess)
            .first_or_octet_stream()
            .to_string()
    }
}

/// Unwrap a [`DataInput::DataItem`] to its underlying input, returning other
/// variants unchanged. Used to detect the underlying variant (e.g. `S3Path`)
/// regardless of `DataItem` wrapping.
fn unwrap_data_item(input: &DataInput) -> &DataInput {
    match input {
        DataInput::DataItem { data, .. } => unwrap_data_item(data),
        other => other,
    }
}

/// Build a minimal [`Document`] descriptor passed to a [`DocumentLoader`] at
/// ADD time. Only the metadata fields loaders read are populated; the content
/// bytes are passed separately to `extract`.
fn build_loader_descriptor(
    data_id: Uuid,
    name: &str,
    doc_type: &str,
    extension: &str,
    mime_type: &str,
) -> Document {
    let doc_type = doc_type.to_string();
    let mut base = DataPoint::new("Document", None);
    base.id = data_id;
    Document {
        base,
        document_type: doc_type,
        name: name.to_string(),
        raw_data_location: String::new(),
        mime_type: mime_type.to_string(),
        source_mime_type: None,
        extension: extension.to_string(),
        data_id,
        external_metadata: None,
    }
}

/// Return `(file_name, extension, mime_type, label)` for the given input.
fn extract_file_metadata(input: &DataInput) -> (String, String, String, Option<String>) {
    match input {
        DataInput::FilePath(path) => {
            let clean_path = path.strip_prefix("file://").unwrap_or(path);
            let p = Path::new(clean_path);
            let file_name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file.bin")
                .to_string();
            let extension = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_string();
            let mime = resolve_mime(&extension, clean_path);
            (file_name, extension, mime, None)
        }
        DataInput::Text(_) => {
            // Will be renamed to text_<hash>.txt after hashing; use placeholder for now
            (
                "text_placeholder.txt".to_string(),
                "txt".to_string(),
                "text/plain".to_string(),
                None,
            )
        }
        DataInput::Url(_url) => {
            // Fetched HTML is extracted to plain text and stored as text_<hash>.txt.
            // Extension and MIME reflect the original source (HTML), loader = beautiful_soup_loader.
            (
                "text_placeholder.txt".to_string(),
                "html".to_string(),
                "text/html".to_string(),
                None,
            )
        }
        // TODO(COG-4456): replace placeholder metadata when S3 ingestion is implemented.
        DataInput::S3Path(_) => (
            "s3_file.bin".to_string(),
            "bin".to_string(),
            "application/octet-stream".to_string(),
            None,
        ),
        DataInput::Binary { name, .. } => {
            let ext = Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("bin")
                .to_string();
            let mime = resolve_mime(&ext, name);
            (name.clone(), ext, mime, None)
        }
        DataInput::DataItem { data, label, .. } => {
            let (file_name, ext, mime, _) = extract_file_metadata(data);
            (file_name, ext, mime, label.clone())
        }
    }
}

/// Convert a relative storage location into a `file://` absolute URI.
///
/// Mirrors Python's `Path(full_file_path).as_uri()` which always produces
/// an absolute `file:///…` URI.  If `base_path` is relative, it is
/// resolved against the current working directory first so that the URI
/// stored in the database is always absolute and self-contained.
fn storage_location_to_uri(base_path: &str, location: &str) -> String {
    if base_path.is_empty() || location.starts_with("file://") {
        // MockStorage or other non-filesystem backend, or a location that is
        // already a URI (see `uri_to_storage_location`) — return as-is
        location.to_string()
    } else {
        let joined = Path::new(base_path).join(location);
        // Canonicalize to absolute; fall back to manual cwd join on error
        // (e.g. the path doesn't exist on disk yet during tests).
        let abs = if joined.is_absolute() {
            joined
        } else {
            std::env::current_dir().unwrap_or_default().join(&joined)
        };
        format!("file://{}", abs.display())
    }
}

/// The relative storage location of a `file://` URI under `base_path`, the
/// inverse of [`storage_location_to_uri`]. A URI outside `base_path` (a row
/// written with another data root) comes back unchanged: the storage backends
/// resolve an absolute `file://` location directly.
fn uri_to_storage_location(base_path: &str, uri: &str) -> String {
    let Some(path) = uri.strip_prefix("file://") else {
        return uri.to_string();
    };
    if base_path.is_empty() {
        return uri.to_string();
    }
    match Path::new(path).strip_prefix(absolute_base(base_path)) {
        Ok(relative) => relative.to_string_lossy().into_owned(),
        Err(_) => uri.to_string(),
    }
}

/// `base_path` made absolute against the working directory, as
/// [`storage_location_to_uri`] does when it builds a URI.
fn absolute_base(base_path: &str) -> PathBuf {
    let base = Path::new(base_path);
    if base.is_absolute() {
        base.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(base)
    }
}

async fn resolve_input_for_processing(
    input: &DataInput,
) -> Result<
    (
        DataInput,
        Option<UrlMetadata>,
        Option<String>,
        Option<String>,
    ),
    Box<dyn std::error::Error>,
> {
    match input {
        DataInput::Url(url) => {
            #[cfg(feature = "html-loader")]
            {
                let resolved = resolve_url_input(url).await?;
                Ok((resolved.input, Some(resolved.metadata), None, None))
            }
            #[cfg(not(feature = "html-loader"))]
            {
                let _ = url;
                Err(Box::new(IngestionError::UrlIngestionUnavailable))
            }
        }
        DataInput::DataItem {
            data,
            label,
            external_metadata,
            ..
        } => {
            if let DataInput::Url(_url) = data.as_ref() {
                #[cfg(feature = "html-loader")]
                {
                    let resolved = resolve_url_input(_url).await?;
                    Ok((
                        resolved.input,
                        Some(resolved.metadata),
                        label.clone(),
                        external_metadata.clone(),
                    ))
                }
                #[cfg(not(feature = "html-loader"))]
                {
                    Err(Box::new(IngestionError::UrlIngestionUnavailable))
                }
            } else {
                Ok((
                    input.clone(),
                    None,
                    label.clone(),
                    external_metadata.clone(),
                ))
            }
        }
        _ => Ok((input.clone(), None, None, None)),
    }
}

fn is_html_url_metadata(metadata: &UrlMetadata) -> bool {
    metadata.essence == "text/html" || metadata.essence == "application/xhtml+xml"
}

/// What a stored or supplied `external_metadata` string holds, as the two
/// merges below read it.
///
/// Python's `DataItem.external_metadata` is `dict | None`, and `ingest_data`
/// merges it with `if item_external_metadata: ext_metadata.update(...)` — so
/// `None` and `{}` are nothing to merge. The Rust `DataInput::DataItem`
/// carries the metadata as a JSON string, which can also spell "nothing" as
/// the literal `null` or a blank string; both are read as [`Self::Absent`]
/// rather than kept verbatim under `data_item_external_metadata_raw`.
enum ItemMetadata {
    Absent,
    Object(serde_json::Map<String, serde_json::Value>),
    /// Valid JSON that is not an object, or text that is not JSON at all;
    /// kept verbatim under `data_item_external_metadata_raw` when merged.
    Raw(String),
}

/// The route stamp of a [`DataInput::DataItem`], checked against Python's
/// contract for `DataItem.system_metadata`: `dict | None`
/// (`tasks/ingestion/data_item.py:21`), stored in a SQLAlchemy `JSON` column.
/// A JSON object is kept as given; `null` is Python's `None`, no stamp. Any
/// other value (an array, a string, a number, text that is not JSON) is
/// refused before anything is stored: cognify routes on the stamp's `source`
/// key, which only an object can carry. Python has no explicit check, so the
/// message is this SDK's own.
fn item_system_metadata_object(
    system_metadata: Option<&str>,
) -> Result<Option<String>, IngestionError> {
    let Some(text) = system_metadata else {
        return Ok(None);
    };
    let kind = match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Null) => return Ok(None),
        Ok(serde_json::Value::Object(_)) => return Ok(Some(text.to_owned())),
        Ok(serde_json::Value::Array(_)) => "an array".to_owned(),
        Ok(serde_json::Value::String(_)) => "a string".to_owned(),
        Ok(serde_json::Value::Number(_)) => "a number".to_owned(),
        Ok(serde_json::Value::Bool(_)) => "a boolean".to_owned(),
        Err(e) => format!("text that is not valid JSON ({e})"),
    };
    Err(IngestionError::InvalidSystemMetadata {
        reason: format!("expected a JSON object or null, got {kind}"),
    })
}

fn classify_item_metadata(metadata: Option<&str>) -> ItemMetadata {
    let Some(metadata) = metadata else {
        return ItemMetadata::Absent;
    };
    if metadata.trim().is_empty() {
        return ItemMetadata::Absent;
    }
    match serde_json::from_str::<serde_json::Value>(metadata) {
        Ok(serde_json::Value::Null) => ItemMetadata::Absent,
        Ok(serde_json::Value::Object(object)) => ItemMetadata::Object(object),
        _ => ItemMetadata::Raw(metadata.to_string()),
    }
}

/// The map a merge starts from: the item's own keys, or its raw text under
/// `data_item_external_metadata_raw`, or nothing.
fn item_metadata_map(metadata: ItemMetadata) -> serde_json::Map<String, serde_json::Value> {
    match metadata {
        ItemMetadata::Absent => serde_json::Map::new(),
        ItemMetadata::Object(object) => object,
        ItemMetadata::Raw(raw) => serde_json::Map::from_iter([(
            "data_item_external_metadata_raw".to_string(),
            serde_json::Value::String(raw),
        )]),
    }
}

/// Whether two stored JSON texts spell the same value.
///
/// Parsed comparison, so `["a","b"]` (serde_json) equals `["a", "b"]`
/// (Python's `json.dumps`) and two objects with the same keys in another
/// order are one value. Text that is not JSON is compared as text, and
/// `None` equals only `None`.
fn same_json(stored: Option<&str>, candidate: Option<&str>) -> bool {
    match (stored, candidate) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            if a == b {
                return true;
            }
            match (
                serde_json::from_str::<serde_json::Value>(a),
                serde_json::from_str::<serde_json::Value>(b),
            ) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            }
        }
        _ => false,
    }
}

/// Check everything an add call is about to store the way Python's
/// `ingest_data` does before anything is stored: the call's `node_set` and
/// every `DataItem`'s `external_metadata["node_set"]`.
///
/// [`AddPipeline::add_with_params`] runs this first, so a bad name fails the
/// whole call rather than one item mid-run. It is public for callers that do
/// irreversible work *before* they add — `cognee::api::update` drops the
/// document's memory first, and must refuse a node set the add would refuse
/// while that memory is still there.
pub fn validate_add_inputs(
    inputs: &[DataInput],
    node_set: Option<&[String]>,
) -> Result<(), IngestionError> {
    if let Some(names) = node_set {
        validate_node_set_names(names)?;
    }
    for input in inputs {
        validate_item_node_set(input)?;
    }
    Ok(())
}

/// Port of Python's `validate_node_set_names` for a list the type system has
/// already shaped: every name must be non-empty once trimmed.
///
/// Python also rejects a value that is not a list and entries that are not
/// strings; [`AddParams::node_set`] cannot carry either, so only the
/// non-empty rule is left to check here. The remaining Python check — that
/// the name survives `NodeSet.id_for` without a `UnicodeEncodeError` — has no
/// Rust counterpart: a `String` is always valid UTF-8.
pub fn validate_node_set_names(names: &[String]) -> Result<(), IngestionError> {
    for name in names {
        if name.trim().is_empty() {
            return Err(IngestionError::InvalidNodeSet {
                reason: format!(
                    "node_set entries must be non-empty strings, got {name:?} in {names:?}"
                ),
            });
        }
    }
    Ok(())
}

/// Port of Python's `validate_node_set_names` for a `node_set` value found in
/// a data item's `external_metadata`, which arrives as arbitrary JSON.
///
/// `null` means no node set; anything else must be an array of non-empty
/// strings. A bare string is rejected rather than read as one name, so there
/// is one accepted shape.
fn validate_node_set_value(value: &serde_json::Value) -> Result<(), IngestionError> {
    let serde_json::Value::Array(entries) = value else {
        if value.is_null() {
            return Ok(());
        }
        return Err(IngestionError::InvalidNodeSet {
            reason: format!("node_set must be a list of names, got {value}"),
        });
    };
    for entry in entries {
        if entry.as_str().is_none_or(|name| name.trim().is_empty()) {
            return Err(IngestionError::InvalidNodeSet {
                reason: format!(
                    "node_set entries must be non-empty strings, got {entry} in {value}"
                ),
            });
        }
    }
    Ok(())
}

/// Check a data item's own `external_metadata["node_set"]` the way Python's
/// `ingest_data` does before anything is stored:
/// `validate_node_set_names((data_item.external_metadata or {}).get("node_set"))`.
///
/// Metadata without the key, or that is not a JSON object, has nothing to
/// check — [`merge_external_metadata`] keeps such text raw rather than
/// reading keys from it.
pub fn validate_item_node_set(input: &DataInput) -> Result<(), IngestionError> {
    let DataInput::DataItem {
        external_metadata, ..
    } = input
    else {
        return Ok(());
    };
    if let ItemMetadata::Object(object) = classify_item_metadata(external_metadata.as_deref())
        && let Some(value) = object.get("node_set")
    {
        validate_node_set_value(value)?;
    }
    Ok(())
}

/// Record the add call's `node_set` under `external_metadata["node_set"]`.
///
/// Python's `ingest_data` does `ext_metadata["node_set"] = effective_node_set`
/// for every item when the set is non-empty, after merging the item's own
/// metadata — so the call's node set wins over a `node_set` key the item
/// carried. Cognify reads the node set back from there, not from the
/// `Data.node_set` column (`classify_documents.update_node_set`, ported in
/// `cognee_models::document`), so without the key a document — and every
/// chunk, summary and entity derived from it — is never tagged, and a
/// `node_name` search never finds it.
///
/// The caller passes a non-empty set; metadata that is not a JSON object is
/// kept under `data_item_external_metadata_raw`, as [`merge_external_metadata`]
/// keeps it, and `null` or blank metadata is read as none
/// ([`classify_item_metadata`]).
fn with_node_set_in_external_metadata(
    external_metadata: Option<&str>,
    node_set: &[String],
) -> Result<Option<String>, serde_json::Error> {
    let mut merged = item_metadata_map(classify_item_metadata(external_metadata));
    merged.insert("node_set".to_string(), serde_json::json!(node_set));
    serde_json::to_string(&serde_json::Value::Object(merged)).map(Some)
}

/// Where an add's content came from, as Python's `_source_uri_from_input`
/// reports it (`ingest_data.py:140-181`): an explicit `source_uri` string in
/// the item's own metadata wins; otherwise a URL or `s3://` path is its own
/// locator and a local file is its absolute `file://` URI. Raw text, binary uploads and
/// anything else have none.
///
/// A local file under `upload_root` is a client upload the host spooled to
/// disk ([`AddPipeline::with_upload_root`]): it has none either, as Python's
/// upload has none (`ingest_data.py:180-188`, "an upload has no source
/// location"). Its spool path is not where the content came from, and is
/// gone once the request ends.
fn source_uri_from_input(input: &DataInput, upload_root: Option<&Path>) -> Option<String> {
    if let DataInput::DataItem {
        external_metadata, ..
    } = input
        && let ItemMetadata::Object(object) = classify_item_metadata(external_metadata.as_deref())
        && let Some(explicit) = object.get("source_uri").and_then(|v| v.as_str())
        && !explicit.trim().is_empty()
    {
        return Some(explicit.trim().to_string());
    }
    match unwrap_data_item(input) {
        // Python returns an `http`, `https`, `s3` or `file` locator as given.
        DataInput::Url(url) | DataInput::S3Path(url) => Some(url.clone()),
        DataInput::FilePath(path) if is_under(path, upload_root) => None,
        DataInput::FilePath(path) => Some(file_uri(path)),
        _ => None,
    }
}

/// Whether the local file `path` (a plain path or a `file://` URI) lies under
/// `root`. Compared component by component, without touching the disk.
fn is_under(path: &str, root: Option<&Path>) -> bool {
    root.is_some_and(|root| {
        Path::new(path.strip_prefix("file://").unwrap_or(path)).starts_with(root)
    })
}

/// The `file://` URI of a local path, as Python's `Path(p).resolve().as_uri()`
/// builds it. A path that already is a `file://` URI is kept as given, which is
/// what Python does for any `file`, `http`, `https` or `s3` string.
fn file_uri(path: &str) -> String {
    if path.starts_with("file://") {
        path.to_string()
    } else {
        path_to_file_uri(path)
    }
}

fn path_to_file_uri(path: &str) -> String {
    let path = Path::new(path);
    let absolute = std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        }
    });
    let mut uri = String::from("file://");
    for byte in absolute.to_string_lossy().as_bytes() {
        // `urllib.parse.quote(path)`: letters, digits, `_.-~` and `/` stay.
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~' | b'/') {
            uri.push(char::from(*byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The `external_metadata` a re-added existing row ends up with, as Python's
/// `merge_existing_row_metadata` resolves it for unchanged content
/// (`ingest_data.py:60-113`): a PATCH. An item without metadata keeps the
/// stored object; an item with metadata replaces it. `_cognee.source_uri` is
/// set from the new source when there is one. The node set (`None` keeps the
/// stored column's names) is recorded under `node_set`, or the key is dropped
/// when there is none. A stored value that is not a JSON object counts as
/// empty.
fn merge_existing_row_metadata(
    stored_metadata: Option<&str>,
    stored_node_set: Option<&str>,
    item_metadata: Option<&str>,
    source_uri: Option<&str>,
    node_set: Option<&[String]>,
) -> Result<Option<String>, serde_json::Error> {
    let item = classify_item_metadata(item_metadata);
    let mut metadata = if matches!(item, ItemMetadata::Absent) {
        match stored_metadata.map(serde_json::from_str::<serde_json::Value>) {
            Some(Ok(serde_json::Value::Object(object))) => object,
            _ => serde_json::Map::new(),
        }
    } else {
        item_metadata_map(item)
    };
    if let Some(source_uri) = source_uri {
        let mut cognee = match metadata.get("_cognee") {
            Some(serde_json::Value::Object(object)) => object.clone(),
            _ => serde_json::Map::new(),
        };
        cognee.insert("source_uri".to_string(), serde_json::json!(source_uri));
        metadata.insert("_cognee".to_string(), serde_json::Value::Object(cognee));
    }
    let resolved: Vec<String> = match node_set {
        Some(names) => names.to_vec(),
        None => stored_node_set
            .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
            .unwrap_or_default(),
    };
    if resolved.is_empty() {
        metadata.remove("node_set");
    } else {
        metadata.insert("node_set".to_string(), serde_json::json!(resolved));
    }
    serde_json::to_string(&serde_json::Value::Object(metadata)).map(Some)
}

/// The `external_metadata` a new `data` row gets, built as Python's
/// `merge_existing_row_metadata` builds a new row's (`ingest_data.py:60-109`):
/// the item's own object, with `_cognee.source_uri` set when the content has
/// a source. Plain text has no source and no item metadata, and stores `{}`.
///
/// Metadata that is not a JSON object is kept under
/// `data_item_external_metadata_raw` when a source URI has to be merged into
/// it, and verbatim otherwise.
fn merge_external_metadata(
    data_item_metadata: Option<String>,
    source_uri: Option<&str>,
) -> Result<Option<String>, serde_json::Error> {
    let Some(source_uri) = source_uri else {
        // Nothing to merge: the item's text is stored verbatim, unless it
        // spells "no metadata", which Python stores as `{}`.
        return Ok(Some(match data_item_metadata {
            Some(text) if !matches!(classify_item_metadata(Some(&text)), ItemMetadata::Absent) => {
                text
            }
            _ => "{}".to_string(),
        }));
    };

    let mut merged = item_metadata_map(classify_item_metadata(data_item_metadata.as_deref()));
    if let Some(serde_json::Value::Object(cognee)) = merged.get_mut("_cognee") {
        cognee.insert("source_uri".to_string(), serde_json::json!(source_uri));
    } else {
        merged.insert(
            "_cognee".to_string(),
            serde_json::json!({ "source_uri": source_uri }),
        );
    }

    serde_json::to_string(&serde_json::Value::Object(merged)).map(Some)
}

/// Derive a human-readable name for the stored Data record.
fn extract_name(input: &DataInput, content_hash: &str) -> String {
    match input {
        DataInput::Text(_) => format!("text_{content_hash}"),
        DataInput::FilePath(path) => {
            let clean_path = path.strip_prefix("file://").unwrap_or(path);
            Path::new(clean_path)
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string()
        }
        DataInput::Url(_) => format!("text_{content_hash}"),
        DataInput::S3Path(path) => path
            .split('/')
            .next_back()
            .unwrap_or("s3_content")
            .to_string(),
        DataInput::Binary { name, .. } => name.clone(),
        DataInput::DataItem { data, .. } => extract_name(data, content_hash),
    }
}

/// Where `input` came from; a text, which has no source of its own, records the
/// file it was stored as (`raw_data_uri`), wrapped in a `DataItem` or not.
fn extract_original_location(input: &DataInput, raw_data_uri: &str) -> String {
    match input {
        DataInput::Text(_) => raw_data_uri.to_string(),
        DataInput::FilePath(path) => {
            if path.starts_with("file://") {
                path.clone()
            } else {
                format!("file://{path}")
            }
        }
        DataInput::Url(url) => url.clone(),
        DataInput::S3Path(path) => path.clone(),
        DataInput::Binary { .. } => {
            unreachable!("process_input stores every Binary upload and records its URI")
        }
        DataInput::DataItem { data, .. } => extract_original_location(data, raw_data_uri),
    }
}

// ---------------------------------------------------------------------------
// Task 1 wrapper: DataInput → ProcessedInput
// ---------------------------------------------------------------------------

/// Lift a `process_input` error into a [`TaskError`], keeping the type where
/// it is possible to keep it.
///
/// `process_input` returns a plain `Box<dyn Error>`, which does not satisfy
/// `TaskError`'s `Send + Sync`, so the general case has to flatten to a string.
/// `IngestionError` itself IS `Send + Sync`, so recover it first and let it
/// cross intact: the executor then keeps it as `ExecutionError::TaskFailed`'s
/// `#[source]`, which is what lets the HTTP layer classify
/// `UnsupportedDocumentType` as 415 instead of 500.
///
/// This used to flatten unconditionally, so `downcast_ref` found nothing at any
/// level of the source chain and no caller could tell a client error from a
/// server one.
///
/// Split out of the closure so it can be tested without a storage backend or a
/// particular loader feature set — the end-to-end assertion in
/// `test_unsupported_loader_type_errors_at_add` is gated on the pdf features
/// being *off*, which is not the configuration a workspace test run uses.
fn preserve_ingestion_error(e: Box<dyn std::error::Error>) -> TaskError {
    match e.downcast::<IngestionError>() {
        Ok(typed) => typed as TaskError,
        Err(other) => format!("{other}").into(),
    }
}

/// Build a [`TypedTask`] that streams a [`DataInput`] to storage, hashes its
/// content, and returns a self-contained [`ProcessedInput`]. Text is extracted
/// with [`LoaderRegistry::default_registry`].
pub fn make_process_input_task(
    storage: Arc<dyn StorageTrait>,
    hash_algorithm: HashAlgorithm,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> TypedTask<DataInput, ProcessedInput> {
    make_process_input_task_with_loaders(
        storage,
        Arc::new(LoaderRegistry::default_registry()),
        hash_algorithm,
        owner_id,
        tenant_id,
    )
}

/// Like [`make_process_input_task`], but extracts text with `loaders` (see
/// [`process_input_with_loaders`]).
pub fn make_process_input_task_with_loaders(
    storage: Arc<dyn StorageTrait>,
    loaders: Arc<LoaderRegistry>,
    hash_algorithm: HashAlgorithm,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> TypedTask<DataInput, ProcessedInput> {
    make_process_input_task_preferring(
        storage,
        loaders,
        Arc::new(Vec::new()),
        hash_algorithm,
        owner_id,
        tenant_id,
        None,
        None,
    )
}

/// [`make_process_input_task_with_loaders`] that tries the Python loader names
/// in `preferred_loaders` first (see [`AddParams::preferred_loaders`]), and
/// treats files under `upload_root` as uploads
/// ([`AddPipeline::with_upload_root`]).
#[allow(clippy::too_many_arguments)]
fn make_process_input_task_preferring(
    storage: Arc<dyn StorageTrait>,
    loaders: Arc<LoaderRegistry>,
    preferred_loaders: Arc<Vec<String>>,
    hash_algorithm: HashAlgorithm,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    stored_text: Option<StoredTextLookup>,
    upload_root: Option<Arc<PathBuf>>,
) -> TypedTask<DataInput, ProcessedInput> {
    TypedTask::async_fn(move |input: &DataInput, _ctx| {
        let input = input.clone();
        let storage = Arc::clone(&storage);
        let loaders = Arc::clone(&loaders);
        let preferred_loaders = Arc::clone(&preferred_loaders);
        let stored_text = stored_text.clone();
        let upload_root = upload_root.clone();
        Box::pin(async move {
            process_input_reusing(
                &input,
                &*storage,
                &loaders,
                hash_algorithm,
                owner_id,
                tenant_id,
                &preferred_loaders,
                stored_text.as_ref(),
                upload_root.as_deref().map(PathBuf::as_path),
            )
            .await
            .map(Box::new)
            .map_err(preserve_ingestion_error)
        })
    })
}

// ---------------------------------------------------------------------------
// Task 2 wrapper: ProcessedInput → Data
// ---------------------------------------------------------------------------

/// Build a [`TypedTask`] that resolves or creates the dataset, deduplicates by
/// content hash, persists a new [`Data`] record if needed, and returns it.
pub fn make_persist_data_task(
    storage: Arc<dyn StorageTrait>,
    database: Arc<dyn IngestDb>,
    dataset_name: String,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> TypedTask<ProcessedInput, Data> {
    make_persist_data_task_with_acl(storage, database, dataset_name, owner_id, tenant_id, None)
}

/// Like [`make_persist_data_task`], but optionally grants ACL permissions
/// on newly created datasets.
pub fn make_persist_data_task_with_acl(
    storage: Arc<dyn StorageTrait>,
    database: Arc<dyn IngestDb>,
    dataset_name: String,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    acl_db: Option<Arc<dyn AclDb>>,
) -> TypedTask<ProcessedInput, Data> {
    make_persist_data_task_with_acl_and_params(
        storage,
        database,
        dataset_name,
        owner_id,
        tenant_id,
        acl_db,
        AddParamsInjection::default(),
    )
}

/// The [`AddParams`] fields the persist closure injects into each
/// [`ProcessedInput`]. Constructed once per pipeline.
///
/// Locked Decision 7 (LIB-06) — `AddParams` is wired in via the task
/// closure rather than a `RunSpec` / `TaskContext` extension.
#[derive(Debug, Clone, Default)]
struct AddParamsInjection {
    /// Written to the `Data.node_set` column and `external_metadata["node_set"]`
    /// by [`persist_data_with_acl_and_locks`].
    node_set: Option<Vec<String>>,
    importance_weight: Option<f64>,
    target_dataset_id: Option<Uuid>,
    /// [`AddParams::pinned_id`].
    pinned_id: Option<Uuid>,
    /// Identity locks serializing dataset create-and-grant against concurrent
    /// writers, or `None` for the unsynchronised single-caller default. Wired
    /// by embedders that serve concurrent requests — see
    /// [`AddPipeline::with_dataset_locks`].
    dataset_locks: Option<Arc<DatasetLocks>>,
    /// Python loader names to try first (`AddParams::preferred_loaders` keys).
    preferred_loaders: Arc<Vec<String>>,
    /// [`AddPipeline::with_upload_root`].
    upload_root: Option<Arc<PathBuf>>,
    /// [`AddPipeline::with_parent_user`].
    parent_user_id: Option<Uuid>,
}

/// The keys of `preferred_loaders` in the caller's order, which is Python's
/// dict order (`LoaderEngine.py:103-114`).
fn loader_names(preferred: Option<&[(String, String)]>) -> Vec<String> {
    preferred
        .map(|pairs| pairs.iter().map(|(name, _)| name.clone()).collect())
        .unwrap_or_default()
}

/// Build a persist task whose closure also patches the [`ProcessedInput`]
/// with the [`AddParams`] fields (`node_set`, `importance_weight`) and
/// honours an optional `dataset_id` override.
fn make_persist_data_task_with_acl_and_params(
    storage: Arc<dyn StorageTrait>,
    database: Arc<dyn IngestDb>,
    dataset_name: String,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    acl_db: Option<Arc<dyn AclDb>>,
    add_params: AddParamsInjection,
) -> TypedTask<ProcessedInput, Data> {
    TypedTask::async_fn(move |processed: &ProcessedInput, _ctx| {
        let mut processed = processed.clone();
        // Decision 7 (LIB-06): inject add-specific params inside the task.
        if let Some(ref node_set) = add_params.node_set {
            processed.node_set = Some(node_set.clone());
        }
        if let Some(w) = add_params.importance_weight {
            processed.importance_weight = Some(w);
        }
        processed.pinned_id = add_params.pinned_id;
        let override_ds = add_params.target_dataset_id;
        let dataset_locks = add_params.dataset_locks.clone();
        let storage = Arc::clone(&storage);
        let database = Arc::clone(&database);
        let dataset_name = dataset_name.clone();
        let acl_db = acl_db.clone();
        let parent_user_id = add_params.parent_user_id;
        Box::pin(async move {
            persist_data_granting(
                &processed,
                &*storage,
                &*database,
                &dataset_name,
                owner_id,
                tenant_id,
                DatasetGrants {
                    acl_db: acl_db.as_deref(),
                    parent_user_id,
                },
                override_ds,
                dataset_locks.as_deref(),
            )
            .await
            .map(Box::new)
            .map_err(preserve_ingestion_error)
        })
    })
}

// ---------------------------------------------------------------------------
// Pipeline builder
// ---------------------------------------------------------------------------

/// Build a complete ingest [`Pipeline`]: [`DataInput`] → [`ProcessedInput`] → [`Data`].
pub fn build_add_pipeline(
    storage: Arc<dyn StorageTrait>,
    database: Arc<dyn IngestDb>,
    hash_algorithm: HashAlgorithm,
    dataset_name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> Pipeline {
    build_add_pipeline_with_acl(
        storage,
        database,
        hash_algorithm,
        dataset_name,
        owner_id,
        tenant_id,
        None,
    )
}

/// Like [`build_add_pipeline`], but optionally grants ACL permissions on
/// newly created datasets.
pub fn build_add_pipeline_with_acl(
    storage: Arc<dyn StorageTrait>,
    database: Arc<dyn IngestDb>,
    hash_algorithm: HashAlgorithm,
    dataset_name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    acl_db: Option<Arc<dyn AclDb>>,
) -> Pipeline {
    build_add_pipeline_internal(
        storage,
        database,
        hash_algorithm,
        dataset_name,
        owner_id,
        tenant_id,
        acl_db,
        Arc::new(LoaderRegistry::default_registry()),
        AddParamsInjection::default(),
    )
}

/// Internal builder used by both [`build_add_pipeline_with_acl`] and the
/// executor-routed [`AddPipeline::add_with_params`]. Threads
/// [`AddParamsInjection`] into the persist task. The run's `pipeline_runs`
/// trail is written by the
/// [`cognee_core::pipeline_run_registry::DbPipelineWatcher`] wired by
/// [`AddPipeline::with_pipeline_run_repo`] (gap 08-07).
#[allow(clippy::too_many_arguments)]
fn build_add_pipeline_internal(
    storage: Arc<dyn StorageTrait>,
    database: Arc<dyn IngestDb>,
    hash_algorithm: HashAlgorithm,
    dataset_name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    acl_db: Option<Arc<dyn AclDb>>,
    loaders: Arc<LoaderRegistry>,
    add_params: AddParamsInjection,
) -> Pipeline {
    // Locked Decision 4 (LIB-06): the per-input `data_id_fn` operates on
    // the pipeline input (`DataInput`), which has no UUID until
    // `persist_data` runs, so it returns `None` and no item is ever skipped
    // as already completed. (`run_info` carries no data items either way,
    // as in Python since COG-6089.)
    let data_id_fn: DataIdFn = Arc::new(|_v: Arc<dyn Value>| None);
    PipelineBuilder::new_with_task(
        "ingestion.add",
        make_process_input_task_preferring(
            Arc::clone(&storage),
            loaders,
            Arc::clone(&add_params.preferred_loaders),
            hash_algorithm,
            owner_id,
            tenant_id,
            Some(StoredTextLookup {
                database: Arc::clone(&database),
                dataset_name: dataset_name.to_string(),
                target_dataset_id: add_params.target_dataset_id,
            }),
            add_params.upload_root.clone(),
        ),
    )
    .add_task(make_persist_data_task_with_acl_and_params(
        storage,
        database,
        dataset_name.to_string(),
        owner_id,
        tenant_id,
        acl_db,
        add_params,
    ))
    // Persisted pipeline-run name; must match Python (add.py:319) and the
    // canonical "add_pipeline" name DatasetManager::get_status queries.
    .with_name("add_pipeline")
    .with_data_id(data_id_fn)
    .build()
}

// ---------------------------------------------------------------------------
// AddPipeline — convenience wrapper
// ---------------------------------------------------------------------------

/// Ingest pipeline driven by the cognee-core task framework.
///
/// Routes [`add`](Self::add) / [`add_with_params`](Self::add_with_params)
/// through [`cognee_core::pipeline::execute`] so the executor's lifecycle
/// hooks fire and `TaskContext`-aware tasks can publish run-scoped payload
/// (LIB-06 / gap 08-07).
///
/// Backend handles required by [`cognee_core::TaskContextBuilder`]
/// — `thread_pool`, `graph_db`, `vector_db`, `database` — must be attached
/// via the chainable builders before calling `add()`. `AddPipeline::new`
/// does **not** populate them; calling `add()` on an under-configured
/// pipeline returns `IngestionError::MissingBackend { ... }`.
///
/// For composable pipeline-based execution (with concurrency, retry, etc.),
/// use [`build_add_pipeline`] + [`cognee_core::execute`] directly.
///
/// [`cognee_core::execute`]: cognee_core::execute
pub struct AddPipeline {
    storage: Arc<dyn StorageTrait>,
    database: Arc<dyn IngestDb>,
    hash_algorithm: HashAlgorithm,
    acl_db: Option<Arc<dyn AclDb>>,
    // ─── Executor-context handles (LIB-06) ────────────────────────────────
    thread_pool: Option<Arc<dyn CpuPool>>,
    graph_db: Option<Arc<dyn GraphDBTrait>>,
    vector_db: Option<Arc<dyn VectorDB>>,
    db_connection: Option<Arc<dyn RelationalDb>>,
    // ─── Pipeline-run trail (gap 08-07) ───────────────────────────────────
    pipeline_run_repo: Option<Arc<dyn PipelineRunRepository>>,
    // ─── Concurrency (SDK-636) ────────────────────────────────────────────
    dataset_locks: Option<Arc<DatasetLocks>>,
    // ─── Add-time loaders (SDK-1039) ──────────────────────────────────────
    loaders: Arc<LoaderRegistry>,
    // ─── Run-ownership markers (SDK-1039 P22) ─────────────────────────────
    run_ownership_dir: Option<std::path::PathBuf>,
    // ─── Code projects (SDK-1053) ─────────────────────────────────────────
    llm_available: bool,
    repo_sources: crate::resolve_repo::RepoSourceSettings,
    repo_transport: Arc<dyn crate::resolve_repo::RepoTransport>,
    // ─── Spooled uploads (SDK-1694 C5) ────────────────────────────────────
    upload_root: Option<Arc<PathBuf>>,
    // ─── Agent callers (SDK-1883) ─────────────────────────────────────────
    parent_user_id: Option<Uuid>,
}

impl AddPipeline {
    /// Create with the default MD5 hashing (Python-compatible).
    ///
    /// **Note:** `add()` routes through [`cognee_core::pipeline::execute`]
    /// and requires the four executor-context handles attached via
    /// [`with_thread_pool`](Self::with_thread_pool),
    /// [`with_graph_db`](Self::with_graph_db),
    /// [`with_vector_db`](Self::with_vector_db),
    /// [`with_database`](Self::with_database). A missing handle surfaces as
    /// `IngestionError::MissingBackend` at `add()` time.
    pub fn new(storage: Arc<dyn StorageTrait>, database: Arc<dyn IngestDb>) -> Self {
        Self {
            storage,
            database,
            hash_algorithm: HashAlgorithm::default(),
            acl_db: None,
            thread_pool: None,
            graph_db: None,
            vector_db: None,
            db_connection: None,
            pipeline_run_repo: None,
            dataset_locks: None,
            loaders: Arc::new(LoaderRegistry::default_registry()),
            run_ownership_dir: None,
            llm_available: true,
            repo_sources: crate::resolve_repo::RepoSourceSettings::closed(),
            repo_transport: crate::resolve_repo::system_git(),
            upload_root: None,
            parent_user_id: None,
        }
    }

    /// Create with an explicit hash algorithm.
    pub fn new_with_algorithm(
        storage: Arc<dyn StorageTrait>,
        database: Arc<dyn IngestDb>,
        hash_algorithm: HashAlgorithm,
    ) -> Self {
        Self {
            storage,
            database,
            hash_algorithm,
            acl_db: None,
            thread_pool: None,
            graph_db: None,
            vector_db: None,
            db_connection: None,
            pipeline_run_repo: None,
            // Python's add takes the process's one dataset lock registry;
            // `with_dataset_locks` swaps in a host's own.
            dataset_locks: Some(DatasetLocks::global()),
            loaders: Arc::new(LoaderRegistry::default_registry()),
            run_ownership_dir: None,
            llm_available: true,
            repo_sources: crate::resolve_repo::RepoSourceSettings::closed(),
            repo_transport: crate::resolve_repo::system_git(),
            upload_root: None,
            parent_user_id: None,
        }
    }

    /// Enable ACL permission grants on newly created datasets.
    ///
    /// When set, the pipeline grants all four permissions (read, write, delete,
    /// share) to the owner on each newly created dataset, matching Python's
    /// `create_authorized_dataset()` behavior.
    pub fn with_acl_db(mut self, acl_db: Arc<dyn AclDb>) -> Self {
        self.acl_db = Some(acl_db);
        self
    }

    /// Grant `parent_user_id` too, beside the owner, on every dataset this
    /// pipeline creates — the human owner of an agent/service caller, as
    /// Python's `create_authorized_dataset` grants `user.parent_user_id`.
    ///
    /// The same rules as the owner's grant: only a dataset created by this
    /// pipeline (never an existing one, never the by-id path), only with an
    /// ACL ([`Self::with_acl_db`]), and nothing more when the parent is the
    /// owner. OSS has no user store, so the id is granted as given: pass an
    /// already-resolved parent (Python skips a parent that no longer
    /// resolves to a user, which the caller has to do here). `None` (the
    /// default) grants the owner only.
    pub fn with_parent_user(mut self, parent_user_id: Option<Uuid>) -> Self {
        self.parent_user_id = parent_user_id;
        self
    }

    /// The parent user wired with [`Self::with_parent_user`], if any. An
    /// operation that creates a dataset outside `add` (a background
    /// `improve`) grants it through the same rules.
    pub fn parent_user(&self) -> Option<Uuid> {
        self.parent_user_id
    }

    /// The ACL store wired with [`Self::with_acl_db`], if any. An operation
    /// that resolves or creates a dataset outside `add` (a background
    /// `improve`) authorizes and grants through the same store.
    pub fn acl_db(&self) -> Option<&Arc<dyn AclDb>> {
        self.acl_db.as_ref()
    }

    /// Serialize dataset create-and-grant against other writers of the same
    /// dataset identity in this process.
    ///
    /// Only embedders that serve concurrent requests need this — an HTTP
    /// server whose `POST /v1/datasets` handler shares the same
    /// [`DatasetLocks`] registry. Without it an `add` can resolve a dataset
    /// row that a concurrent create is about to roll back, and the data it
    /// writes is left pointing at a dataset that no longer exists. See
    /// [`crate::dataset_locks`].
    ///
    /// Left unset the pipeline behaves exactly as before, which is what the
    /// CLI and the library facade want: one caller, nothing to serialize
    /// against.
    pub fn with_dataset_locks(mut self, locks: Arc<DatasetLocks>) -> Self {
        self.dataset_locks = Some(locks);
        self
    }

    /// The dataset lock registry wired with [`Self::with_dataset_locks`], if
    /// any. An operation that holds a dataset across `add` calls (`improve`)
    /// must hold it in this registry, so the `add` rides on its hold.
    pub fn dataset_locks(&self) -> Option<&Arc<DatasetLocks>> {
        self.dataset_locks.as_ref()
    }

    /// Hold a run-ownership marker under `dir` for every `add` run and record
    /// it in the run's `STARTED` row as `{"recovery_lock": …}`, as Python's
    /// `run_tasks` does for every pipeline (`run_tasks.py:96`,
    /// `log_pipeline_run_start.py:27`). Startup recovery can then prove an
    /// `add` run abandoned and close it (`add` has no rollback, as in Python's
    /// `ROLLBACK_HANDLERS`). Unset, the row is `{}` and never recovered.
    pub fn with_run_ownership_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.run_ownership_dir = Some(dir.into());
        self
    }

    /// Extract text at `add` with `loaders` instead of
    /// [`LoaderRegistry::default_registry`].
    ///
    /// Python runs its image and audio loaders at `add`, so an embedder that
    /// has an LLM or a transcriber passes a registry with
    /// [`LoaderRegistry::register_image_loader`] /
    /// [`LoaderRegistry::register_audio_loader`]. Without one, an image or
    /// audio input fails with [`IngestionError::UnsupportedDocumentType`].
    pub fn with_loader_registry(mut self, loaders: Arc<LoaderRegistry>) -> Self {
        self.loaders = loaders;
        self
    }

    /// The directory a host spooled this add's client uploads into: a
    /// [`DataInput::FilePath`] under it is an upload, not a file of the
    /// host's, so its row records no source location
    /// (`external_metadata._cognee.source_uri`), as Python records none for
    /// an upload (`ingest_data.py:180-188`). An explicit `source_uri` in the
    /// item's metadata still wins. Unset (the default), every local file is
    /// its own source.
    pub fn with_upload_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.upload_root = Some(Arc::new(root.into()));
        self
    }

    /// Whether a usable LLM is configured (default `true`).
    ///
    /// Only a code-project directory reads it: without an LLM its document
    /// files are left out instead of added, because their routes need one
    /// (Python's `resolve_code_repository` checks `LLM_API_KEY`). The code
    /// graph itself never does. See [`crate::code_repo`].
    pub fn with_llm_available(mut self, available: bool) -> Self {
        self.llm_available = available;
        self
    }

    /// Where remote repositories are cloned, whether outbound requests may
    /// be made (`code_graph.clones_dir`, `ALLOW_HTTP_REQUESTS`) and which
    /// local repository paths may be read. Read by `add` for every URL input
    /// (a web page to fetch or a GitHub/GitLab repository to clone) and by
    /// `remember(content_type="code")`.
    ///
    /// The default is fail-closed: the default clones directory, with URL
    /// inputs refused (Python's API default). SDK, CLI and binding
    /// hosts pass [`RepoSourceSettings::new`] with `api_request = false`.
    ///
    /// [`RepoSourceSettings::new`]: crate::resolve_repo::RepoSourceSettings::new
    pub fn with_repo_sources(mut self, settings: crate::resolve_repo::RepoSourceSettings) -> Self {
        self.repo_sources = settings;
        self
    }

    /// The settings wired with [`Self::with_repo_sources`].
    pub fn repo_sources(&self) -> &crate::resolve_repo::RepoSourceSettings {
        &self.repo_sources
    }

    /// Reach git (and the outbound-URL check before a clone) through
    /// `transport` instead of [`crate::resolve_repo::SystemGit`]. For tests.
    pub fn with_repo_transport(
        mut self,
        transport: Arc<dyn crate::resolve_repo::RepoTransport>,
    ) -> Self {
        self.repo_transport = transport;
        self
    }

    /// The transport wired with [`Self::with_repo_transport`].
    pub fn repo_transport(&self) -> &Arc<dyn crate::resolve_repo::RepoTransport> {
        &self.repo_transport
    }

    /// Attach the CPU pool used by [`cognee_core::TaskContext`].
    pub fn with_thread_pool(mut self, pool: Arc<dyn CpuPool>) -> Self {
        self.thread_pool = Some(pool);
        self
    }

    /// Attach the graph database backend used by [`cognee_core::TaskContext`].
    pub fn with_graph_db(mut self, graph: Arc<dyn GraphDBTrait>) -> Self {
        self.graph_db = Some(graph);
        self
    }

    /// Attach the vector database backend used by [`cognee_core::TaskContext`].
    pub fn with_vector_db(mut self, vectors: Arc<dyn VectorDB>) -> Self {
        self.vector_db = Some(vectors);
        self
    }

    /// Attach the relational [`RelationalDb`] used by
    /// [`cognee_core::TaskContext`]. This is the same SeaORM handle the
    /// SQL-backed `IngestDb` is built on.
    pub fn with_database(mut self, db: Arc<dyn RelationalDb>) -> Self {
        self.db_connection = Some(db);
        self
    }

    /// Attach the `PipelineRunRepository` used to persist the
    /// `pipeline_runs` trail (gap 08-07).
    ///
    /// Embedded callers pass `Arc::new(NoopPipelineRunRepository::new())`
    /// (or simply omit this call — the pipeline defaults to no-op). CLI
    /// and HTTP callers pass `Arc::new(SeaOrmPipelineRunRepository::new(db))`
    /// so the rows surface in `/api/v1/activity/pipeline-runs`.
    pub fn with_pipeline_run_repo(mut self, repo: Arc<dyn PipelineRunRepository>) -> Self {
        self.pipeline_run_repo = Some(repo);
        self
    }

    #[instrument(
        name = "ingestion.add",
        skip(self, inputs),
        fields(dataset_name, owner_id = %owner_id, inputs_count = inputs.len())
    )]
    pub async fn add(
        &self,
        inputs: Vec<DataInput>,
        dataset_name: &str,
        owner_id: Uuid,
        tenant_id: Option<Uuid>,
    ) -> Result<Vec<Data>, Box<dyn std::error::Error>> {
        self.add_with_params(
            inputs,
            dataset_name,
            owner_id,
            tenant_id,
            &AddParams::default(),
        )
        .await
    }

    /// Store a resolved code repository as its one code-repo `Data` row,
    /// without cognifying it. Python's `add_code_repository`.
    ///
    /// `remember(content_type="code")` builds the graph itself and needs the
    /// row only for its id and its dataset listing. It is the same manifest
    /// item `add(<repo>)` ingests ([`crate::code_repo::resolve_code_repository`]),
    /// without the repository's documents (`include_documents = false`).
    /// `dataset_id` targets an existing dataset by id, as
    /// [`AddParams::dataset_id`] does (a shared dataset); `None` resolves
    /// `dataset_name` for the owner. `source_url` (credential-free) records a
    /// cloned repository's remote as `system_metadata["repo_url"]`.
    ///
    /// A relative `repo_path` is resolved against the working directory
    /// (symlinks too, as a directory `add` and Python's `resolve()` do), so the
    /// stored `repo_path`, and the row id pinned to it, never depend on where
    /// a later cognify runs.
    ///
    /// # Errors
    ///
    /// The path cannot be resolved, the manifest cannot be built (an
    /// unreadable directory), what
    /// [`add`](Self::add) raises, and [`IngestionError::CodeRepositoryMissing`]
    /// when the add stored no row.
    pub async fn add_code_repository(
        &self,
        repo_path: &std::path::Path,
        dataset_name: &str,
        owner_id: Uuid,
        tenant_id: Option<Uuid>,
        dataset_id: Option<Uuid>,
        source_url: Option<&str>,
    ) -> Result<Data, Box<dyn std::error::Error>> {
        self.add_code_repository_with_attributes(
            repo_path,
            dataset_name,
            owner_id,
            tenant_id,
            dataset_id,
            source_url,
            crate::code_repo::CodeRepositoryAttributes::default(),
        )
        .await
    }

    /// [`add_code_repository`](Self::add_code_repository), with the label,
    /// `external_metadata` and node set the caller gave the repository
    /// (Python's `split_repository_spec` attributes, which
    /// `resolve_code_repository` puts on the manifest row). A label replaces
    /// the default `code_repo:<directory name>`; the node set is recorded as
    /// an `add` call's [`AddParams::node_set`] is (the `node_set` column and
    /// `external_metadata["node_set"]`), which is where the code graph run
    /// reads the tag every code node gets.
    ///
    /// # Errors
    ///
    /// As [`add_code_repository`](Self::add_code_repository), and an invalid
    /// node set name (Python's `validate_node_set_names`).
    #[allow(
        clippy::too_many_arguments,
        reason = "add_code_repository's arguments plus the repository's attributes"
    )]
    pub async fn add_code_repository_with_attributes(
        &self,
        repo_path: &std::path::Path,
        dataset_name: &str,
        owner_id: Uuid,
        tenant_id: Option<Uuid>,
        dataset_id: Option<Uuid>,
        source_url: Option<&str>,
        attributes: crate::code_repo::CodeRepositoryAttributes,
    ) -> Result<Data, Box<dyn std::error::Error>> {
        let directory = repo_path.to_path_buf();
        let source_url = source_url.map(str::to_string);
        let resolved = tokio::task::spawn_blocking(move || {
            let directory = std::fs::canonicalize(&directory)?;
            // No documents are resolved, so no loader decides any.
            crate::code_repo::resolve_code_repository(
                &directory,
                false,
                true,
                source_url.as_deref(),
                &std::collections::HashSet::new(),
            )
        })
        .await
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)??;
        let crate::code_repo::CodeRepositoryAttributes {
            label,
            external_metadata,
            node_set,
        } = attributes;
        let manifest_item = match resolved.manifest_item {
            DataInput::DataItem {
                data,
                label: default_label,
                external_metadata: _,
                system_metadata,
            } => DataInput::DataItem {
                data,
                label: label.or(default_label),
                external_metadata,
                system_metadata,
            },
            other => other,
        };
        let params = AddParams {
            dataset_id,
            node_set,
            ..AddParams::default()
        };
        let rows = self
            .add_with_params(
                vec![manifest_item],
                dataset_name,
                owner_id,
                tenant_id,
                &params,
            )
            .await?;
        rows.into_iter().next().ok_or_else(|| {
            Box::new(IngestionError::CodeRepositoryMissing {
                repo_path: repo_path.display().to_string(),
            }) as Box<dyn std::error::Error>
        })
    }

    /// Like [`add`](Self::add), but accepts additional optional parameters.
    #[instrument(
        name = "ingestion.add_with_params",
        skip(self, inputs, params),
        fields(dataset_name, owner_id = %owner_id, inputs_count = inputs.len())
    )]
    pub async fn add_with_params(
        &self,
        inputs: Vec<DataInput>,
        dataset_name: &str,
        owner_id: Uuid,
        tenant_id: Option<Uuid>,
        params: &AddParams,
    ) -> Result<Vec<Data>, Box<dyn std::error::Error>> {
        // ── Resolve executor-context handles ─────────────────────────────
        let thread_pool = self
            .thread_pool
            .clone()
            .ok_or(IngestionError::MissingBackend {
                which: "thread_pool",
            })?;
        let graph_db = self
            .graph_db
            .clone()
            .ok_or(IngestionError::MissingBackend { which: "graph_db" })?;
        let vector_db = self
            .vector_db
            .clone()
            .ok_or(IngestionError::MissingBackend { which: "vector_db" })?;
        let db_connection = self
            .db_connection
            .clone()
            .ok_or(IngestionError::MissingBackend { which: "database" })?;

        // ── Validate node sets before anything is stored ─────────────────
        // Python's `ingest_data` checks the call's `node_set` and every
        // DataItem's `external_metadata["node_set"]` first, so a bad name
        // fails the whole call rather than one item mid-run. (`process_input`
        // and `persist_data*` check their own input again — each is a public
        // entry point of its own, and the repeat is one metadata parse per
        // item.)
        validate_add_inputs(&inputs, params.node_set.as_deref())?;
        // Python `add()` checks the branch before anything is written, and
        // before the name can reach git.
        if let Some(branch) = params.branch.as_deref() {
            crate::resolve_repo::check_branch_name(branch)?;
        }
        // ── Outbound requests (Python `require_http_requests_allowed_for`)
        // Before anything is written or fetched: a URL among the inputs
        // (a web page to fetch or a repository to clone) needs the
        // `ALLOW_HTTP_REQUESTS` gate open, so a refused call leaves nothing
        // behind and a background run's refusal reaches the caller.
        if inputs.iter().any(names_a_url) {
            self.repo_sources.http_requests.require_allowed()?;
        }
        // ── Repository URLs (Python `resolve_code_repository_url`) ───────
        // A GitHub/GitLab repository URL is a code project, not a web page:
        // it is shallow-cloned and resolved like a local project directory.
        let inputs = self
            .resolve_repository_urls(inputs, params.branch.as_deref())
            .await?;
        // ── Directories (Python `resolve_data_directories`) ──────────────
        // A code project becomes one repo manifest item plus its documents;
        // any other directory its files. Walks and hashes files, so it runs
        // off the executor.
        let inputs = if inputs
            .iter()
            .any(|input| matches!(input, DataInput::FilePath(_)))
        {
            let llm_available = self.llm_available;
            let document_extensions = self.loaders.document_extensions();
            // Every file a directory yields is checked against the caller's
            // roots, as Python checks each one (SDK-1704).
            let allowed_roots = self.repo_sources.local_roots();
            tokio::task::spawn_blocking(move || {
                crate::code_repo::resolve_data_directories(
                    inputs,
                    llm_available,
                    &document_extensions,
                    allowed_roots.as_deref(),
                )
            })
            .await
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)??
        } else {
            inputs
        };
        // A pin names one row, so it can only go with one item (Python's
        // `update()` refuses a list, `update.py:201-206`).
        if params.pinned_id.is_some() && inputs.len() != 1 {
            return Err(IngestionError::PinnedIdNeedsOneItem {
                items: inputs.len(),
            }
            .into());
        }

        // ── A dataset being re-embedded (Python's `DatasetReembedIncompleteError`)
        // Python refuses it on entering the dataset's context, before any
        // item is stored. The dataset's `dataset_database` row says so; it is
        // read without opening the dataset's stores, and a dataset with no
        // row (a new one, or no per-dataset storage) has nothing to refuse.
        refuse_unfinished_reembed(&*db_connection, dataset_name, owner_id, tenant_id, params)
            .await?;

        // ── Add-params injected per item (Decision 7) ────────────────────
        let add_params_inj = AddParamsInjection {
            node_set: params.node_set.clone(),
            importance_weight: params.importance_weight,
            target_dataset_id: params.dataset_id,
            pinned_id: params.pinned_id,
            dataset_locks: self.dataset_locks.clone(),
            preferred_loaders: Arc::new(loader_names(params.preferred_loaders.as_deref())),
            upload_root: self.upload_root.clone(),
            parent_user_id: self.parent_user_id,
        };

        // ── Build the typed pipeline ─────────────────────────────────────
        let mut pipeline = build_add_pipeline_internal(
            Arc::clone(&self.storage),
            Arc::clone(&self.database),
            self.hash_algorithm,
            dataset_name,
            owner_id,
            tenant_id,
            self.acl_db.clone(),
            Arc::clone(&self.loaders),
            add_params_inj,
        );

        // ── Build the TaskContext ────────────────────────────────────────
        // The executor re-derives `PipelineRunInfo.pipeline_id` from
        // `(pipeline.name, user_id, dataset_id)` — see
        // `cognee_core::pipeline::execute` and `deterministic_pipeline_id`.
        // We carry `pipeline.id` here as the placeholder; the watcher
        // observes the derived value.
        let pipeline_ctx = PipelineContext {
            pipeline_id: pipeline.id,
            pipeline_name: pipeline.name.clone().unwrap_or_default(),
            user_id: Some(owner_id),
            tenant_id,
            dataset_id: params.dataset_id,
            current_data: None,
            run_id: None,
            user_email: None,
            provenance_visited: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        };

        let (_cancel_handle, ctx) = TaskContextBuilder::new()
            .thread_pool(thread_pool)
            .database(db_connection)
            .graph_db(graph_db)
            .vector_db(vector_db)
            .pipeline_context(pipeline_ctx)
            .build()
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)?;
        let ctx = Arc::new(ctx);

        // ── Erase typed inputs ───────────────────────────────────────────
        let typed_inputs: Vec<Arc<dyn Value>> = inputs
            .into_iter()
            .map(|i| Arc::new(i) as Arc<dyn Value>)
            .collect();

        // ── Run the executor (gap 08-07 Decision 11: DbPipelineWatcher
        //    persists the `pipeline_runs` trail; defaults to a
        //    no-op repo when the caller hasn't attached one). ───────────────
        let pipeline_run_repo = self
            .pipeline_run_repo
            .clone()
            .unwrap_or_else(cognee_database::NoopPipelineRunRepository::arc);
        let watcher = DbPipelineWatcher::new(pipeline_run_repo);
        // The run's ownership marker (Python `pipeline_run_ownership()`),
        // taken right before the run so no early return can strand it.
        let mut ownership = self
            .run_ownership_dir
            .as_deref()
            .map(cognee_core::RunOwnership::acquire);
        pipeline.recovery_lock = ownership
            .as_ref()
            .and_then(cognee_core::RunOwnership::token);
        let executed = cognee_core::pipeline::execute(&pipeline, typed_inputs, ctx, &watcher).await;
        // The executor wrote the run's terminal row either way: nothing is
        // left to recover, so the marker goes (Python `ownership.closed`) —
        // unless that write failed, which leaves the run `STARTED` for
        // startup recovery to retire.
        if let Some(ownership) = ownership.as_mut()
            && !watcher.terminal_write_failed()
        {
            ownership.mark_closed();
        }
        let outputs = executed.map_err(|e| Box::new(e) as Box<dyn std::error::Error>)?;

        extract_data_outputs(outputs)
    }
}

/// Refuse an add into a dataset whose re-embed has not finished: the
/// dataset named by `params.dataset_id`, else the caller's dataset of that
/// name in the tenant, when it exists and its `dataset_database` row records
/// a re-embed ([`cognee_database::unfinished_reembed`]).
async fn refuse_unfinished_reembed(
    db: &dyn RelationalDb,
    dataset_name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    params: &AddParams,
) -> Result<(), Box<dyn std::error::Error>> {
    let dataset_id = match params.dataset_id {
        Some(id) => Some(id),
        None => IngestDb::get_dataset_by_name_in_tenant(db, dataset_name, owner_id, tenant_id)
            .await?
            .map(|dataset| dataset.id),
    };
    let Some(dataset_id) = dataset_id else {
        return Ok(());
    };
    match cognee_database::unfinished_reembed(db, dataset_id).await? {
        Some(refusal) => Err(Box::new(IngestionError::from(refusal))),
        None => Ok(()),
    }
}

/// Whether `add` would fetch `input` as a web page or clone it as a
/// repository (Python `_names_a_url`): a URL input, bare or inside a
/// `DataItem`.
fn names_a_url(input: &DataInput) -> bool {
    match input {
        DataInput::Url(_) => true,
        DataInput::DataItem { data, .. } => names_a_url(data),
        _ => false,
    }
}

impl AddPipeline {
    /// Replace every GitHub/GitLab repository URL among `inputs`
    /// ([`crate::resolve_repo::code_repo_clone_url`]) with its clone's one
    /// repo manifest item plus its documents, in place (Python
    /// `resolve_data_directories` → `resolve_code_repository_url`). The
    /// manifest records the credential-free URL as `repo_url`; its data id
    /// is keyed on the default branch's clone
    /// ([`crate::code_repo::code_repo_stamp_identity`]). Other inputs pass
    /// through unchanged.
    async fn resolve_repository_urls(
        &self,
        inputs: Vec<DataInput>,
        branch: Option<&str>,
    ) -> Result<Vec<DataInput>, Box<dyn std::error::Error>> {
        let is_repository_url = |input: &DataInput| {
            matches!(input, DataInput::Url(url)
                if crate::resolve_repo::code_repo_clone_url(url).is_some())
        };
        if !inputs.iter().any(is_repository_url) {
            return Ok(inputs);
        }
        let mut resolved = Vec::with_capacity(inputs.len());
        for input in inputs {
            let DataInput::Url(url) = &input else {
                resolved.push(input);
                continue;
            };
            let Some(clone_url) = crate::resolve_repo::code_repo_clone_url(url) else {
                resolved.push(input);
                continue;
            };
            let repo_path = crate::resolve_repo::resolve_repo_source(
                &clone_url,
                &self.repo_sources,
                None,
                branch,
                self.repo_transport.as_ref(),
            )
            .await?;
            let source_url = crate::resolve_repo::redact_repo_spec(&clone_url);
            let llm_available = self.llm_available;
            let document_extensions = self.loaders.document_extensions();
            let repository = tokio::task::spawn_blocking(move || {
                crate::code_repo::resolve_code_repository(
                    &repo_path,
                    true,
                    llm_available,
                    Some(&source_url),
                    &document_extensions,
                )
            })
            .await
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)??;
            resolved.push(repository.manifest_item);
            resolved.extend(
                repository
                    .document_paths
                    .iter()
                    .map(|document| DataInput::FilePath(document.to_string_lossy().into_owned())),
            );
        }
        Ok(resolved)
    }
}

// ---------------------------------------------------------------------------
// Output extraction (Decision 9)
// ---------------------------------------------------------------------------

/// Downcast the executor's [`Arc<dyn Value>`] outputs back to the concrete
/// [`Data`] type the convenience function promises.
///
/// Returns [`IngestionError::OutputTypeMismatch`] when the downcast fails —
/// a programmer error indicating the pipeline's last task does not emit
/// `Data`.
fn extract_data_outputs(
    outputs: Vec<Arc<dyn Value>>,
) -> Result<Vec<Data>, Box<dyn std::error::Error>> {
    let mut data_vec = Vec::with_capacity(outputs.len());
    for o in outputs {
        // Explicit deref through `Arc` to reach the inner `dyn Value`, then
        // call `as_any` via vtable dispatch. Without this, method resolution
        // finds `<Arc<dyn Value> as Value>::as_any()` (via the blanket impl)
        // which downcasts to `Arc<dyn Value>` and never to `Data`. Mirrors
        // the pattern in `cognee_core::task::Task::borrow_input`.
        let d = (*o).as_any().downcast_ref::<Data>().cloned().ok_or(
            IngestionError::OutputTypeMismatch {
                expected: "Data",
                actual: "unknown",
            },
        )?;
        data_vec.push(d);
    }
    Ok(data_vec)
}

// ---------------------------------------------------------------------------
// IngestionError
// ---------------------------------------------------------------------------

/// Error returned by [`AddPipeline::add`] when a required executor-context
/// handle was not attached, or when the pipeline's typed output cannot be
/// downcast to [`Data`].
#[derive(Debug, thiserror::Error)]
pub enum IngestionError {
    /// The dataset has an unfinished re-embed (Python's
    /// `DatasetReembedIncompleteError`, 409): its vectors are in two states,
    /// so nothing is added to it until the re-embed finishes.
    #[error(transparent)]
    DatasetReembedIncomplete(#[from] cognee_database::DatasetReembedIncomplete),
    /// A required `AddPipeline` builder field was not attached before
    /// calling `add()`.
    #[error("AddPipeline missing required backend: {which}")]
    MissingBackend { which: &'static str },
    /// The executor returned an output the pipeline cannot downcast to the
    /// expected concrete type.
    #[error("AddPipeline output type mismatch: expected {expected}, actual {actual}")]
    OutputTypeMismatch {
        expected: &'static str,
        actual: &'static str,
    },
    /// A `DataInput::Url` was supplied but the `html-loader` feature (which
    /// provides URL crawling/fetching) is not enabled in this build.
    #[error("URL ingestion requires the `html-loader` feature to be enabled")]
    UrlIngestionUnavailable,
    /// A `DataInput::S3Path` was supplied. S3 ingestion is not yet implemented
    /// (decision D3); the loader-dispatch path must not store raw S3 bytes.
    #[error("S3 ingestion is not yet implemented")]
    S3IngestionUnavailable,
    /// No loader is registered for the document type derived from the input's
    /// extension (the relevant loader feature is disabled in this build).
    #[error("Unsupported document type at ingest: {document_type}")]
    UnsupportedDocumentType { document_type: String },
    /// No add-time loader claims the file: neither its name's extension nor
    /// the extension its bytes sniff as is handled with the sniffed MIME type.
    /// Python raises "No loader found" (`LoaderEngine.load_file`).
    #[error("No loader found for a '{extension}' file of type '{mime_type}'")]
    NoLoaderForFile {
        extension: String,
        mime_type: String,
    },
    /// The file was routed to the image loader by its content, but its name
    /// does not carry an image extension, so the vision call has no MIME type
    /// (Python: `ValueError: Could not determine MIME type for image file`).
    #[error("Could not determine MIME type for image file: {name}. Is the extension correct?")]
    ImageMimeTypeUndetermined { name: String },
    /// A `Binary` upload whose name cannot be stored as
    /// `<content_hash>/<file name>`: its file name part (after the last `/`
    /// or `\`) is empty, `.` or `..`, holds a NUL byte, or is longer than 255
    /// bytes.
    #[error("Invalid upload name {name:?}: {reason}")]
    InvalidUploadName { name: String, reason: &'static str },
    /// A node set — the add call's or one in a data item's
    /// `external_metadata["node_set"]` — is not a list of non-empty names.
    /// Port of Python's `InvalidNodeSetError`, a 400-class client error.
    #[error("Invalid node_set: {reason}")]
    InvalidNodeSet { reason: String },
    /// A data item's `system_metadata` is not a JSON object or `null`
    /// (Python types `DataItem.system_metadata` as `dict | None`). A
    /// 400-class client error, refused before anything is stored.
    #[error("Invalid system_metadata: {reason}")]
    InvalidSystemMetadata { reason: String },
    /// An add pinned to a data id ([`AddParams::pinned_id`]) got a number of
    /// items other than one.
    #[error("A pinned add replaces exactly one item; got {items}.")]
    PinnedIdNeedsOneItem { items: usize },
    /// The pinned data id names a row of another dataset. The owning dataset
    /// is deliberately not named: it would tell a caller with no access to it
    /// which dataset holds the id.
    #[error("Data id {data_id} is not available in dataset {dataset_id}.")]
    PinnedIdNotInDataset { data_id: Uuid, dataset_id: Uuid },
    /// [`AddPipeline::add_code_repository`] stored no row for the repository
    /// (Python's "was added but its data record ... is missing").
    #[error("Code repository '{repo_path}' was added but its data record is missing.")]
    CodeRepositoryMissing { repo_path: String },
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    #[test]
    fn loader_names_keep_the_callers_order() {
        let pairs = vec![
            ("unstructured_loader".to_string(), String::new()),
            ("text_loader".to_string(), String::new()),
            ("csv_loader".to_string(), String::new()),
        ];
        assert_eq!(
            loader_names(Some(&pairs)),
            ["unstructured_loader", "text_loader", "csv_loader"]
        );
        assert!(loader_names(None).is_empty());
    }
    use cognee_database::ops::data::{DataRowSnapshot, RowRefresh};
    use cognee_database::{connect, initialize, ops};
    use cognee_graph::MockGraphDB;
    #[cfg(feature = "html-loader")]
    use cognee_storage::LocalStorage;
    use cognee_storage::MockStorage;
    use cognee_vector::MockVectorDB;
    #[cfg(feature = "html-loader")]
    use mockito::{Server, ServerGuard};
    use std::io::Write;
    use tempfile::NamedTempFile;

    /// Python's image loader claims `jpeg`, `jpe` and `tiff` at `add`, which
    /// its cognify-time `EXTENSION_TO_DOCUMENT_CLASS` lacks (SDK-1039 P15); the
    /// route needs the MIME type as well (P20).
    #[test]
    fn add_time_routing_claims_python_image_loader_extensions() {
        use crate::file_type::{FileType, route_loader};
        let sniffed = |mime: &str, ext: &str| FileType {
            mime: mime.to_string(),
            extension: ext.to_string(),
        };
        for (ext, mime, sniffed_ext) in [
            ("jpeg", "image/jpeg", "jpg"),
            ("JPEG", "image/jpeg", "jpg"),
            ("jpe", "image/jpeg", "jpg"),
            ("tiff", "image/tiff", "tif"),
            ("png", "image/png", "png"),
            ("jpg", "image/jpeg", "jpg"),
            ("tif", "image/tiff", "tif"),
        ] {
            assert_eq!(
                route_loader(ext, &sniffed(mime, sniffed_ext)),
                Some("image"),
                "{ext}"
            );
        }
        assert_eq!(
            route_loader("wav", &sniffed("audio/x-wav", "wav")),
            Some("audio")
        );
        assert_eq!(
            route_loader("pdf", &sniffed("application/pdf", "pdf")),
            Some("pdf")
        );
        assert_eq!(
            route_loader("unknown-ext", &sniffed("text/plain", "txt")),
            Some("text")
        );
        assert_eq!(
            route_loader("", &sniffed("text/plain", "txt")),
            Some("text")
        );
    }

    async fn make_pipeline() -> (AddPipeline, Arc<cognee_database::DatabaseConnection>) {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let db = Arc::new(db);
        let storage: Arc<dyn StorageTrait> = Arc::new(MockStorage::new());
        let pipeline = AddPipeline::new(storage, db.clone() as Arc<dyn IngestDb>)
            .with_thread_pool(Arc::new(RayonThreadPool::with_default_threads().unwrap()))
            .with_graph_db(Arc::new(MockGraphDB::new()))
            .with_vector_db(Arc::new(MockVectorDB::new()))
            .with_database(db.clone());
        (pipeline, db)
    }

    #[cfg(feature = "html-loader")]
    async fn server_with_robots() -> ServerGuard {
        let mut server = Server::new_async().await;
        server
            .mock("GET", "/robots.txt")
            .with_status(404)
            .create_async()
            .await;
        server
    }

    /// SDK-1694 O10: a fetched binary whose type no loader takes is refused
    /// at add, as a file no loader claims is, instead of becoming a `bin` row
    /// that cognify would read as text and fail on. Nothing is stored.
    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn test_process_input_url_refuses_a_binary_no_loader_claims() {
        let mut server = server_with_robots().await;
        let url = format!("{}/blob", server.url());
        let _mock = server
            .mock("GET", "/blob")
            .with_header("content-type", "audio/x-unknown")
            .with_body(vec![0x00, 0xFF, 0x13, 0x37])
            .create_async()
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());

        let err = process_input(
            &DataInput::Url(url),
            &storage,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap_err();

        assert!(
            matches!(
                err.downcast_ref::<IngestionError>(),
                Some(IngestionError::NoLoaderForFile { extension, .. }) if extension == "bin"
            ),
            "{err}"
        );
        assert_eq!(
            std::fs::read_dir(temp_dir.path())
                .map(|d| d.count())
                .unwrap_or(0),
            0,
            "nothing is stored"
        );
    }

    /// A TIFF fetched from a URL is a `tif` row the image loader reads.
    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn test_process_input_url_stores_a_tiff_as_tif() {
        let mut server = server_with_robots().await;
        let url = format!("{}/scan.tiff", server.url());
        let _mock = server
            .mock("GET", "/scan.tiff")
            .with_header("content-type", "image/tiff")
            .with_body(b"II*\x00fake")
            .create_async()
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());

        let processed = process_input(
            &DataInput::Url(url),
            &storage,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(processed.stored_extension, "tif");
        assert_eq!(
            processed.storage_location,
            format!("fetched_{}.tif", processed.content_hash)
        );
    }

    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn test_process_input_url_html_stores_the_raw_page_as_text() {
        let mut server = server_with_robots().await;
        let html = "<html><head><title>Example</title><style>.x{display:none}</style></head><body><h1>Visible text</h1><script>hidden()</script></body></html>";
        let url = format!("{}/page.html", server.url());
        let _mock = server
            .mock("GET", "/page.html")
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(html)
            .create_async()
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());

        let processed = process_input(
            &DataInput::Url(url.clone()),
            &storage,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();

        // Python stores the page whole: the hash, the size and both stored
        // files describe the raw HTML (`ingest_data.py:315-331`).
        let hash =
            crate::content_hasher::ContentHasher::hash_content(html.as_bytes(), HashAlgorithm::Md5);
        assert_eq!(processed.content_hash, hash);
        assert_eq!(processed.raw_content_hash, hash);
        assert_eq!(processed.data_size, html.len() as i64);
        assert_eq!(processed.name, format!("text_{hash}"));

        let raw_source_uri = processed.raw_source_uri.as_ref().unwrap();
        assert!(raw_source_uri.ends_with(&format!("text_{hash}.html")));
        assert_eq!(
            storage.retrieve(raw_source_uri).await.unwrap(),
            html.as_bytes()
        );
        assert!(
            processed
                .raw_data_uri
                .ends_with(&format!("text_{hash}.txt"))
        );
        assert_eq!(
            storage.retrieve(&processed.raw_data_uri).await.unwrap(),
            html.as_bytes()
        );
        assert_eq!(processed.stored_extension, "txt");
        assert_eq!(processed.stored_mime_type, "text/plain");
        assert_eq!(processed.original_extension, "txt");
        assert_eq!(processed.original_mime_type, "text/plain");
        assert_eq!(processed.loader_engine, "text_loader");
        assert_eq!(processed.original_location, *raw_source_uri);

        let metadata: serde_json::Value =
            serde_json::from_str(processed.external_metadata.as_ref().unwrap()).unwrap();
        assert_eq!(
            metadata,
            serde_json::json!({"_cognee": {"source_uri": url}})
        );
    }

    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn test_persist_data_url_html_uses_text_payload_and_raw_html_original_location() {
        let mut server = server_with_robots().await;
        let url = format!("{}/page", server.url());
        let html = "<html><head><title>XHTML</title></head><body>XHTML body</body></html>";
        let _mock = server
            .mock("GET", "/page")
            .with_header("content-type", "application/xhtml+xml")
            .with_body(html)
            .create_async()
            .await;
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());
        let owner_id = Uuid::new_v4();

        let processed = process_input(
            &DataInput::Url(url),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        let data = persist_data(&processed, &storage, &db, "url-html", owner_id, None)
            .await
            .unwrap();

        assert_eq!(data.extension, "txt");
        assert_eq!(data.mime_type, "text/plain");
        assert!(data.raw_data_location.ends_with(".txt"));
        assert!(data.original_data_location.ends_with(".html"));
        assert_ne!(data.raw_data_location, data.original_data_location);
        assert_eq!(
            storage
                .retrieve(&data.original_data_location)
                .await
                .unwrap(),
            html.as_bytes()
        );
        assert_eq!(data.original_extension.as_deref(), Some("txt"));
        assert_eq!(data.original_mime_type.as_deref(), Some("text/plain"));
        assert_eq!(data.loader_engine.as_deref(), Some("text_loader"));
    }

    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn test_data_item_url_merges_metadata_and_preserves_label() {
        let mut server = server_with_robots().await;
        let url = format!("{}/wrapped", server.url());
        let _mock = server
            .mock("GET", "/wrapped")
            .with_header("content-type", "text/html")
            .with_body("<html><head><title>Wrapped</title></head><body>Wrapped body</body></html>")
            .create_async()
            .await;
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());
        let owner_id = Uuid::new_v4();
        let processed = process_input(
            &DataInput::DataItem {
                data: Box::new(DataInput::Url(url.clone())),
                label: Some("wrapped-label".to_string()),
                external_metadata: Some(r#"{"custom":"keep","rank":7}"#.to_string()),
                system_metadata: None,
            },
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        let data = persist_data(&processed, &storage, &db, "wrapped-url", owner_id, None)
            .await
            .unwrap();

        assert_eq!(data.label.as_deref(), Some("wrapped-label"));
        assert_eq!(data.extension, "txt");
        assert!(data.original_data_location.ends_with(".html"));
        let metadata: serde_json::Value =
            serde_json::from_str(data.external_metadata.as_ref().unwrap()).unwrap();
        assert_eq!(metadata["custom"], "keep");
        assert_eq!(metadata["rank"], 7);
        assert_eq!(metadata["_cognee"]["source_uri"], url);
        assert!(metadata.get("source").is_none() && metadata.get("title").is_none());
    }

    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn test_data_item_url_invalid_or_non_object_metadata_preserved_under_raw_field() {
        let mut server = server_with_robots().await;
        let cases = [
            ("/invalid-meta", "not-json"),
            ("/non-object-meta", r#"["not","an","object"]"#),
        ];

        for (path, user_metadata) in cases {
            let url = format!("{}{}", server.url(), path);
            let _mock = server
                .mock("GET", path)
                .with_header("content-type", "text/html")
                .with_body("<html><body>Metadata body</body></html>")
                .create_async()
                .await;
            let temp_dir = tempfile::tempdir().unwrap();
            let storage = LocalStorage::new(temp_dir.path().to_path_buf());
            let owner_id = Uuid::new_v4();

            let processed = process_input(
                &DataInput::DataItem {
                    data: Box::new(DataInput::Url(url.clone())),
                    label: Some("invalid-meta".to_string()),
                    external_metadata: Some(user_metadata.to_string()),
                    system_metadata: None,
                },
                &storage,
                HashAlgorithm::Md5,
                owner_id,
                None,
            )
            .await
            .unwrap();

            let metadata: serde_json::Value =
                serde_json::from_str(processed.external_metadata.as_ref().unwrap()).unwrap();
            assert_eq!(metadata["data_item_external_metadata_raw"], user_metadata);
            assert_eq!(metadata["_cognee"]["source_uri"], url);
        }
    }

    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn test_non_html_url_inputs_do_not_store_raw_source_copy() {
        let mut server = server_with_robots().await;
        let cases = [
            ("/plain", "text/plain", "plain body", "txt", "text/plain"),
            (
                "/json",
                "application/json",
                r#"{"hello":"world"}"#,
                "json",
                "application/json",
            ),
            ("/csv", "text/csv", "a,b\n1,2\n", "csv", "text/csv"),
            (
                "/pdf",
                "application/pdf",
                "%PDF-1.7\n",
                "pdf",
                "application/pdf",
            ),
        ];

        for (path, content_type, body, expected_ext, expected_mime) in cases {
            let url = format!("{}{}", server.url(), path);
            let _mock = server
                .mock("GET", path)
                .with_header("content-type", content_type)
                .with_body(body)
                .create_async()
                .await;
            let temp_dir = tempfile::tempdir().unwrap();
            let storage = LocalStorage::new(temp_dir.path().to_path_buf());
            let processed = process_input(
                &DataInput::Url(url.clone()),
                &storage,
                HashAlgorithm::Md5,
                Uuid::new_v4(),
                None,
            )
            .await
            .unwrap();

            assert_eq!(processed.raw_source_uri, None);
            assert_eq!(processed.original_location, url);
            // Every URL add records where it came from (`ingest_data.py:157-164`).
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(
                    processed.external_metadata.as_deref().unwrap()
                )
                .unwrap(),
                serde_json::json!({"_cognee": {"source_uri": url}})
            );
            assert_eq!(processed.stored_extension, expected_ext);
            assert_eq!(processed.stored_mime_type, expected_mime);
            // Named by its hash, so two different fetches never share a file,
            // and prefixed apart from a loader's `text_<hash>.txt`.
            assert_eq!(
                processed.storage_location,
                format!("fetched_{}.{expected_ext}", processed.content_hash)
            );
            assert_eq!(
                storage.retrieve(&processed.raw_data_uri).await.unwrap(),
                body.as_bytes()
            );
        }
    }

    /// The file a processed input stored stays claimed, so no delete removes
    /// it, until the `ProcessedInput` is dropped after its row is saved; this
    /// holds for the public `process_input`, not only for `add`.
    #[tokio::test]
    async fn stored_text_stays_claimed_until_the_processed_input_is_dropped() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        let input = DataInput::Text("claimed text".to_string());

        let processed = process_input(&input, &storage, HashAlgorithm::Md5, Uuid::new_v4(), None)
            .await
            .unwrap();

        let stored = storage.get_full_path(&processed.storage_location);
        assert!(
            cognee_storage::removing_stored_files()
                .await
                .is_claimed(&stored)
        );
        drop(processed);
        assert!(
            !cognee_storage::removing_stored_files()
                .await
                .is_claimed(&stored)
        );
    }

    /// When replacing a content-hashed file fails while it holds the same
    /// bytes (on Windows, another process's reader can block the rename),
    /// the add keeps the existing copy instead of failing. A read-only
    /// folder makes the replace fail the same way.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_replace_of_an_identical_file_keeps_it() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        std::fs::write(temp_dir.path().join("fetched_h.pdf"), b"%PDF").unwrap();
        let read_only = std::fs::Permissions::from_mode(0o555);
        std::fs::set_permissions(temp_dir.path(), read_only).unwrap();

        let claims = ClaimScope::default();
        let stored = store_claimed(&storage, &claims, b"%PDF", "fetched_h.pdf", true).await;

        std::fs::set_permissions(temp_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(stored.unwrap(), "fetched_h.pdf");
    }

    /// Anything else at the name, such as a folder, is not a usable copy:
    /// the failed replace stays an error, so no row points at it.
    #[tokio::test]
    async fn a_failed_replace_over_a_folder_stays_an_error() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        std::fs::create_dir(temp_dir.path().join("fetched_h.pdf")).unwrap();

        let claims = ClaimScope::default();
        let stored = store_claimed(&storage, &claims, b"%PDF", "fetched_h.pdf", true).await;

        assert!(stored.is_err(), "{stored:?}");
    }

    #[tokio::test]
    async fn test_add_text_input() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let inputs = vec![DataInput::Text("Hello, world!".to_string())];
        let result = pipeline.add(inputs, "test_dataset", owner_id, None).await;
        assert!(result.is_ok(), "add should succeed: {:?}", result.err());

        let data = result.unwrap();
        assert_eq!(data.len(), 1);
        // Name for text inputs is text_<hash>
        assert!(
            data[0].name.starts_with("text_"),
            "name should start with text_"
        );
        assert_eq!(data[0].mime_type, "text/plain");
        assert_eq!(data[0].extension, "txt");

        let datasets = cognee_database::IngestDb::list_datasets_by_owner(&*db, owner_id)
            .await
            .unwrap();
        assert_eq!(datasets.len(), 1);
        let ds_data = cognee_database::DeleteDb::get_dataset_data(&*db, datasets[0].id)
            .await
            .unwrap();
        assert_eq!(ds_data.len(), 1);
    }

    /// A dataset whose `dataset_database` row records an unfinished re-embed
    /// refuses an add before anything is stored (Python's
    /// `DatasetReembedIncompleteError`), by name and by id; once the row no
    /// longer records one, the add goes through.
    #[tokio::test]
    async fn test_add_refuses_a_dataset_being_reembedded() {
        use cognee_database::{DatasetDatabaseDb, DatasetDatabaseRecord};

        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();
        let first = pipeline
            .add(
                vec![DataInput::Text("first".into())],
                "reembedding",
                owner_id,
                None,
            )
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        let dataset_id = cognee_database::IngestDb::list_datasets_by_owner(&*db, owner_id)
            .await
            .unwrap()[0]
            .id;
        let row = |info: serde_json::Value| DatasetDatabaseRecord {
            dataset_id,
            owner_id: Some(owner_id),
            graph_database_name: "g".into(),
            vector_database_name: "v".into(),
            graph_database_provider: "ladybug".into(),
            vector_database_provider: "lancedb".into(),
            graph_dataset_database_handler: "ladybug".into(),
            vector_dataset_database_handler: "lancedb".into(),
            graph_database_url: None,
            vector_database_url: None,
            graph_database_key: None,
            vector_database_key: None,
            graph_database_connection_info: serde_json::json!({}),
            vector_database_connection_info: info,
            cognee_version: None,
            migration_revision: None,
            migration_last_error: None,
            created_at: None,
            updated_at: None,
        };
        db.insert_dataset_database(&row(serde_json::json!({
            "embedding_reembed": {"embedding_model": "next-model", "embedding_dimensions": 5}
        })))
        .await
        .unwrap();

        for params in [
            AddParams::default(),
            AddParams {
                dataset_id: Some(dataset_id),
                ..AddParams::default()
            },
        ] {
            let error = pipeline
                .add_with_params(
                    vec![DataInput::Text("second".into())],
                    "reembedding",
                    owner_id,
                    None,
                    &params,
                )
                .await
                .unwrap_err();
            match error.downcast_ref::<IngestionError>() {
                Some(IngestionError::DatasetReembedIncomplete(refusal)) => {
                    assert_eq!(refusal.dataset_id, dataset_id);
                    assert_eq!(refusal.target_model, "next-model");
                }
                other => panic!("expected DatasetReembedIncomplete, got {other:?} ({error})"),
            }
        }
        let stored = cognee_database::DeleteDb::get_dataset_data(&*db, dataset_id)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1, "nothing was added");

        db.update_vector_connection_info(
            dataset_id,
            serde_json::Map::new(),
            &["embedding_reembed"],
        )
        .await
        .unwrap();
        pipeline
            .add(
                vec![DataInput::Text("second".into())],
                "reembedding",
                owner_id,
                None,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_add_file_input() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(temp_file, "Test file content").unwrap();
        let file_path = temp_file.path().to_str().unwrap().to_string();

        let inputs = vec![DataInput::FilePath(file_path)];
        let result = pipeline.add(inputs, "test_dataset", owner_id, None).await;
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.len(), 1);
        assert!(!data[0].name.is_empty());

        let datasets = cognee_database::IngestDb::list_datasets_by_owner(&*db, owner_id)
            .await
            .unwrap();
        assert_eq!(datasets.len(), 1);
    }

    /// A relative repository path is stored resolved, so the row (and its
    /// pinned id) does not depend on the working directory of a later run.
    #[tokio::test]
    async fn add_code_repository_stores_a_relative_path_resolved() {
        let (pipeline, _db) = make_pipeline().await;
        // Under the workspace `target/` (tests run in the crate directory), so
        // it can be named relatively without touching the source tree.
        let target = std::path::Path::new("../../target");
        std::fs::create_dir_all(target).unwrap();
        let dir = tempfile::tempdir_in(target).unwrap();
        std::fs::write(dir.path().join("pyproject.toml"), "[project]\n").unwrap();
        std::fs::write(dir.path().join("main.py"), "x = 1\n").unwrap();
        let relative = target.join(dir.path().file_name().unwrap());

        let row = pipeline
            .add_code_repository(&relative, "code", Uuid::new_v4(), None, None, None)
            .await
            .unwrap();
        let stamp: serde_json::Value =
            serde_json::from_str(row.system_metadata.as_deref().unwrap()).unwrap();
        let stored = stamp["repo_path"].as_str().unwrap();
        assert_eq!(
            std::path::Path::new(stored),
            std::fs::canonicalize(dir.path()).unwrap()
        );
    }

    // -- code loader (SDK-1053 O9a) ---------------------------------------------

    /// A CRLF / lone-CR `.PY` file with a non-ASCII character. The expected
    /// values are what Python's `CodeLoader.load` and `get_file_metadata`
    /// produce for the same bytes at a59433e6b.
    const CODE_FIXTURE: &[u8] =
        b"import os\r\n\r\ndef pay(amount):\r\n    return amount * 2\rprint(\"caf\xc3\xa9\")\n";

    #[tokio::test]
    async fn a_code_file_is_stored_by_the_code_loader_as_python_stores_it() {
        let (pipeline, _db) = make_pipeline().await;
        let dir = tempfile::tempdir().unwrap();
        let pipeline = AddPipeline {
            storage: Arc::new(cognee_storage::LocalStorage::new(dir.path().join("data"))),
            ..pipeline
        };
        let path = dir.path().join("Payments.PY");
        std::fs::write(&path, CODE_FIXTURE).unwrap();

        let data = pipeline
            .add(
                vec![DataInput::FilePath(path.to_str().unwrap().to_string())],
                "code",
                Uuid::new_v4(),
                None,
            )
            .await
            .unwrap();
        let row = &data[0];
        assert_eq!(row.name, "Payments");
        assert_eq!(row.content_hash, "0f2b9b6fe2566aa1cac1a576fe123ffb");
        assert_eq!(
            row.raw_content_hash.as_deref(),
            Some("4f4aee5d38e96ea1a8acfdd2bf2fde65")
        );
        assert_eq!(row.loader_engine.as_deref(), Some("code_loader"));
        assert_eq!(
            (row.extension.as_str(), row.mime_type.as_str()),
            ("txt", "text/plain")
        );
        assert_eq!(
            (
                row.original_extension.as_deref(),
                row.original_mime_type.as_deref()
            ),
            (Some("txt"), Some("text/plain"))
        );
        assert_eq!(row.data_size, 68);
        assert!(
            row.raw_data_location
                .ends_with("code_0f2b9b6fe2566aa1cac1a576fe123ffb.py"),
            "{}",
            row.raw_data_location
        );
        let stamp: serde_json::Value =
            serde_json::from_str(row.system_metadata.as_deref().unwrap()).unwrap();
        assert_eq!(stamp, serde_json::json!({"source": "code"}));

        let stored = pipeline
            .storage
            .retrieve("code_0f2b9b6fe2566aa1cac1a576fe123ffb.py")
            .await
            .unwrap();
        assert_eq!(
            stored,
            b"import os\n\ndef pay(amount):\n    return amount * 2\nprint(\"caf\xc3\xa9\")\n"
        );
    }

    #[tokio::test]
    async fn an_uploaded_code_file_is_claimed_by_its_name_and_an_item_stamp_wins() {
        let dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(dir.path().to_path_buf());
        let loaders = LoaderRegistry::default_registry();
        let upload = |name: &str| DataInput::Binary {
            name: name.to_string(),
            data: b"export const x = 1;\n".to_vec(),
        };

        let processed = process_input_with_loaders(
            &upload("widget.ts"),
            &storage,
            &loaders,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(processed.loader_engine, "code_loader");
        assert_eq!(
            processed.storage_location,
            format!("code_{}.ts", processed.content_hash)
        );
        assert_eq!(
            processed.system_metadata.as_deref(),
            Some(crate::loaders::code::CODE_SYSTEM_METADATA)
        );

        // The item's own stamp is kept (Python: the loader's stamp applies
        // only when the item carries none).
        let item = DataInput::DataItem {
            data: Box::new(upload("widget.ts")),
            label: None,
            external_metadata: None,
            system_metadata: Some(r#"{"source": "mine"}"#.to_string()),
        };
        let processed = process_input_with_loaders(
            &item,
            &storage,
            &loaders,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            processed.system_metadata.as_deref(),
            Some(r#"{"source": "mine"}"#)
        );

        // A document type stays a document, unstamped.
        let processed = process_input_with_loaders(
            &upload("notes.md"),
            &storage,
            &loaders,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(processed.loader_engine, "text_loader");
        assert_eq!(processed.system_metadata, None);
    }

    /// Python's `LoaderEngine.get_loader` skips a loader that is not
    /// registered in its default order too: a registry built without the code
    /// loader reads a `.py` file with the text loader instead of failing.
    #[tokio::test]
    async fn a_registry_without_the_code_loader_reads_a_code_file_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(dir.path().to_path_buf());
        let mut loaders = LoaderRegistry::new();
        loaders.register("text", Arc::new(crate::loaders::text::TextLoader));
        let processed = process_input_with_loaders(
            &DataInput::Binary {
                name: "a.py".to_string(),
                data: b"x = 1\n".to_vec(),
            },
            &storage,
            &loaders,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(processed.loader_engine, "text_loader");
        assert_eq!(processed.system_metadata, None);
    }

    #[tokio::test]
    async fn preferring_the_text_loader_reads_a_code_file_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(dir.path().to_path_buf());
        let processed = process_input_preferring(
            &DataInput::Binary {
                name: "a.py".to_string(),
                data: b"x = 1\r\n".to_vec(),
            },
            &storage,
            &LoaderRegistry::default_registry(),
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
            &["text_loader".to_string()],
        )
        .await
        .unwrap();
        assert_eq!(processed.loader_engine, "text_loader");
        assert_eq!(
            processed.storage_location,
            format!("text_{}.txt", processed.content_hash)
        );
        assert_eq!(processed.system_metadata, None);
    }

    #[tokio::test]
    async fn a_code_file_that_is_not_utf8_fails_the_add() {
        let dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(dir.path().to_path_buf());
        let result = process_input_with_loaders(
            &DataInput::Binary {
                name: "bad.rs".to_string(),
                data: vec![0xFF, 0xFE, b'x'],
            },
            &storage,
            &LoaderRegistry::default_registry(),
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await;
        let Err(error) = result else {
            panic!("non-UTF-8 code must fail");
        };
        assert!(error.to_string().contains("UTF-8"), "{error}");
    }

    #[tokio::test]
    async fn test_add_multiple_inputs() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let inputs = vec![
            DataInput::Text("First text".to_string()),
            DataInput::Text("Second text".to_string()),
        ];
        let result = pipeline.add(inputs, "test_dataset", owner_id, None).await;
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.len(), 2);

        let datasets = cognee_database::IngestDb::list_datasets_by_owner(&*db, owner_id)
            .await
            .unwrap();
        assert_eq!(datasets.len(), 1);
        let ds_data = cognee_database::DeleteDb::get_dataset_data(&*db, datasets[0].id)
            .await
            .unwrap();
        assert_eq!(ds_data.len(), 2);
    }

    #[tokio::test]
    async fn test_deduplication_same_content() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let content = "Duplicate content";
        let result1 = pipeline
            .add(
                vec![DataInput::Text(content.to_string())],
                "test_dataset",
                owner_id,
                None,
            )
            .await
            .unwrap();
        let result2 = pipeline
            .add(
                vec![DataInput::Text(content.to_string())],
                "test_dataset",
                owner_id,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result1[0].id, result2[0].id);
        assert_eq!(result1[0].content_hash, result2[0].content_hash);

        let dataset = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "test_dataset",
            owner_id,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        let ds_data = cognee_database::DeleteDb::get_dataset_data(&*db, dataset.id)
            .await
            .unwrap();
        assert_eq!(ds_data.len(), 1);
    }

    #[tokio::test]
    async fn test_different_owners_same_hash_different_ids() {
        let (pipeline, _db) = make_pipeline().await;
        let owner1 = Uuid::new_v4();
        let owner2 = Uuid::new_v4();

        let result1 = pipeline
            .add(
                vec![DataInput::Text("Same content".to_string())],
                "ds1",
                owner1,
                None,
            )
            .await
            .unwrap();
        let result2 = pipeline
            .add(
                vec![DataInput::Text("Same content".to_string())],
                "ds2",
                owner2,
                None,
            )
            .await
            .unwrap();

        // Content hash is content-only (Python compat): same content → same hash
        assert_eq!(
            result1[0].content_hash, result2[0].content_hash,
            "content hash is owner-independent"
        );
        // But the rows differ: each owner's dataset holds its own row
        assert_ne!(result1[0].id, result2[0].id, "data_id must differ by owner");
    }

    #[tokio::test]
    async fn test_multiple_datasets() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        pipeline
            .add(
                vec![DataInput::Text("Content 1".to_string())],
                "dataset1",
                owner_id,
                None,
            )
            .await
            .unwrap();
        pipeline
            .add(
                vec![DataInput::Text("Content 2".to_string())],
                "dataset2",
                owner_id,
                None,
            )
            .await
            .unwrap();

        let datasets = cognee_database::IngestDb::list_datasets_by_owner(&*db, owner_id)
            .await
            .unwrap();
        assert_eq!(datasets.len(), 2);
    }

    #[tokio::test]
    async fn test_reuse_dataset() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        pipeline
            .add(
                vec![DataInput::Text("Content 1".to_string())],
                "same_dataset",
                owner_id,
                None,
            )
            .await
            .unwrap();
        pipeline
            .add(
                vec![DataInput::Text("Content 2".to_string())],
                "same_dataset",
                owner_id,
                None,
            )
            .await
            .unwrap();

        let datasets = cognee_database::IngestDb::list_datasets_by_owner(&*db, owner_id)
            .await
            .unwrap();
        assert_eq!(datasets.len(), 1);
        let ds_data = cognee_database::DeleteDb::get_dataset_data(&*db, datasets[0].id)
            .await
            .unwrap();
        assert_eq!(ds_data.len(), 2);
    }

    #[tokio::test]
    async fn test_content_hash_deterministic() {
        let (pipeline, _db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let result1 = pipeline
            .add(
                vec![DataInput::Text("Test content".to_string())],
                "dataset1",
                owner_id,
                None,
            )
            .await
            .unwrap();
        let result2 = pipeline
            .add(
                vec![DataInput::Text("Test content".to_string())],
                "dataset1",
                owner_id,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result1[0].content_hash, result2[0].content_hash);
        assert_eq!(result1[0].id, result2[0].id);
    }

    /// Regression guard for telemetry gap 05-02 (DataPoint provenance audit).
    ///
    /// Provenance task 05-03's `extract_content_hash_from_value` walks every
    /// input `Data` looking for the first non-empty `content_hash`. If any
    /// ingestion path leaves the column empty, downstream stamping silently
    /// regresses. This test asserts that every `DataInput` variant reachable
    /// from `process_data_input` produces a non-empty hex digest, and that
    /// the value round-trips through the SeaORM `Data` <-> `data::Model`
    /// conversion (the canonical DB read path).
    #[tokio::test]
    async fn test_content_hash_non_empty_across_variants_and_db_roundtrip() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        // 1. Text input.
        let text_data = pipeline
            .add(
                vec![DataInput::Text("Provenance audit text".to_string())],
                "audit_text",
                owner_id,
                None,
            )
            .await
            .unwrap();
        assert!(
            !text_data[0].content_hash.is_empty(),
            "Text input must populate content_hash"
        );

        // 2. File input.
        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(temp_file, "Provenance audit file").unwrap();
        let file_path = temp_file.path().to_str().unwrap().to_string();
        let file_data = pipeline
            .add(
                vec![DataInput::FilePath(file_path)],
                "audit_file",
                owner_id,
                None,
            )
            .await
            .unwrap();
        assert!(
            !file_data[0].content_hash.is_empty(),
            "FilePath input must populate content_hash"
        );

        // 3. Binary input.
        let binary_data = pipeline
            .add(
                vec![DataInput::Binary {
                    name: "audit.bin".to_string(),
                    data: b"provenance audit binary".to_vec(),
                }],
                "audit_binary",
                owner_id,
                None,
            )
            .await
            .unwrap();
        assert!(
            !binary_data[0].content_hash.is_empty(),
            "Binary input must populate content_hash"
        );

        // 4. DataItem wrapper — must propagate the inner Text variant's hash.
        let wrapped = pipeline
            .add(
                vec![DataInput::DataItem {
                    data: Box::new(DataInput::Text("Wrapped audit text".to_string())),
                    label: Some("wrapped".to_string()),
                    external_metadata: None,
                    system_metadata: None,
                }],
                "audit_wrapped",
                owner_id,
                None,
            )
            .await
            .unwrap();
        assert!(
            !wrapped[0].content_hash.is_empty(),
            "DataItem(Text) must populate content_hash"
        );

        // 5. Round-trip through the DB read path: the value `add()` returned
        //    must equal the value `get_data()` reads back via
        //    `From<data::Model> for Data`.
        let reread = ops::data::get_data(&db, text_data[0].id)
            .await
            .unwrap()
            .expect("data row exists immediately after add()");
        assert_eq!(
            reread.content_hash, text_data[0].content_hash,
            "content_hash must round-trip through SeaORM <-> Data conversion"
        );
    }

    #[tokio::test]
    async fn test_dataset_id_is_deterministic() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        pipeline
            .add(
                vec![DataInput::Text("any content".to_string())],
                "my_dataset",
                owner_id,
                None,
            )
            .await
            .unwrap();
        pipeline
            .add(
                vec![DataInput::Text("other content".to_string())],
                "my_dataset",
                owner_id,
                None,
            )
            .await
            .unwrap();

        // There must be exactly one dataset (deterministic ID prevents duplicates)
        let datasets = cognee_database::IngestDb::list_datasets_by_owner(&*db, owner_id)
            .await
            .unwrap();
        assert_eq!(
            datasets.len(),
            1,
            "deterministic dataset ID should prevent duplicate creation"
        );
    }

    #[tokio::test]
    async fn test_loader_engine_populated() {
        // After running the loader at ADD time, the stored artifact is the
        // extracted text and `loader_engine` reflects the loader that ran.
        // A `.txt` file runs the always-available text loader.
        let (pipeline, _db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(temp_file, "content").unwrap();
        let txt_path = temp_file.path().with_extension("txt");
        std::fs::copy(temp_file.path(), &txt_path).unwrap();

        let result = pipeline
            .add(
                vec![DataInput::FilePath(txt_path.to_str().unwrap().to_string())],
                "ds",
                owner_id,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result[0].loader_engine.as_deref(), Some("text_loader"));
        assert_eq!(result[0].extension, "txt");
        let _ = std::fs::remove_file(&txt_path);
    }

    /// With a loader feature disabled, ADD must surface a clear error rather
    /// than silently store raw bytes. Under default features no `pdf` loader is
    /// registered, so a `.pdf` input errors at ingest (Python parity gotcha).
    #[cfg(not(any(feature = "pdf-pdfium", feature = "pdf-pure-rust")))]
    #[tokio::test]
    async fn test_unsupported_loader_type_errors_at_add() {
        let (pipeline, _db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let mut temp_file = NamedTempFile::new().unwrap();
        writeln!(temp_file, "%PDF-1.7").unwrap();
        let pdf_path = temp_file.path().with_extension("pdf");
        std::fs::copy(temp_file.path(), &pdf_path).unwrap();

        let result = pipeline
            .add(
                vec![DataInput::FilePath(pdf_path.to_str().unwrap().to_string())],
                "ds",
                owner_id,
                None,
            )
            .await;

        assert!(
            result.is_err(),
            "pdf input must error when the pdf loader feature is off"
        );

        // The VARIANT must survive the trip out, not just the failure. The task
        // wrapper used to flatten every error to a string, so `downcast_ref`
        // found nothing at any level of the source chain and callers could not
        // tell a client error from a server one — which is why `POST /add`
        // reported an unsupported type as 500. `make_process_input_task` now
        // passes `IngestionError` through typed, and `ExecutionError::TaskFailed`
        // keeps it as `#[source]`; this pins that path end to end.
        let err = result.expect_err("checked is_err above");
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(&*err);
        let mut found = false;
        while let Some(e) = current {
            if matches!(
                e.downcast_ref::<IngestionError>(),
                Some(IngestionError::UnsupportedDocumentType { .. })
            ) {
                found = true;
                break;
            }
            current = e.source();
        }
        assert!(
            found,
            "`IngestionError::UnsupportedDocumentType` must be recoverable from the \
             error chain (the HTTP layer classifies on it to return 415); got: {err}"
        );

        let _ = std::fs::remove_file(&pdf_path);
    }

    /// Feature-independent guard for the typed-error passthrough that
    /// `POST /api/v1/add`'s 415 depends on. The end-to-end version of this
    /// (`test_unsupported_loader_type_errors_at_add`) only compiles when the
    /// pdf features are OFF, which is not how a workspace run resolves them,
    /// so on its own it would leave this unguarded in CI.
    #[test]
    fn preserve_ingestion_error_keeps_the_variant_recoverable() {
        let boxed: Box<dyn std::error::Error> = Box::new(IngestionError::UnsupportedDocumentType {
            document_type: "pdf".to_string(),
        });
        let lifted = preserve_ingestion_error(boxed);
        assert!(
            matches!(
                lifted.downcast_ref::<IngestionError>(),
                Some(IngestionError::UnsupportedDocumentType { document_type }) if document_type == "pdf"
            ),
            "the variant must survive the lift into TaskError; got: {lifted}"
        );
    }

    /// The other half of the contract: anything that is not an
    /// `IngestionError` still has to cross, since it cannot be moved into a
    /// `Send + Sync` box. It flattens to its message, and must not be
    /// mistaken for a typed error afterwards.
    #[test]
    fn preserve_ingestion_error_flattens_everything_else() {
        let boxed: Box<dyn std::error::Error> = Box::new(std::io::Error::other("disk on fire"));
        let lifted = preserve_ingestion_error(boxed);
        assert_eq!(lifted.to_string(), "disk on fire");
        assert!(lifted.downcast_ref::<IngestionError>().is_none());
    }

    /// Positive counterpart to `test_unsupported_loader_type_errors_at_add`.
    ///
    /// #102 was a `pdf` loader that no shipped binding registered, so `.pdf`
    /// input hit `UnsupportedDocumentType` at dispatch. The negative test above
    /// pins the disabled case and `cfg`s out wherever a backend is on, which
    /// left the enabled case with no coverage at all — so a future edit to a
    /// binding `default` list could silently reinstate the bug.
    ///
    /// This asserts registration rather than driving an `add`, deliberately.
    /// Going through the pipeline would exercise the *extraction* backend,
    /// which is a different thing from what broke, and on a cold cache the
    /// pdfium backend would have to download a ~7 MB libpdfium. A registration
    /// assertion is backend-agnostic, needs no PDF fixture and no network, and
    /// pins exactly what #102 was.
    ///
    /// (This comment used to give a second reason — that the task wrapper
    /// erased the error type, making a variant assertion vacuous. That is no
    /// longer true: `make_process_input_task` passes `IngestionError` through
    /// typed, and the negative test above now asserts the variant. The
    /// remaining reasons still stand.)
    ///
    /// The cold-cache abort this comment used to describe — `bind_pdfium_silent`
    /// building and dropping a tokio runtime inside async — is fixed; the
    /// download now runs on `spawn_blocking`, and
    /// `tests/pdf_pdfium_cold_cache.rs` pins that it errors rather than aborts.
    #[cfg(any(feature = "pdf-pdfium", feature = "pdf-pure-rust"))]
    #[test]
    fn test_pdf_loader_is_registered_when_a_backend_is_enabled() {
        let registry = crate::loaders::LoaderRegistry::default_registry();
        let loader = registry.get("pdf");
        assert!(
            loader.is_some(),
            "a pdf backend is compiled in, so `default_registry` must register a \
             `pdf` loader; without it `.pdf` input fails at dispatch with \
             `UnsupportedDocumentType`, which is #102"
        );
        assert_eq!(
            loader.map(|l| l.engine_name()),
            Some("pypdf_loader"),
            "the registered pdf loader should be `PdfLoader` (Python-parity engine name)"
        );
    }

    /// Text-path no-regression for LF-only plain text: the stored artifact is
    /// byte-identical to the input, `raw_content_hash == content_hash`
    /// (CRLF input differs: see
    /// `test_crlf_text_stores_lf_text_with_python_hashes`), `extension == "txt"`, the
    /// content hash matches the pinned Python-compatible value, and the new
    /// row's id is a uuid4.
    #[tokio::test]
    async fn test_text_path_no_regression_hashes_and_stored_bytes() {
        use cognee_storage::LocalStorage;

        // Pinned values for the fixed string (MD5 of the bytes, verified by the
        // content_hasher unit tests: md5("hello world") == HELLO_WORLD_MD5).
        const HELLO_WORLD: &str = "hello world";
        const HELLO_WORLD_MD5: &str = "5eb63bbbe01eeed093cb22bb8f5acdc3";

        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());
        let owner_id = Uuid::new_v4();

        let processed = process_input(
            &DataInput::Text(HELLO_WORLD.to_string()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();

        // content_hash derived from RAW bytes — SACRED, must not change. The
        // data id is a random uuid4, as in Python's `add` (no content in it).
        assert_eq!(processed.content_hash, HELLO_WORLD_MD5);
        assert_eq!(
            processed.data_id.get_version_num(),
            4,
            "a new row's data_id is a uuid4, as in Python"
        );

        // For LF-only plain text the extracted text equals the raw bytes.
        assert_eq!(
            processed.raw_content_hash, processed.content_hash,
            "LF-only plain-text raw_content_hash must equal content_hash"
        );
        assert_eq!(processed.stored_extension, "txt");
        assert_eq!(processed.stored_mime_type, "text/plain");
        assert_eq!(processed.loader_engine, "text_loader");

        // Stored file content is byte-identical to the (LF-only) input.
        let stored = storage.retrieve(&processed.raw_data_uri).await.unwrap();
        assert_eq!(stored, HELLO_WORLD.as_bytes());
    }

    /// CRLF text (SDK-1379): Python's `ingest_data` hashes the original bytes
    /// into `content_hash`, and its `text_loader` reads them in text mode, so
    /// the stored text, and its `raw_content_hash`, have LF line endings.
    #[tokio::test]
    async fn test_crlf_text_stores_lf_text_with_python_hashes() {
        use cognee_storage::LocalStorage;

        const CRLF_TEXT: &str = "a\r\nb\rc";
        const CRLF_TEXT_MD5: &str = "080ea8afd730ce00f5bd226f8d2b1bae"; // md5(b"a\r\nb\rc")
        const LF_TEXT_MD5: &str = "c32b2057b9bd62caa835386346177935"; // md5(b"a\nb\nc")

        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());
        let processed = process_input(
            &DataInput::Text(CRLF_TEXT.to_string()),
            &storage,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            processed.content_hash, CRLF_TEXT_MD5,
            "hash of the original bytes"
        );
        assert_eq!(
            processed.raw_content_hash, LF_TEXT_MD5,
            "hash of the stored LF text"
        );
        assert_eq!(processed.loader_engine, "text_loader");
        assert!(
            processed
                .storage_location
                .ends_with(&format!("text_{CRLF_TEXT_MD5}.txt"))
        );
        let stored = storage.retrieve(&processed.raw_data_uri).await.unwrap();
        assert_eq!(stored, b"a\nb\nc");
    }

    /// CSV path (feature-gated): the stored artifact is the EXTRACTED text
    /// (rows formatted as Python does), `extension == "txt"`, the stored file
    /// name ends in `text_<content_hash>.txt`, `original_extension == "csv"`,
    /// and `raw_content_hash != content_hash`.
    #[cfg(feature = "csv-loader")]
    #[tokio::test]
    async fn test_csv_path_stores_extracted_text() {
        use cognee_storage::LocalStorage;

        let csv = "name,age\nAlice,30\nBob,25\n";
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());
        let owner_id = Uuid::new_v4();

        let mut temp_file = NamedTempFile::new().unwrap();
        write!(temp_file, "{csv}").unwrap();
        let csv_path = temp_file.path().with_extension("csv");
        std::fs::copy(temp_file.path(), &csv_path).unwrap();

        let processed = process_input(
            &DataInput::FilePath(csv_path.to_str().unwrap().to_string()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();

        // content_hash is the MD5 of the RAW csv bytes (unchanged).
        assert_eq!(
            processed.content_hash,
            crate::content_hasher::ContentHasher::hash_content(csv.as_bytes(), HashAlgorithm::Md5)
        );
        // Stored artifact is extracted text, not raw csv.
        assert_eq!(processed.stored_extension, "txt");
        assert_eq!(processed.stored_mime_type, "text/plain");
        assert_eq!(processed.original_extension, "csv");
        assert_eq!(processed.loader_engine, "csv_loader");
        assert_ne!(
            processed.raw_content_hash, processed.content_hash,
            "extracted csv text differs from raw bytes"
        );

        let stored = storage.retrieve(&processed.raw_data_uri).await.unwrap();
        let stored_text = String::from_utf8(stored).unwrap();
        assert!(stored_text.contains("name: Alice, age: 30"));
        assert!(!stored_text.contains("name,age"));

        // raw_content_hash is the MD5 of the stored extracted text.
        assert_eq!(
            processed.raw_content_hash,
            crate::content_hasher::ContentHasher::hash_content(
                stored_text.as_bytes(),
                HashAlgorithm::Md5
            )
        );
        let _ = std::fs::remove_file(&csv_path);
    }

    /// S3 ingestion (decision D3) must error at ingest, never store raw bytes.
    #[tokio::test]
    async fn test_s3_input_errors_at_add() {
        use cognee_storage::LocalStorage;

        let temp_dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(temp_dir.path().to_path_buf());

        let result = process_input(
            &DataInput::S3Path("s3://bucket/key.txt".to_string()),
            &storage,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await;

        assert!(result.is_err(), "S3 input must error at ingest");
    }

    #[tokio::test]
    async fn test_tenant_id_stored() {
        let (pipeline, _db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();
        let tenant_id = Uuid::new_v4();

        let result = pipeline
            .add(
                vec![DataInput::Text("tenant content".to_string())],
                "ds",
                owner_id,
                Some(tenant_id),
            )
            .await
            .unwrap();

        assert_eq!(result[0].tenant_id, Some(tenant_id));
    }

    #[tokio::test]
    async fn test_data_item_label_stored() {
        let (pipeline, _db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let result = pipeline
            .add(
                vec![DataInput::DataItem {
                    data: Box::new(DataInput::Text("labelled content".to_string())),
                    label: Some("my-label".to_string()),
                    external_metadata: None,
                    system_metadata: None,
                }],
                "ds",
                owner_id,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].label.as_deref(),
            Some("my-label"),
            "DataItem label must be stored in the Data record"
        );
    }

    // ── extract_name — Python parity ────────────────────────────────────

    #[test]
    fn extract_name_file_path_uses_stem_not_full_name() {
        // Python uses Path(file_path).stem which strips the extension.
        let input = DataInput::FilePath("documents/report.txt".into());
        let name = super::extract_name(&input, "abc123");
        assert_eq!(
            name, "report",
            "file path name should be stem (no extension)"
        );
    }

    #[test]
    fn extract_name_file_path_with_file_uri() {
        let input = DataInput::FilePath("file:///tmp/data/notes.pdf".into());
        let name = super::extract_name(&input, "abc123");
        assert_eq!(name, "notes");
    }

    #[test]
    fn extract_name_text_input_uses_hash() {
        let input = DataInput::Text("hello world".into());
        let name = super::extract_name(&input, "5eb63bbbe01eeed093cb22bb8f5acdc3");
        assert_eq!(name, "text_5eb63bbbe01eeed093cb22bb8f5acdc3");
    }

    // ── mime type override for text-loader extensions ──────────────────

    #[test]
    fn binary_md_file_gets_text_plain_mime() {
        let input = DataInput::Binary {
            name: "notes.md".to_string(),
            data: b"# Heading\nSome markdown".to_vec(),
        };
        let (_name, _ext, mime, _label) = super::extract_file_metadata(&input);
        assert_eq!(
            mime, "text/plain",
            ".md binary should produce text/plain, not text/markdown"
        );
    }

    #[test]
    fn file_path_md_gets_text_plain_mime() {
        let input = DataInput::FilePath("/tmp/notes.md".to_string());
        let (_name, _ext, mime, _label) = super::extract_file_metadata(&input);
        assert_eq!(
            mime, "text/plain",
            ".md file path should produce text/plain, not text/markdown"
        );
    }

    #[test]
    fn file_path_json_gets_text_plain_mime() {
        let input = DataInput::FilePath("/tmp/data.json".to_string());
        let (_name, _ext, mime, _label) = super::extract_file_metadata(&input);
        assert_eq!(
            mime, "text/plain",
            ".json file path should produce text/plain, not application/json"
        );
    }

    #[test]
    fn file_path_pdf_keeps_original_mime() {
        let input = DataInput::FilePath("/tmp/doc.pdf".to_string());
        let (_name, _ext, mime, _label) = super::extract_file_metadata(&input);
        assert_ne!(
            mime, "text/plain",
            ".pdf should NOT be overridden to text/plain"
        );
    }

    // ── external_metadata plumbing ────────────────────────────────────────

    #[tokio::test]
    async fn test_data_item_external_metadata_stored() {
        let (pipeline, _db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let meta_json = r#"{"source":"dlt","table_name":"orders"}"#.to_string();
        let result = pipeline
            .add(
                vec![DataInput::DataItem {
                    data: Box::new(DataInput::Text("dlt content".to_string())),
                    label: Some("dlt-label".to_string()),
                    external_metadata: Some(meta_json.clone()),
                    system_metadata: None,
                }],
                "ds",
                owner_id,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].external_metadata.as_deref(),
            Some(meta_json.as_str()),
            "DataItem external_metadata must be stored in the Data record"
        );
    }

    #[tokio::test]
    async fn test_data_item_without_metadata() {
        let (pipeline, _db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let result = pipeline
            .add(
                vec![DataInput::DataItem {
                    data: Box::new(DataInput::Text("no metadata".to_string())),
                    label: Some("plain-label".to_string()),
                    external_metadata: None,
                    system_metadata: None,
                }],
                "ds",
                owner_id,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].external_metadata.as_deref(),
            Some("{}"),
            "a Python add stores `{{}}` for content with no metadata and no source"
        );
    }

    #[test]
    fn node_set_is_recorded_in_external_metadata_like_python() {
        let set = vec!["alpha".to_string(), "beta".to_string()];
        let parse = |s: Option<String>| -> serde_json::Value {
            serde_json::from_str(&s.expect("metadata written")).expect("json")
        };

        // No metadata: Python's `get_external_metadata_dict` starts from `{}`.
        // JSON `null` and a blank string are no metadata either, not text to
        // keep raw (Python: `if item_external_metadata:` skips `None`).
        for absent in [None, Some("null"), Some(""), Some("  \n")] {
            assert_eq!(
                parse(with_node_set_in_external_metadata(absent, &set).unwrap()),
                serde_json::json!({"node_set": ["alpha", "beta"]}),
                "metadata {absent:?}"
            );
        }

        // The item's own keys survive; the call's node set replaces an item
        // `node_set` key, as `ext_metadata["node_set"] = ...` does.
        assert_eq!(
            parse(
                with_node_set_in_external_metadata(
                    Some("{\"source\":\"crm\",\"node_set\":[\"stale\"]}"),
                    &set
                )
                .unwrap()
            ),
            serde_json::json!({"source": "crm", "node_set": ["alpha", "beta"]})
        );

        // Metadata that is not an object is kept raw, as `merge_external_metadata` keeps it.
        assert_eq!(
            parse(with_node_set_in_external_metadata(Some("not json"), &set).unwrap()),
            serde_json::json!({
                "data_item_external_metadata_raw": "not json",
                "node_set": ["alpha", "beta"],
            })
        );
    }

    /// `add(node_set=[...])` must tag what cognify builds from the data: the
    /// node set reaches the `Document` (and from there every chunk) only
    /// through `external_metadata["node_set"]`. Before this, it reached the
    /// `Data.node_set` column alone, so no document was ever tagged and a
    /// `node_name` search never found data added with a node set.
    #[tokio::test]
    async fn add_with_node_set_tags_the_document_cognify_builds() {
        let (pipeline, _db) = make_pipeline().await;
        let params = AddParams {
            node_set: Some(vec!["alpha".to_string()]),
            ..AddParams::default()
        };
        let data = pipeline
            .add_with_params(
                vec![DataInput::Text(
                    "Alice maintains the billing service.".into(),
                )],
                "node_set_ds",
                Uuid::new_v4(),
                None,
                &params,
            )
            .await
            .expect("add");
        assert_eq!(data.len(), 1);
        let metadata: serde_json::Value = serde_json::from_str(
            data[0]
                .external_metadata
                .as_deref()
                .expect("external_metadata written"),
        )
        .expect("json");
        assert_eq!(metadata["node_set"], serde_json::json!(["alpha"]));
        assert_eq!(data[0].node_set.as_deref(), Some("[\"alpha\"]"));

        let documents = cognee_models::classify_documents(&data);
        assert_eq!(documents.len(), 1);
        let sets = documents[0]
            .base
            .belongs_to_set
            .as_ref()
            .expect("the document is tagged with its node set");
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0]["name"], "alpha");
        assert_eq!(documents[0].base.source_node_set.as_deref(), Some("alpha"));
    }

    fn metadata_json(data: &Data) -> serde_json::Value {
        serde_json::from_str(
            data.external_metadata
                .as_deref()
                .expect("external_metadata written"),
        )
        .expect("json")
    }

    /// Python's `ingest_data` update branch rewrites `node_set` and
    /// `external_metadata` on a re-add of existing content; the Rust dedup
    /// path used to return the stored row untouched, so content added once
    /// without a node set could never be tagged afterwards.
    #[tokio::test]
    async fn re_add_with_node_set_refreshes_the_stored_row() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();
        let input = || vec![DataInput::Text("Re-added content".into())];
        let with_set = |names: &[&str]| AddParams {
            node_set: Some(names.iter().map(|n| n.to_string()).collect()),
            ..AddParams::default()
        };

        let first = pipeline
            .add(input(), "re_add_ds", owner_id, None)
            .await
            .expect("first add");
        assert_eq!(first[0].node_set, None);
        assert_eq!(first[0].external_metadata.as_deref(), Some("{}"));

        // A re-add that supplies a node set tags the existing row.
        let second = pipeline
            .add_with_params(input(), "re_add_ds", owner_id, None, &with_set(&["alpha"]))
            .await
            .expect("re-add with node set");
        assert_eq!(second[0].id, first[0].id);
        assert_eq!(second[0].node_set.as_deref(), Some("[\"alpha\"]"));
        assert_eq!(
            metadata_json(&second[0]),
            serde_json::json!({"node_set": ["alpha"]})
        );
        let stored = cognee_database::IngestDb::get_data(&*db, first[0].id)
            .await
            .unwrap()
            .expect("row exists");
        assert_eq!(stored.node_set.as_deref(), Some("[\"alpha\"]"));
        assert_eq!(
            metadata_json(&stored),
            serde_json::json!({"node_set": ["alpha"]})
        );
        assert!(stored.updated_at.is_some(), "the refresh stamps updated_at");

        // A re-add without a node set leaves the stored tags alone.
        let third = pipeline
            .add(input(), "re_add_ds", owner_id, None)
            .await
            .expect("re-add without node set");
        assert_eq!(third[0].node_set.as_deref(), Some("[\"alpha\"]"));

        // A re-add with another set replaces it, as `ext_metadata["node_set"] =
        // effective_node_set` does, and the row is still one row.
        let fourth = pipeline
            .add_with_params(
                input(),
                "re_add_ds",
                owner_id,
                None,
                &with_set(&["beta", "gamma"]),
            )
            .await
            .expect("re-add with another node set");
        assert_eq!(fourth[0].node_set.as_deref(), Some("[\"beta\",\"gamma\"]"));
        assert_eq!(
            metadata_json(&fourth[0]),
            serde_json::json!({"node_set": ["beta", "gamma"]})
        );
        let dataset = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "re_add_ds",
            owner_id,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        let rows = cognee_database::DeleteDb::get_dataset_data(&*db, dataset.id)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    /// A dedup hit rewrites the label and `external_metadata` like Python's
    /// update branch (`merge_existing_row_metadata`): an item without metadata
    /// keeps the stored object, an item with metadata replaces it, a label is
    /// written only when the item carries one.
    #[tokio::test]
    async fn re_add_refreshes_label_and_external_metadata() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();
        let item = |label: &str, meta: Option<&str>| {
            vec![DataInput::DataItem {
                data: Box::new(DataInput::Text("Refreshed content".into())),
                label: Some(label.into()),
                external_metadata: meta.map(String::from),
                system_metadata: None,
            }]
        };
        let first = pipeline
            .add(
                item("one", Some(r#"{"a":1}"#)),
                "refresh_ds",
                owner_id,
                None,
            )
            .await
            .unwrap();
        assert_eq!(first[0].label.as_deref(), Some("one"));

        let second = pipeline
            .add(
                item("two", Some(r#"{"b":2}"#)),
                "refresh_ds",
                owner_id,
                None,
            )
            .await
            .unwrap();
        assert_eq!(second[0].id, first[0].id);
        assert_eq!(second[0].label.as_deref(), Some("two"));
        assert_eq!(metadata_json(&second[0]), serde_json::json!({"b": 2}));
        let stored = cognee_database::IngestDb::get_data(&*db, first[0].id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.label.as_deref(), Some("two"));
        assert_eq!(metadata_json(&stored), serde_json::json!({"b": 2}));

        // No item metadata: the stored object is kept.
        let third = pipeline
            .add(item("three", None), "refresh_ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(third[0].label.as_deref(), Some("three"));
        assert_eq!(metadata_json(&third[0]), serde_json::json!({"b": 2}));

        // Plain text carries no label: the stored one stays.
        let fourth = pipeline
            .add(
                vec![DataInput::Text("Refreshed content".into())],
                "refresh_ds",
                owner_id,
                None,
            )
            .await
            .unwrap();
        assert_eq!(fourth[0].label.as_deref(), Some("three"));
    }

    /// The same content added from another file refreshes the source URI and
    /// the original location, as Python's update branch does with
    /// `source_uri` and `original_data_location`.
    #[tokio::test]
    async fn re_add_from_another_source_refreshes_source_uri() {
        let (pipeline, _db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, "same bytes in two files").unwrap();
            DataInput::FilePath(path.to_string_lossy().into_owned())
        };
        let (a, b) = (write("a.txt"), write("b.txt"));
        let first = pipeline
            .add(vec![a], "source_ds", owner_id, None)
            .await
            .unwrap();
        let first_uri = metadata_json(&first[0])["_cognee"]["source_uri"].clone();
        assert!(first_uri.as_str().unwrap().ends_with("a.txt"));

        let second = pipeline
            .add(vec![b], "source_ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(second[0].id, first[0].id);
        let uri = metadata_json(&second[0])["_cognee"]["source_uri"].clone();
        assert!(uri.as_str().unwrap().ends_with("b.txt"), "got {uri}");
        assert!(second[0].original_data_location.ends_with("b.txt"));
        assert_eq!(second[0].name, "b");
    }

    /// A re-add with an explicit empty node set clears the stored one, as
    /// Python's update branch does (`requested_node_set` is `[]`, then
    /// `merge_existing_row_metadata` drops the key, `ingest_data.py:551-564,
    /// 573`); a re-add without a node set keeps it.
    #[tokio::test]
    async fn re_add_with_an_empty_node_set_clears_the_stored_one() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();
        let add = |node_set: Option<Vec<String>>| {
            let pipeline = &pipeline;
            async move {
                let params = AddParams {
                    node_set,
                    ..AddParams::default()
                };
                pipeline
                    .add_with_params(
                        vec![DataInput::Text("Tagged content".into())],
                        "clear_set_ds",
                        owner_id,
                        None,
                        &params,
                    )
                    .await
                    .expect("add")
            }
        };
        let first = add(Some(vec!["tag".into()])).await;
        assert!(first[0].node_set.is_some());

        let kept = add(None).await;
        assert_eq!(kept[0].node_set, first[0].node_set, "absent keeps the set");

        let cleared = add(Some(vec![])).await;
        assert_eq!(cleared[0].id, first[0].id);
        assert_eq!(cleared[0].node_set, None);
        assert!(metadata_json(&cleared[0]).get("node_set").is_none());
        let stored = cognee_database::IngestDb::get_data(&*db, first[0].id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.node_set, None);
        assert!(metadata_json(&stored).get("node_set").is_none());
    }

    /// Python: `node_set=json.dumps(effective_node_set) if effective_node_set
    /// else None` — an empty list is stored as NULL, not `"[]"`, and no
    /// `node_set` key is written.
    #[tokio::test]
    async fn empty_node_set_is_stored_as_null_like_python() {
        let (pipeline, _db) = make_pipeline().await;
        let params = AddParams {
            node_set: Some(vec![]),
            ..AddParams::default()
        };
        let data = pipeline
            .add_with_params(
                vec![DataInput::DataItem {
                    data: Box::new(DataInput::Text("Empty node set".into())),
                    label: Some("item".into()),
                    external_metadata: Some(r#"{"source":"crm"}"#.into()),
                    system_metadata: None,
                }],
                "empty_set_ds",
                Uuid::new_v4(),
                None,
                &params,
            )
            .await
            .expect("add");
        assert_eq!(data[0].node_set, None);
        assert_eq!(
            metadata_json(&data[0]),
            serde_json::json!({"source": "crm"}),
            "no node_set key for an empty set"
        );
    }

    /// Port of Python's `validate_node_set_names`: the call's names and a
    /// DataItem's `external_metadata["node_set"]` are checked before
    /// anything is stored, and the whole call fails.
    #[tokio::test]
    async fn invalid_node_sets_are_rejected_before_anything_is_stored() {
        let (pipeline, db) = make_pipeline().await;
        let owner_id = Uuid::new_v4();

        let err = pipeline
            .add_with_params(
                vec![DataInput::Text("Blank name".into())],
                "invalid_set_ds",
                owner_id,
                None,
                &AddParams {
                    node_set: Some(vec!["alpha".into(), "  ".into()]),
                    ..AddParams::default()
                },
            )
            .await
            .expect_err("a blank name is rejected");
        assert!(
            matches!(
                err.downcast_ref::<IngestionError>(),
                Some(IngestionError::InvalidNodeSet { .. })
            ),
            "typed error, got: {err}"
        );

        for bad in [
            r#"{"node_set": "alpha"}"#,
            r#"{"node_set": ["alpha", 1]}"#,
            r#"{"node_set": [""]}"#,
        ] {
            let err = pipeline
                .add(
                    vec![DataInput::DataItem {
                        data: Box::new(DataInput::Text("Bad item key".into())),
                        label: Some("item".into()),
                        external_metadata: Some(bad.into()),
                        system_metadata: None,
                    }],
                    "invalid_set_ds",
                    owner_id,
                    None,
                )
                .await
                .expect_err("a bad item node_set is rejected");
            assert!(
                matches!(
                    err.downcast_ref::<IngestionError>(),
                    Some(IngestionError::InvalidNodeSet { .. })
                ),
                "metadata {bad}: typed error, got: {err}"
            );
        }

        // Nothing was stored: the dataset was never created.
        assert!(
            cognee_database::IngestDb::get_dataset_by_name_in_tenant(
                &*db,
                "invalid_set_ds",
                owner_id,
                None
            )
            .await
            .unwrap()
            .is_none()
        );

        // `null` means no node set, as `validate_node_set_names(None)` does.
        let data = pipeline
            .add(
                vec![DataInput::DataItem {
                    data: Box::new(DataInput::Text("Null item key".into())),
                    label: Some("item".into()),
                    external_metadata: Some(r#"{"node_set": null}"#.into()),
                    system_metadata: None,
                }],
                "null_set_ds",
                owner_id,
                None,
            )
            .await
            .expect("null is accepted");
        assert_eq!(data[0].node_set, None);
    }

    #[test]
    fn validate_node_set_value_follows_python() {
        assert!(validate_node_set_value(&serde_json::json!(null)).is_ok());
        assert!(validate_node_set_value(&serde_json::json!([])).is_ok());
        assert!(validate_node_set_value(&serde_json::json!(["a", "b c"])).is_ok());
        for bad in [
            serde_json::json!("a"),
            serde_json::json!({"a": 1}),
            serde_json::json!(1),
            serde_json::json!(["a", null]),
            serde_json::json!(["a", " "]),
        ] {
            assert!(validate_node_set_value(&bad).is_err(), "{bad}");
        }
        assert!(validate_node_set_names(&["a".into()]).is_ok());
        assert!(validate_node_set_names(&[]).is_ok());
        assert!(validate_node_set_names(&["a".into(), String::new()]).is_err());
    }

    /// JSON `null` and a blank string are "no metadata", for both merges, and
    /// no metadata is stored as `{}`, as Python does.
    #[test]
    fn json_null_item_metadata_is_no_metadata() {
        for absent in [None, Some("null".to_string()), Some(String::new())] {
            assert_eq!(
                merge_external_metadata(absent, None).unwrap(),
                Some("{}".to_string())
            );
        }
        assert_eq!(
            merge_external_metadata(Some(r#"{"a":1}"#.into()), None).unwrap(),
            Some(r#"{"a":1}"#.to_string()),
            "an object is stored verbatim"
        );
        assert_eq!(
            merge_external_metadata(Some("not json".into()), None).unwrap(),
            Some("not json".to_string()),
            "other text is stored verbatim, as before"
        );
        assert!(matches!(
            classify_item_metadata(Some("[1]")),
            ItemMetadata::Raw(raw) if raw == "[1]"
        ));
    }

    /// Python writes `_cognee.source_uri` for a file add too
    /// (`ingest_data.py:157-164`): the file's absolute `file://` URI. Raw text
    /// has no source and stores `{}`.
    #[tokio::test]
    async fn file_add_writes_source_uri_and_text_add_writes_empty_object() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "from a file").unwrap();
        let storage = MockStorage::new();

        let processed = process_input(
            &DataInput::FilePath(file.to_string_lossy().into_owned()),
            &storage,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();
        let canonical = std::fs::canonicalize(&file).unwrap();
        let metadata: serde_json::Value =
            serde_json::from_str(processed.external_metadata.as_deref().unwrap()).unwrap();
        assert_eq!(
            metadata,
            serde_json::json!({"_cognee": {"source_uri": format!("file://{}", canonical.display())}})
        );

        let text = process_input(
            &DataInput::Text("plain".into()),
            &storage,
            HashAlgorithm::Md5,
            Uuid::new_v4(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(text.external_metadata.as_deref(), Some("{}"));
    }

    #[test]
    fn source_uri_follows_python() {
        let item = |meta: &str, data: DataInput| DataInput::DataItem {
            data: Box::new(data),
            label: Some("l".into()),
            external_metadata: Some(meta.to_string()),
            system_metadata: None,
        };
        assert_eq!(
            source_uri_from_input(&DataInput::Url("https://example.com/a".into()), None),
            Some("https://example.com/a".to_string())
        );
        assert_eq!(
            source_uri_from_input(&DataInput::FilePath("file:///tmp/a.txt".into()), None),
            Some("file:///tmp/a.txt".to_string())
        );
        assert_eq!(
            source_uri_from_input(&DataInput::Text("x".into()), None),
            None
        );
        // An explicit `source_uri` in the item's metadata wins.
        assert_eq!(
            source_uri_from_input(
                &item(
                    r#"{"source_uri": " s3://b/k "}"#,
                    DataInput::Url("https://example.com/a".into())
                ),
                None
            ),
            Some("s3://b/k".to_string())
        );
        assert_eq!(path_to_file_uri("/tmp/a b.txt"), "file:///tmp/a%20b.txt");
        // `urllib.parse.quote` percent-encodes the UTF-8 bytes, upper-case hex.
        assert_eq!(
            path_to_file_uri("/tmp/caf\u{e9}/x+y.txt"),
            "file:///tmp/caf%C3%A9/x%2By.txt"
        );
        // `Path.resolve()`: a relative path is made absolute.
        let relative = path_to_file_uri("Cargo.toml");
        let absolute = std::fs::canonicalize("Cargo.toml").unwrap();
        assert_eq!(relative, format!("file://{}", absolute.display()));
        // `s3://` is kept as given, as Python keeps an `s3` locator.
        assert_eq!(
            source_uri_from_input(&DataInput::S3Path("s3://bucket/key.txt".into()), None),
            Some("s3://bucket/key.txt".to_string())
        );
        // A blank explicit `source_uri` does not win (`explicit.strip()`).
        assert_eq!(
            source_uri_from_input(
                &item(
                    r#"{"source_uri": "   "}"#,
                    DataInput::Url("https://example.com/a".into())
                ),
                None
            ),
            Some("https://example.com/a".to_string())
        );
        // Neither does one that is not a string.
        assert_eq!(
            source_uri_from_input(
                &item(r#"{"source_uri": 7}"#, DataInput::Text("x".into())),
                None
            ),
            None
        );
    }

    /// A file under the host's upload spool is an upload: no source, as
    /// Python's upload has none (SDK-1694 C5). Outside it, or with an
    /// explicit `source_uri`, nothing changes.
    #[test]
    fn a_spooled_upload_has_no_source() {
        let root = Path::new("/tmp/cognee-uploads/req-1");
        let spooled = |path: &str| DataInput::FilePath(path.to_string());
        let under = "file:///tmp/cognee-uploads/req-1/0/a.txt";
        assert_eq!(source_uri_from_input(&spooled(under), Some(root)), None);
        assert_eq!(
            source_uri_from_input(&spooled("/tmp/cognee-uploads/req-1/0/a.txt"), Some(root)),
            None
        );
        let item = |meta: Option<&str>| DataInput::DataItem {
            data: Box::new(spooled(under)),
            label: Some("l".into()),
            external_metadata: meta.map(str::to_string),
            system_metadata: None,
        };
        assert_eq!(source_uri_from_input(&item(None), Some(root)), None);
        // An explicit `source_uri` still wins.
        assert_eq!(
            source_uri_from_input(
                &item(Some(r#"{"source_uri": "https://e.com/a"}"#)),
                Some(root)
            ),
            Some("https://e.com/a".to_string())
        );
        // A sibling whose name only shares a prefix is not under the root.
        let sibling = "file:///tmp/cognee-uploads/req-10/a.txt";
        assert_eq!(
            source_uri_from_input(&spooled(sibling), Some(root)),
            Some(sibling.to_string())
        );
        // Without a root every local file is its own source.
        assert_eq!(
            source_uri_from_input(&spooled(under), None),
            Some(under.to_string())
        );
    }

    #[test]
    fn merge_external_metadata_nests_source_uri_under_cognee() {
        let merged = merge_external_metadata(
            Some(r#"{"k":1,"_cognee":{"x":2}}"#.into()),
            Some("https://example.com"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&merged).unwrap(),
            serde_json::json!({"k": 1, "_cognee": {"x": 2, "source_uri": "https://example.com"}})
        );
    }

    /// A caller of the public `persist_data` with `ProcessedInput::node_set`
    /// set gets both writes — the merge lives where the row is built, not in
    /// the `AddPipeline` task closure.
    #[tokio::test]
    async fn persist_data_writes_node_set_to_column_and_metadata() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let mut processed = process_input(
            &DataInput::DataItem {
                data: Box::new(DataInput::Text("Direct persist".into())),
                label: Some("item".into()),
                external_metadata: Some(r#"{"source":"crm","node_set":["stale"]}"#.into()),
                system_metadata: None,
            },
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        processed.node_set = Some(vec!["alpha".into()]);

        let data = persist_data(&processed, &storage, &db, "direct_ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(data.node_set.as_deref(), Some("[\"alpha\"]"));
        assert_eq!(
            metadata_json(&data),
            serde_json::json!({"source": "crm", "node_set": ["alpha"]})
        );
        let documents = cognee_models::classify_documents(std::slice::from_ref(&data));
        assert_eq!(documents[0].base.source_node_set.as_deref(), Some("alpha"));

        // Blank names are refused on this entry point too.
        processed.node_set = Some(vec![String::new()]);
        let err = persist_data(&processed, &storage, &db, "direct_ds", owner_id, None)
            .await
            .expect_err("blank name");
        assert!(matches!(
            err.downcast_ref::<IngestionError>(),
            Some(IngestionError::InvalidNodeSet { .. })
        ));
    }

    /// Process `text` for `owner_id` and persist it pinned to `pin` in the
    /// dataset `name` (`None`: unpinned).
    async fn persist_text(
        db: &cognee_database::DatabaseConnection,
        storage: &MockStorage,
        owner_id: Uuid,
        name: &str,
        text: &str,
        pin: Option<Uuid>,
    ) -> Result<Data, Box<dyn std::error::Error>> {
        let mut processed = process_input(
            &DataInput::Text(text.into()),
            storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        processed.pinned_id = pin;
        persist_data(&processed, storage, db, name, owner_id, None).await
    }

    /// A pinned item refreshes its row in place: the id, owner, creation time
    /// and (here) the cognify marker of unchanged content survive; changed
    /// content rewrites the hashes and locations and clears the marker.
    #[tokio::test]
    async fn a_pinned_persist_refreshes_the_row_and_keeps_its_id() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let old = persist_text(&db, &storage, owner_id, "ds", "old content", None)
            .await
            .unwrap();
        let dataset_id = old.dataset_id.unwrap();
        ops::data::mark_cognify_pipeline_status_complete(&db, old.id, dataset_id)
            .await
            .unwrap();

        // Same content, pinned: the row is kept, the marker too.
        let same = persist_text(&db, &storage, owner_id, "ds", "old content", Some(old.id))
            .await
            .unwrap();
        assert_eq!(same.id, old.id);
        assert!(
            same.pipeline_status.is_some(),
            "unchanged content keeps the marker"
        );

        // New content, pinned: same id, new hash and locations, marker cleared.
        let new = persist_text(&db, &storage, owner_id, "ds", "new content", Some(old.id))
            .await
            .unwrap();
        assert_eq!(new.id, old.id);
        assert_ne!(new.content_hash, old.content_hash);
        assert_ne!(new.raw_data_location, old.raw_data_location);
        assert_eq!(new.created_at, old.created_at);
        let stored = IngestDb::get_data(&db, old.id).await.unwrap().unwrap();
        assert_eq!(stored.content_hash, new.content_hash);
        assert!(
            stored.pipeline_status.is_none(),
            "changed content clears the cognify marker"
        );
        let in_dataset = cognee_database::DeleteDb::get_dataset_data(&db, dataset_id)
            .await
            .unwrap();
        assert_eq!(in_dataset.len(), 1, "still one row");
    }

    /// A pin resolves through `legacy_id`, and keeps it.
    #[tokio::test]
    async fn a_pinned_persist_resolves_a_legacy_id() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let mut forked = persist_text(&db, &storage, owner_id, "ds", "content", None)
            .await
            .unwrap();
        let legacy = Uuid::new_v4();
        forked.legacy_id = Some(legacy);
        cognee_database::ops::data::update_data(&db, forked.clone())
            .await
            .unwrap();

        let refreshed = persist_text(&db, &storage, owner_id, "ds", "changed", Some(legacy))
            .await
            .unwrap();
        assert_eq!(refreshed.id, forked.id, "resolved to the forked row");
        let stored = IngestDb::get_data(&db, forked.id).await.unwrap().unwrap();
        assert_eq!(stored.legacy_id, Some(legacy), "the legacy id is kept");
        assert!(
            IngestDb::get_data(&db, legacy).await.unwrap().is_none(),
            "no row was created under the legacy id"
        );
    }

    /// A pin that names no row creates one under that id (dlt derives stable
    /// ids this way); content equal to ANOTHER row's gets a row of its own,
    /// since a pinned item skips the content-hash lookup.
    #[tokio::test]
    async fn a_pinned_persist_of_an_unknown_id_creates_it_and_skips_dedup() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let first = persist_text(&db, &storage, owner_id, "ds", "same content", None)
            .await
            .unwrap();
        let pin = Uuid::new_v4();
        let second = persist_text(&db, &storage, owner_id, "ds", "same content", Some(pin))
            .await
            .unwrap();
        assert_eq!(second.id, pin, "created under the pinned id");
        assert_ne!(second.id, first.id, "no dedup onto the other row");
        let rows = cognee_database::DeleteDb::get_dataset_data(&db, first.dataset_id.unwrap())
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "two rows hold the content");
    }

    /// A pinned id that belongs to a row of another dataset is refused and
    /// the row is not touched.
    #[tokio::test]
    async fn a_foreign_pin_is_refused_and_leaves_the_row_alone() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let theirs = persist_text(&db, &storage, owner_id, "ds_a", "theirs", None)
            .await
            .unwrap();
        persist_text(&db, &storage, owner_id, "ds_b", "mine", None)
            .await
            .unwrap();

        let err = persist_text(
            &db,
            &storage,
            owner_id,
            "ds_b",
            "overwrite",
            Some(theirs.id),
        )
        .await
        .expect_err("a row of another dataset");
        assert!(
            matches!(
                err.downcast_ref::<IngestionError>(),
                Some(IngestionError::PinnedIdNotInDataset { .. })
            ),
            "got {err}"
        );
        let stored = IngestDb::get_data(&db, theirs.id).await.unwrap().unwrap();
        assert_eq!(stored.content_hash, theirs.content_hash, "row untouched");
    }

    /// The metadata of a pinned refresh is a PATCH, as Python's
    /// `merge_existing_row_metadata` (`ingest_data.py:60-113`): an item with no
    /// metadata keeps the stored one, an explicit `{}` clears it, an object
    /// replaces it; the new `source_uri` always lands in `_cognee.source_uri`,
    /// and a content change without one drops the stored one; node set:
    /// `None` keeps, a list replaces, an empty list clears.
    #[test]
    fn pinned_metadata_is_a_patch() {
        let stored = r#"{"k":"v","node_set":["a"],"_cognee":{"source_uri":"file:///old","x":1}}"#;
        let stored_ns = Some(r#"["a"]"#);
        let json = |meta: Option<String>| -> serde_json::Value {
            serde_json::from_str(&meta.expect("metadata is always written")).unwrap()
        };

        // Nothing carried, content unchanged: everything stored is kept.
        let (meta, ns) =
            merge_pinned_row_metadata(Some(stored), stored_ns, None, None, None, false).unwrap();
        assert_eq!(
            json(meta),
            serde_json::from_str::<serde_json::Value>(stored).unwrap()
        );
        assert_eq!(ns.as_deref(), Some(r#"["a"]"#));

        // `null` and a blank string are "nothing carried" too.
        for absent in ["null", " "] {
            let (meta, _) =
                merge_pinned_row_metadata(Some(stored), stored_ns, Some(absent), None, None, false)
                    .unwrap();
            assert_eq!(json(meta)["k"], "v", "{absent:?} keeps the stored metadata");
        }

        // Raw text replaced, no source: the stale source uri goes, the rest of
        // `_cognee` stays.
        let (meta, _) =
            merge_pinned_row_metadata(Some(stored), stored_ns, None, None, None, true).unwrap();
        assert_eq!(
            json(meta),
            serde_json::json!({"k": "v", "node_set": ["a"], "_cognee": {"x": 1}})
        );

        // A plain file replaces the content: the stored keys are KEPT and the
        // source uri is the new file's.
        let (meta, _) = merge_pinned_row_metadata(
            Some(stored),
            stored_ns,
            None,
            Some("file:///new.txt"),
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            json(meta),
            serde_json::json!({
                "k": "v",
                "node_set": ["a"],
                "_cognee": {"source_uri": "file:///new.txt", "x": 1}
            })
        );

        // An explicit `{}` clears the stored metadata (the node set column
        // still mirrors in).
        let (meta, ns) =
            merge_pinned_row_metadata(Some(stored), stored_ns, Some("{}"), None, None, true)
                .unwrap();
        assert_eq!(json(meta), serde_json::json!({"node_set": ["a"]}));
        assert_eq!(ns.as_deref(), Some(r#"["a"]"#));

        // The item brings metadata: it replaces the stored one; the source
        // lands on top.
        let (meta, ns) = merge_pinned_row_metadata(
            Some(stored),
            stored_ns,
            Some(r#"{"x":1}"#),
            Some("https://new"),
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            json(meta),
            serde_json::json!({"x": 1, "_cognee": {"source_uri": "https://new"}, "node_set": ["a"]})
        );
        assert_eq!(ns.as_deref(), Some(r#"["a"]"#));

        // Stored metadata that is not an object counts as empty.
        let (meta, _) =
            merge_pinned_row_metadata(Some("[1,2]"), None, None, Some("s3://b/k"), None, true)
                .unwrap();
        assert_eq!(
            json(meta),
            serde_json::json!({"_cognee": {"source_uri": "s3://b/k"}})
        );

        // A node set replaces; an empty one clears; the item's own node set
        // counts as passed and is unioned with the call's.
        let names = vec!["b".to_string()];
        let (meta, ns) =
            merge_pinned_row_metadata(Some(stored), stored_ns, None, None, Some(&names), false)
                .unwrap();
        assert_eq!(ns.as_deref(), Some(r#"["b"]"#));
        assert_eq!(json(meta)["node_set"], serde_json::json!(["b"]));
        let (meta, ns) =
            merge_pinned_row_metadata(Some(stored), stored_ns, None, None, Some(&[]), false)
                .unwrap();
        assert_eq!(ns, None);
        assert!(json(meta).get("node_set").is_none());
        let (_, ns) = merge_pinned_row_metadata(
            Some(stored),
            stored_ns,
            Some(r#"{"node_set":["c","b"]}"#),
            None,
            Some(&names),
            false,
        )
        .unwrap();
        assert_eq!(ns.as_deref(), Some(r#"["b","c"]"#));
    }

    /// End to end through `process_input` + `persist_data`: a pinned refresh
    /// with a plain file keeps the user's stored metadata keys and records the
    /// new file as `_cognee.source_uri` (Python keeps stored metadata when the
    /// item carries none, `ingest_data.py:85-87`).
    #[tokio::test]
    async fn a_pinned_file_refresh_keeps_the_stored_metadata() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let first = process_input(
            &DataInput::DataItem {
                data: Box::new(DataInput::Text("old content".into())),
                label: Some("item".into()),
                external_metadata: Some(r#"{"source":"crm"}"#.into()),
                system_metadata: None,
            },
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        let old = persist_data(&first, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.txt");
        std::fs::write(&path, "new content").unwrap();
        let mut processed = process_input(
            &DataInput::FilePath(path.to_string_lossy().into_owned()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        processed.pinned_id = Some(old.id);
        let refreshed = persist_data(&processed, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();

        assert_eq!(refreshed.id, old.id);
        let meta: serde_json::Value =
            serde_json::from_str(refreshed.external_metadata.as_deref().unwrap()).unwrap();
        assert_eq!(meta["source"], "crm", "the stored key survives: {meta}");
        let uri = meta["_cognee"]["source_uri"].as_str().unwrap();
        assert!(
            uri.starts_with("file://") && uri.ends_with("/new.txt"),
            "{uri}"
        );
    }

    /// A text records the file it was stored as as its original location, plain
    /// or wrapped in a `DataItem` (labelled, metadata only, nested).
    #[tokio::test]
    async fn a_labelled_text_records_its_stored_file_as_original_location() {
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let process = |input: DataInput| {
            let storage = &storage;
            async move {
                process_input(&input, storage, HashAlgorithm::Md5, owner_id, None)
                    .await
                    .unwrap()
            }
        };

        let text = || DataInput::Text("a note".into());
        let wrap =
            |data: DataInput, label: Option<&str>, metadata: Option<&str>| DataInput::DataItem {
                data: Box::new(data),
                label: label.map(str::to_string),
                external_metadata: metadata.map(str::to_string),
                system_metadata: None,
            };

        let plain = process(text()).await;
        assert_eq!(plain.original_location, plain.raw_data_uri);
        for (case, input) in [
            ("labelled", wrap(text(), Some("finance"), None)),
            (
                "metadata only",
                wrap(text(), None, Some(r#"{"source":"crm"}"#)),
            ),
            (
                "nested",
                wrap(wrap(text(), Some("inner"), None), Some("outer"), None),
            ),
        ] {
            let processed = process(input).await;
            assert_eq!(
                processed.original_location, processed.raw_data_uri,
                "{case}"
            );
        }
    }

    /// Through `persist_data`: a row an older build stored as `text://inline`
    /// is corrected when the same text is added again, labelled.
    #[tokio::test]
    async fn re_adding_a_labelled_text_fixes_an_inline_location() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let mut old = process_input(
            &DataInput::Text("a note".into()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        old.original_location = "text://inline".into();
        let stored = persist_data(&old, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(stored.original_data_location, "text://inline");

        let labelled = DataInput::DataItem {
            data: Box::new(DataInput::Text("a note".into())),
            label: Some("finance".into()),
            external_metadata: None,
            system_metadata: None,
        };
        let again = process_input(&labelled, &storage, HashAlgorithm::Md5, owner_id, None)
            .await
            .unwrap();
        let refreshed = persist_data(&again, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();

        assert_eq!(refreshed.id, stored.id);
        // The stored row, not the snapshot `persist_data` returns.
        let reread = IngestDb::get_data(&db, refreshed.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reread.original_data_location, again.raw_data_uri);
    }

    /// A `Binary` upload, bare or wrapped in a `DataItem`, is stored as it
    /// arrived at `<content_hash>/<file name>`, and that file is its original
    /// location, apart from the extracted text.
    #[tokio::test]
    async fn a_binary_upload_is_stored_as_its_original_location() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        let owner_id = Uuid::new_v4();
        let process = |input: DataInput| {
            let storage = &storage;
            async move {
                process_input(&input, storage, HashAlgorithm::Md5, owner_id, None)
                    .await
                    .unwrap()
            }
        };

        let upload = b"an uploaded note".to_vec();
        let binary = || DataInput::Binary {
            data: upload.clone(),
            name: "uploads/notes.txt".into(),
        };
        let wrap = |data: DataInput, label: Option<&str>| DataInput::DataItem {
            data: Box::new(data),
            label: label.map(str::to_string),
            external_metadata: None,
            system_metadata: None,
        };

        for (case, input) in [
            ("bare", binary()),
            ("labelled", wrap(binary(), Some("finance"))),
            ("nested", wrap(wrap(binary(), Some("inner")), None)),
        ] {
            let processed = process(input).await;
            let key = format!("{}/notes.txt", processed.content_hash);
            let expected = format!("file://{}", temp_dir.path().join(&key).display());
            assert_eq!(processed.original_location, expected, "{case}");
            assert_eq!(storage.retrieve(&key).await.unwrap(), upload, "{case}");
            assert_ne!(
                processed.original_location, processed.raw_data_uri,
                "{case}"
            );
        }
    }

    /// A `Binary` whose file name cannot be stored fails the add with
    /// `InvalidUploadName` and writes nothing.
    #[tokio::test]
    async fn a_binary_upload_with_a_bad_name_is_refused() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        let long = "a".repeat(256);
        for name in ["", "uploads/", "dir\\", ".", "x/..", "a\0b.txt", &long] {
            let input = DataInput::Binary {
                data: b"bytes".to_vec(),
                name: name.into(),
            };
            let error = process_input(&input, &storage, HashAlgorithm::Md5, Uuid::new_v4(), None)
                .await
                .expect_err(name);
            assert!(
                matches!(
                    error.downcast_ref::<IngestionError>(),
                    Some(IngestionError::InvalidUploadName { .. })
                ),
                "{name:?}: {error}"
            );
        }
        let written: Vec<_> = std::fs::read_dir(temp_dir.path()).unwrap().collect();
        assert!(written.is_empty(), "nothing is stored: {written:?}");
    }

    /// The longest name accepted, 255 bytes, is stored: its temp file must
    /// fit the file system's name limit too.
    #[tokio::test]
    async fn a_binary_upload_with_a_255_byte_name_is_stored() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        let name = format!("{}.txt", "a".repeat(251));
        let input = DataInput::Binary {
            data: b"a note with a long name".to_vec(),
            name: name.clone(),
        };
        let processed = process_input(&input, &storage, HashAlgorithm::Md5, Uuid::new_v4(), None)
            .await
            .unwrap();
        let stored = temp_dir.path().join(&processed.content_hash).join(&name);
        assert!(stored.exists(), "{}", stored.display());
    }

    /// An upload whose loader fails is not stored: no row will point at it.
    #[tokio::test]
    async fn a_failed_add_leaves_no_upload_behind() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        let input = DataInput::Binary {
            data: vec![0xff, 0xfe, 0x00, 0x80],
            name: "bad.txt".into(),
        };
        process_input(&input, &storage, HashAlgorithm::Md5, Uuid::new_v4(), None)
            .await
            .expect_err("non-UTF-8 text fails in the loader");
        let written: Vec<_> = std::fs::read_dir(temp_dir.path()).unwrap().collect();
        assert!(written.is_empty(), "nothing is stored: {written:?}");
    }

    /// Through `persist_data`: a row an older build stored as `binary://<name>`
    /// points at the stored upload once the same upload is added again.
    #[tokio::test]
    async fn re_adding_a_binary_fixes_a_binary_scheme_location() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        let owner_id = Uuid::new_v4();
        let upload = DataInput::Binary {
            data: b"an uploaded note".to_vec(),
            name: "notes.txt".into(),
        };

        let mut old = process_input(&upload, &storage, HashAlgorithm::Md5, owner_id, None)
            .await
            .unwrap();
        old.original_location = "binary://notes.txt".into();
        let stored = persist_data(&old, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(stored.original_data_location, "binary://notes.txt");

        let again = process_input(&upload, &storage, HashAlgorithm::Md5, owner_id, None)
            .await
            .unwrap();
        let refreshed = persist_data(&again, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(refreshed.id, stored.id);
        let reread = IngestDb::get_data(&db, refreshed.id)
            .await
            .unwrap()
            .unwrap();
        let key = format!("{}/notes.txt", again.content_hash);
        let expected = format!("file://{}", temp_dir.path().join(key).display());
        assert_eq!(reread.original_data_location, expected);
    }

    /// Re-adding the same bytes under a new name moves the row on to the new
    /// copy and removes the old one, which nothing points at any more.
    #[tokio::test]
    async fn re_adding_an_upload_under_a_new_name_removes_the_old_copy() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        let owner_id = Uuid::new_v4();
        let add = |name: &str| DataInput::Binary {
            data: b"an uploaded note".to_vec(),
            name: name.into(),
        };

        let old = process_input(
            &add("old.txt"),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        persist_data(&old, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();
        let folder = temp_dir.path().join(&old.content_hash);
        // Its row is saved: the add's claims end, as in the pipeline.
        drop(old);

        let new = process_input(
            &add("new.txt"),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        persist_data(&new, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();

        assert!(!folder.join("old.txt").exists(), "the old copy is removed");
        assert!(folder.join("new.txt").exists(), "the new copy stays");
    }

    /// A re-add keeps the old copy while a row of another dataset still
    /// points at it.
    #[tokio::test]
    async fn re_adding_an_upload_keeps_a_copy_another_row_uses() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(temp_dir.path().to_path_buf());
        let owner_id = Uuid::new_v4();
        let process = |name: &str| {
            let input = DataInput::Binary {
                data: b"an uploaded note".to_vec(),
                name: name.into(),
            };
            let storage = &storage;
            async move {
                process_input(&input, storage, HashAlgorithm::Md5, owner_id, None)
                    .await
                    .unwrap()
            }
        };

        for dataset in ["ds1", "ds2"] {
            let old = process("old.txt").await;
            persist_data(&old, &storage, &db, dataset, owner_id, None)
                .await
                .unwrap();
        }
        let new = process("new.txt").await;
        persist_data(&new, &storage, &db, "ds1", owner_id, None)
            .await
            .unwrap();

        let folder = temp_dir.path().join(&new.content_hash);
        assert!(folder.join("old.txt").exists(), "ds2's row still uses it");
        assert!(folder.join("new.txt").exists());
    }

    /// `location` with its file name lowercased.
    fn lowercase_name(location: &str) -> String {
        match location.rsplit_once('/') {
            Some((folder, name)) => format!("{folder}/{}", name.to_lowercase()),
            None => location.to_lowercase(),
        }
    }

    /// A store on a case-insensitive file system (APFS, NTFS): names that
    /// differ only in case are one file. Locations come back as given.
    struct CaseInsensitive(cognee_storage::LocalStorage);

    #[async_trait::async_trait]
    impl StorageTrait for CaseInsensitive {
        async fn store(
            &self,
            data: &[u8],
            file_name: &str,
        ) -> Result<String, cognee_storage::StorageError> {
            self.0.store(data, &lowercase_name(file_name)).await?;
            Ok(file_name.to_string())
        }
        async fn store_stream_dyn(
            &self,
            reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            file_name: &str,
        ) -> Result<String, cognee_storage::StorageError> {
            self.0
                .store_stream_dyn(reader, &lowercase_name(file_name))
                .await?;
            Ok(file_name.to_string())
        }
        async fn create_writer(
            &self,
            file_name: &str,
        ) -> Result<cognee_storage::StorageWriter, cognee_storage::StorageError> {
            self.0.create_writer(&lowercase_name(file_name)).await
        }
        async fn retrieve(&self, location: &str) -> Result<Vec<u8>, cognee_storage::StorageError> {
            self.0.retrieve(&lowercase_name(location)).await
        }
        async fn exists(&self, location: &str) -> Result<bool, cognee_storage::StorageError> {
            self.0.exists(&lowercase_name(location)).await
        }
        async fn delete(&self, location: &str) -> Result<(), cognee_storage::StorageError> {
            self.0.delete(&lowercase_name(location)).await
        }
        fn get_full_path(&self, location: &str) -> PathBuf {
            self.0.get_full_path(&lowercase_name(location))
        }
        fn base_path(&self) -> &str {
            self.0.base_path()
        }
        async fn initialize(&self) -> Result<(), cognee_storage::StorageError> {
            self.0.initialize().await
        }
        async fn remove_all(&self) -> Result<(), cognee_storage::StorageError> {
            self.0.remove_all().await
        }
        async fn remove_empty_parent(
            &self,
            location: &str,
        ) -> Result<(), cognee_storage::StorageError> {
            self.0.remove_empty_parent(&lowercase_name(location)).await
        }
    }

    /// On a case-insensitive file system, re-adding an upload under a name
    /// that differs only in case overwrites the same file; it is not removed
    /// as replaced.
    #[tokio::test]
    async fn re_adding_under_a_name_differing_in_case_keeps_the_file() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = CaseInsensitive(cognee_storage::LocalStorage::new(
            temp_dir.path().to_path_buf(),
        ));
        let owner_id = Uuid::new_v4();
        let mut row = None;
        for name in ["Notes.txt", "notes.txt"] {
            let input = DataInput::Binary {
                data: b"an uploaded note".to_vec(),
                name: name.into(),
            };
            let processed = process_input(&input, &storage, HashAlgorithm::Md5, owner_id, None)
                .await
                .unwrap();
            row = Some(
                persist_data(&processed, &storage, &db, "ds", owner_id, None)
                    .await
                    .unwrap(),
            );
        }

        let row = row.unwrap();
        assert!(row.original_data_location.ends_with("/notes.txt"));
        assert!(storage.exists(&row.original_data_location).await.unwrap());
    }

    /// A re-add whose item carries metadata but no label keeps the stored
    /// label (Python `ingest_data.py`: an absent label leaves it unchanged).
    #[tokio::test]
    async fn a_re_add_without_a_label_keeps_the_stored_label() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let item = |label: Option<&str>, metadata: &str| DataInput::DataItem {
            data: Box::new(DataInput::Text("same content".into())),
            label: label.map(str::to_string),
            external_metadata: Some(metadata.into()),
            system_metadata: None,
        };

        let first = process_input(
            &item(Some("first"), r#"{"source":"crm"}"#),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        let stored = persist_data(&first, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();
        let again = process_input(
            &item(None, r#"{"source":"erp"}"#),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        let refreshed = persist_data(&again, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();

        assert_eq!(refreshed.id, stored.id);
        assert_eq!(refreshed.label.as_deref(), Some("first"));
        let meta: serde_json::Value =
            serde_json::from_str(refreshed.external_metadata.as_deref().unwrap()).unwrap();
        assert_eq!(meta["source"], "erp", "the new metadata is written: {meta}");
    }

    /// `DataItem.system_metadata` is written to `Data.system_metadata`, never
    /// merged into `external_metadata`, and on a dedup re-add follows Python's
    /// rule (`ingest_data.py:589`): the item's own stamp replaces the stored
    /// one, an item without one keeps it (the content did not change).
    #[tokio::test]
    async fn system_metadata_is_persisted_and_kept_on_a_plain_re_add() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let item = |system: Option<&str>| DataInput::DataItem {
            data: Box::new(DataInput::Text("manifest body".into())),
            label: None,
            external_metadata: Some(r#"{"user":"note"}"#.into()),
            system_metadata: system.map(str::to_string),
        };
        let add = |input: DataInput| {
            let storage = &storage;
            let db = &db;
            async move {
                let processed = process_input(&input, storage, HashAlgorithm::Md5, owner_id, None)
                    .await
                    .unwrap();
                persist_data(&processed, storage, db, "ds", owner_id, None)
                    .await
                    .unwrap()
            }
        };
        let reread = |id: Uuid| {
            let db = &db;
            async move { IngestDb::get_data(db, id).await.unwrap().unwrap() }
        };

        let stored = add(item(Some(r#"{"source":"code_repo"}"#))).await;
        let row = reread(stored.id).await;
        assert_eq!(
            row.system_metadata.as_deref(),
            Some(r#"{"source":"code_repo"}"#)
        );
        let meta: serde_json::Value =
            serde_json::from_str(row.external_metadata.as_deref().unwrap()).unwrap();
        assert!(meta.get("source").is_none(), "not merged: {meta}");

        let again = add(item(None)).await;
        assert_eq!(again.id, stored.id);
        assert_eq!(
            reread(stored.id).await.system_metadata.as_deref(),
            Some(r#"{"source":"code_repo"}"#),
            "a re-add without a stamp keeps the stored one"
        );

        let restamped = add(item(Some(r#"{"source":"code"}"#))).await;
        assert_eq!(
            restamped.system_metadata.as_deref(),
            Some(r#"{"source":"code"}"#)
        );
        assert_eq!(
            reread(stored.id).await.system_metadata.as_deref(),
            Some(r#"{"source":"code"}"#),
            "the item's own stamp replaces the stored one"
        );

        let plain = add(DataInput::Text("plain text".into())).await;
        assert_eq!(reread(plain.id).await.system_metadata, None);
    }

    /// A dedup re-add that changes only the label: Python writes the label
    /// and, with no stamp on the item and unchanged content, never touches
    /// `system_metadata` (`ingest_data.py:589-597`). The refresh write still
    /// happens (the label changed) and must keep the stored stamp.
    #[tokio::test]
    async fn a_relabelling_re_add_without_a_stamp_keeps_the_stored_one() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let item = |label: &str, system: Option<&str>| DataInput::DataItem {
            data: Box::new(DataInput::Text("labelled manifest".into())),
            label: Some(label.into()),
            external_metadata: None,
            system_metadata: system.map(str::to_string),
        };
        let add = |input: DataInput| {
            let storage = &storage;
            let db = &db;
            async move {
                let processed = process_input(&input, storage, HashAlgorithm::Md5, owner_id, None)
                    .await
                    .unwrap();
                persist_data(&processed, storage, db, "ds", owner_id, None)
                    .await
                    .unwrap()
            }
        };

        let stored = add(item("first", Some(r#"{"source":"code_repo"}"#))).await;
        let again = add(item("second", None)).await;
        assert_eq!(again.id, stored.id);
        assert_eq!(again.label.as_deref(), Some("second"));
        assert_eq!(
            again.system_metadata.as_deref(),
            Some(r#"{"source":"code_repo"}"#),
            "the returned row keeps the stamp"
        );
        let row = IngestDb::get_data(&db, stored.id).await.unwrap().unwrap();
        assert_eq!(row.label.as_deref(), Some("second"), "label rewritten");
        assert_eq!(
            row.system_metadata.as_deref(),
            Some(r#"{"source":"code_repo"}"#),
            "stamp untouched"
        );
    }

    /// Python types `DataItem.system_metadata` as `dict | None`
    /// (`data_item.py:21`): an object is stored, `null` is no stamp, and
    /// anything else is refused before anything is stored.
    #[tokio::test]
    async fn system_metadata_must_be_a_json_object() {
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let item = |system: &str| DataInput::DataItem {
            data: Box::new(DataInput::Text("stamped body".into())),
            label: None,
            external_metadata: None,
            system_metadata: Some(system.to_string()),
        };

        for bad in [r#"["code"]"#, r#""code""#, "7", "true", "", "{not json"] {
            let err = process_input(&item(bad), &storage, HashAlgorithm::Md5, owner_id, None)
                .await
                .expect_err("a non-object stamp is refused");
            assert!(
                matches!(
                    err.downcast_ref::<IngestionError>(),
                    Some(IngestionError::InvalidSystemMetadata { .. })
                ),
                "stamp {bad:?}: typed error, got: {err}"
            );
        }

        let processed = process_input(&item("null"), &storage, HashAlgorithm::Md5, owner_id, None)
            .await
            .unwrap();
        assert_eq!(processed.system_metadata, None, "null is no stamp");
        let processed = process_input(
            &item(r#"{"source": "code"}"#),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            processed.system_metadata.as_deref(),
            Some(r#"{"source": "code"}"#),
            "an object is kept as given"
        );
    }

    /// A pinned re-ingest (`update()`): the stamp follows the content. New
    /// content gets the stamp its own item carries, including none
    /// (Python `ingest_data.py:583-590`); unchanged content keeps it.
    #[tokio::test]
    async fn a_pinned_re_ingest_of_new_content_drops_the_old_stamp() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let stamped = DataInput::DataItem {
            data: Box::new(DataInput::Text("v1".into())),
            label: None,
            external_metadata: None,
            system_metadata: Some(r#"{"source":"code"}"#.into()),
        };
        let first = process_input(&stamped, &storage, HashAlgorithm::Md5, owner_id, None)
            .await
            .unwrap();
        let stored = persist_data(&first, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();

        // Same content, no stamp: kept.
        let mut same = process_input(
            &DataInput::Text("v1".into()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        same.pinned_id = Some(stored.id);
        let kept = persist_data(&same, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(
            kept.system_metadata.as_deref(),
            Some(r#"{"source":"code"}"#)
        );

        // New content, no stamp: cleared.
        let mut changed = process_input(
            &DataInput::Text("v2".into()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        changed.pinned_id = Some(stored.id);
        let replaced = persist_data(&changed, &storage, &db, "ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(replaced.id, stored.id);
        let row = IngestDb::get_data(&db, stored.id).await.unwrap().unwrap();
        assert_eq!(row.system_metadata, None);
    }

    /// A pinned add takes exactly one item.
    #[tokio::test]
    async fn a_pinned_add_refuses_other_than_one_item() {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let storage: Arc<dyn StorageTrait> = Arc::new(MockStorage::new());
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());
        let vector_db: Arc<dyn VectorDB> = Arc::new(cognee_vector::MockVectorDB::new());
        let pipeline = AddPipeline::new(Arc::clone(&storage), db.clone() as Arc<dyn IngestDb>)
            .with_thread_pool(Arc::new(
                cognee_core::RayonThreadPool::with_default_threads().unwrap(),
            ))
            .with_graph_db(graph_db)
            .with_vector_db(vector_db)
            .with_database(db.clone());
        let params = AddParams {
            pinned_id: Some(Uuid::new_v4()),
            ..AddParams::default()
        };
        let err = pipeline
            .add_with_params(
                vec![DataInput::Text("a".into()), DataInput::Text("b".into())],
                "ds",
                Uuid::new_v4(),
                None,
                &params,
            )
            .await
            .expect_err("two items");
        assert!(
            matches!(
                err.downcast_ref::<IngestionError>(),
                Some(IngestionError::PinnedIdNeedsOneItem { items: 2 })
            ),
            "got {err}"
        );
    }

    /// A direct `persist_data*` caller whose node set is refused must not
    /// leave an empty dataset behind: the names are checked before the
    /// dataset is resolved or created (and before the owner is granted on it).
    #[tokio::test]
    async fn persist_data_rejects_the_node_set_before_creating_the_dataset() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let acl = cognee_test_utils::MockAclDb::new();

        let mut processed = process_input(
            &DataInput::Text("Orphan check".into()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        processed.node_set = Some(vec!["alpha".into(), " ".into()]);

        let err = persist_data_with_acl(
            &processed,
            &storage,
            &db,
            "orphan_ds",
            owner_id,
            None,
            Some(&acl),
            None,
        )
        .await
        .expect_err("blank name");
        assert!(matches!(
            err.downcast_ref::<IngestionError>(),
            Some(IngestionError::InvalidNodeSet { .. })
        ));

        assert!(
            cognee_database::IngestDb::get_dataset_by_name_in_tenant(
                &db,
                "orphan_ds",
                owner_id,
                None
            )
            .await
            .unwrap()
            .is_none(),
            "no dataset was created for the refused call"
        );
        assert!(
            cognee_database::IngestDb::get_data(&db, processed.data_id)
                .await
                .unwrap()
                .is_none(),
            "no row was created either"
        );
        let generated_id = generate_dataset_id("orphan_ds", owner_id, None);
        assert!(
            !cognee_database::AclDb::has_permission(&acl, owner_id, generated_id, "write")
                .await
                .unwrap(),
            "no owner grant was written for the dataset that was never created"
        );
    }

    /// "Already carries this set" is decided on the parsed JSON: a row Python
    /// wrote spells the set with `json.dumps` spacing (`["a", "b"]`), and
    /// re-adding it under the same set must not rewrite the row.
    #[tokio::test]
    async fn re_add_under_the_same_set_leaves_a_python_written_row_untouched() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let mut processed = process_input(
            &DataInput::Text("Python-written row".into()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();

        // The row as Python's `ingest_data` stores it for node_set=["a", "b"]:
        // `json.dumps(effective_node_set)` in the column, and the metadata
        // dict (a JSON column) rendered with the same spacing.
        let python_column = r#"["a", "b"]"#;
        let python_metadata = r#"{"source": "crm", "node_set": ["a", "b"]}"#;
        let row = Data::builder(
            processed.data_id,
            processed.name.clone(),
            processed.raw_data_uri.clone(),
            processed.original_location.clone(),
            "txt",
            "text/plain",
            processed.content_hash.clone(),
            owner_id,
        )
        .node_set(python_column)
        .external_metadata(python_metadata)
        // Python fills these on every row; a row without them would be
        // refreshed on the re-add, which is not what is under test.
        .original_extension(processed.original_extension.clone())
        .original_mime_type(processed.original_mime_type.clone())
        .loader_engine(processed.loader_engine.clone())
        .raw_content_hash(processed.raw_content_hash.clone())
        .data_size(processed.data_size)
        // Rows are dataset-scoped: the row Python wrote belongs to the
        // dataset the re-add targets, whose id is derived from its name.
        .dataset_id(generate_dataset_id("python_row_ds", owner_id, None))
        .build();
        cognee_database::IngestDb::create_data(&db, row)
            .await
            .unwrap();

        processed.node_set = Some(vec!["a".into(), "b".into()]);
        let data = persist_data(&processed, &storage, &db, "python_row_ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(data.node_set.as_deref(), Some(python_column));
        assert_eq!(data.external_metadata.as_deref(), Some(python_metadata));

        let stored = cognee_database::IngestDb::get_data(&db, processed.data_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.node_set.as_deref(),
            Some(python_column),
            "the Python spelling is kept byte for byte"
        );
        assert_eq!(stored.external_metadata.as_deref(), Some(python_metadata));
        assert_eq!(stored.updated_at, None, "the row was not rewritten");

        // A different set is still a refresh.
        processed.node_set = Some(vec!["c".into()]);
        let data = persist_data(&processed, &storage, &db, "python_row_ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(data.node_set.as_deref(), Some(r#"["c"]"#));
        assert_eq!(
            metadata_json(&data),
            serde_json::json!({"source": "crm", "node_set": ["c"]})
        );
        assert!(data.updated_at.is_some());
    }

    /// An `IngestDb` that, after every `get_data`, writes the columns other
    /// writers own — the way a concurrent cognify (token count, completion
    /// marker) or search (last access) lands between the pipeline's read of
    /// the row and its refresh.
    struct WritesBetweenReadAndRefresh {
        inner: Arc<cognee_database::DatabaseConnection>,
        dataset_id: Uuid,
        hook: AfterRead,
    }

    /// What [`WritesBetweenReadAndRefresh`] does between the pipeline's read
    /// of the row and its refresh.
    enum AfterRead {
        /// Write `token_count` and the cognify completion marker.
        WriteOtherColumns,
        /// After a pinned add's read of its row (`get_data`), write
        /// `token_count`, `last_accessed` and both completion markers (the
        /// cognify one and early indexing's), as a cognify and a search
        /// running beside the add would.
        WriteOtherColumnsOnPinnedRead,
        /// Delete the row right after the pipeline's dedup lookup read it.
        DeleteRow,
        /// Delete the row right after a pinned add's read of it (`get_data`).
        DeleteRowOnPinnedRead,
        /// After a pinned add's read of its row (`get_data`), run a whole
        /// unpinned add of the same content to completion — the add that
        /// dedups to the same row under another lock key — once.
        PlainAddOnPinnedRead(Box<RacingAdd>),
        /// After an unpinned add's dedup lookup, run a whole pinned add of
        /// the row it found to completion, once.
        PinnedAddOnDedupRead(Box<RacingAdd>),
        /// Track how many calls are between their read and their refresh at
        /// once, yielding after the read so an unserialized second call would
        /// get its own read in first.
        CountOverlap {
            in_flight: Arc<std::sync::atomic::AtomicUsize>,
            max_in_flight: Arc<std::sync::atomic::AtomicUsize>,
        },
    }

    #[async_trait::async_trait]
    impl IngestDb for WritesBetweenReadAndRefresh {
        async fn get_dataset(
            &self,
            id: Uuid,
        ) -> Result<Option<cognee_models::Dataset>, cognee_database::DatabaseError> {
            IngestDb::get_dataset(&*self.inner, id).await
        }
        async fn create_dataset(
            &self,
            dataset: cognee_models::Dataset,
        ) -> Result<cognee_models::Dataset, cognee_database::DatabaseError> {
            IngestDb::create_dataset(&*self.inner, dataset).await
        }
        async fn list_datasets_by_owner(
            &self,
            owner_id: Uuid,
        ) -> Result<Vec<cognee_models::Dataset>, cognee_database::DatabaseError> {
            IngestDb::list_datasets_by_owner(&*self.inner, owner_id).await
        }
        /// A pinned add's read of its row.
        async fn get_data(&self, id: Uuid) -> Result<Option<Data>, cognee_database::DatabaseError> {
            let snapshot = IngestDb::get_data(&*self.inner, id).await?;
            if snapshot.is_some() && matches!(self.hook, AfterRead::WriteOtherColumnsOnPinnedRead) {
                ops::data::update_data_token_count(&self.inner, id, 42).await?;
                ops::data::mark_cognify_pipeline_status_complete(&self.inner, id, self.dataset_id)
                    .await?;
                ops::data::mark_pipeline_status_complete(
                    &self.inner,
                    id,
                    self.dataset_id,
                    "indexing_pipeline",
                )
                .await?;
                ops::data::update_last_accessed(&self.inner, &[id], pinned_read_access()).await?;
            }
            if snapshot.is_some()
                && let AfterRead::PlainAddOnPinnedRead(racing) = &self.hook
            {
                racing.run_once(&self.inner).await?;
            }
            if snapshot.is_some() && matches!(self.hook, AfterRead::DeleteRowOnPinnedRead) {
                ops::data::delete_data(&self.inner, id).await?;
            }
            Ok(snapshot)
        }
        async fn count_data_location_references(
            &self,
            location: &str,
        ) -> Result<usize, cognee_database::DatabaseError> {
            IngestDb::count_data_location_references(&*self.inner, location).await
        }
        /// The pipeline's read of an existing row is its dedup lookup.
        async fn find_data_in_dataset(
            &self,
            dataset_id: Uuid,
            content_hash: &str,
            owner_id: Uuid,
            tenant_id: Option<Uuid>,
        ) -> Result<Option<Data>, cognee_database::DatabaseError> {
            use std::sync::atomic::Ordering;
            let snapshot = IngestDb::find_data_in_dataset(
                &*self.inner,
                dataset_id,
                content_hash,
                owner_id,
                tenant_id,
            )
            .await?;
            if let Some(row) = &snapshot {
                let id = row.id;
                match &self.hook {
                    AfterRead::WriteOtherColumns => {
                        ops::data::update_data_token_count(&self.inner, id, 42).await?;
                        ops::data::mark_cognify_pipeline_status_complete(
                            &self.inner,
                            id,
                            self.dataset_id,
                        )
                        .await?;
                    }
                    AfterRead::DeleteRow => {
                        ops::data::delete_data(&self.inner, id).await?;
                    }
                    // Writes on the pinned path's read (`get_data`) instead.
                    AfterRead::WriteOtherColumnsOnPinnedRead
                    | AfterRead::PlainAddOnPinnedRead(_)
                    | AfterRead::DeleteRowOnPinnedRead => {}
                    AfterRead::PinnedAddOnDedupRead(racing) => {
                        racing.run_once(&self.inner).await?;
                    }
                    AfterRead::CountOverlap {
                        in_flight,
                        max_in_flight,
                    } => {
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(now, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                }
            }
            Ok(snapshot)
        }
        async fn resolve_data_id(
            &self,
            dataset_id: Uuid,
            data_id: Uuid,
        ) -> Result<Option<Uuid>, cognee_database::DatabaseError> {
            IngestDb::resolve_data_id(&*self.inner, dataset_id, data_id).await
        }
        async fn create_data(&self, d: Data) -> Result<Data, cognee_database::DatabaseError> {
            IngestDb::create_data(&*self.inner, d).await
        }
        async fn refresh_data_row(
            &self,
            data_id: Uuid,
            expected: &DataRowSnapshot,
            refresh: &cognee_database::ops::data::DataRowRefresh,
        ) -> Result<RowRefresh, cognee_database::DatabaseError> {
            let written =
                IngestDb::refresh_data_row(&*self.inner, data_id, expected, refresh).await;
            if let AfterRead::CountOverlap { in_flight, .. } = &self.hook {
                in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            written
        }
        async fn refresh_pinned_data_row(
            &self,
            row: &Data,
            expected: &DataRowSnapshot,
            clear_pipeline_status: bool,
        ) -> Result<RowRefresh, cognee_database::DatabaseError> {
            IngestDb::refresh_pinned_data_row(&*self.inner, row, expected, clear_pipeline_status)
                .await
        }
        async fn update_data_node_set(
            &self,
            data_id: Uuid,
            node_set: Option<&str>,
            external_metadata: Option<&str>,
        ) -> Result<chrono::DateTime<chrono::Utc>, cognee_database::DatabaseError> {
            let written =
                IngestDb::update_data_node_set(&*self.inner, data_id, node_set, external_metadata)
                    .await;
            if let AfterRead::CountOverlap { in_flight, .. } = &self.hook {
                in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            written
        }
        async fn attach_data_to_dataset(
            &self,
            dataset_id: Uuid,
            data_id: Uuid,
        ) -> Result<(), cognee_database::DatabaseError> {
            IngestDb::attach_data_to_dataset(&*self.inner, dataset_id, data_id).await
        }
        async fn update_last_accessed(
            &self,
            data_ids: &[Uuid],
            timestamp: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), cognee_database::DatabaseError> {
            IngestDb::update_last_accessed(&*self.inner, data_ids, timestamp).await
        }
        async fn get_latest_pipeline_status(
            &self,
            pipeline_name: &str,
            dataset_id: Uuid,
        ) -> Result<Option<cognee_database::PipelineRunStatus>, cognee_database::DatabaseError>
        {
            IngestDb::get_latest_pipeline_status(&*self.inner, pipeline_name, dataset_id).await
        }
    }

    /// The re-add refresh writes `node_set` and `external_metadata` only. A
    /// full-row write of the snapshot read earlier used to roll back whatever
    /// another writer put on the row in between.
    #[tokio::test]
    async fn re_add_refresh_keeps_columns_written_after_its_read() {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let mut processed = process_input(
            &DataInput::Text("Raced row".into()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        let first = persist_data(&processed, &storage, &*db, "raced_ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(first.token_count, -1);
        assert_eq!(first.pipeline_status, None);
        let dataset_id = generate_dataset_id("raced_ds", owner_id, None);

        let racing = WritesBetweenReadAndRefresh {
            inner: db.clone(),
            dataset_id,
            hook: AfterRead::WriteOtherColumns,
        };
        processed.node_set = Some(vec!["alpha".into()]);
        let refreshed = persist_data(&processed, &storage, &racing, "raced_ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(refreshed.node_set.as_deref(), Some(r#"["alpha"]"#));

        let stored = cognee_database::IngestDb::get_data(&*db, processed.data_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.node_set.as_deref(), Some(r#"["alpha"]"#));
        assert_eq!(
            metadata_json(&stored),
            serde_json::json!({"node_set": ["alpha"]})
        );
        assert_eq!(
            stored.token_count, 42,
            "a token count written after the read survives the refresh"
        );
        let status: serde_json::Value =
            serde_json::from_str(stored.pipeline_status.as_deref().expect("marker kept")).unwrap();
        assert_eq!(
            status["cognify_pipeline"][ops::data::pipeline_status_dataset_key(dataset_id)],
            serde_json::json!(ops::data::DATA_ITEM_PROCESSING_COMPLETED),
            "the cognify completion marker written after the read survives — and is \
             deliberately not cleared by a node-set change (Python parity; `update()` \
             is the re-tag path)"
        );
        // The returned row is the read snapshot patched with exactly what the
        // refresh wrote — no read-back. The refreshed columns and the
        // `updated_at` stamp equal the stored ones; columns other writers own
        // are as of the read (the row is not re-selected after every refresh).
        assert_eq!(refreshed.node_set, stored.node_set);
        assert_eq!(refreshed.external_metadata, stored.external_metadata);
        assert!(refreshed.updated_at.is_some());
        assert_eq!(refreshed.updated_at, stored.updated_at);
        assert_eq!(refreshed.token_count, -1, "as of the read");
    }

    /// A whole add run by an [`AfterRead`] hook between another add's read of
    /// a row and its refresh, at most once.
    struct RacingAdd {
        processed: ProcessedInput,
        storage: Arc<dyn StorageTrait>,
        dataset_name: &'static str,
        owner_id: Uuid,
        /// The dataset to add into by id (another owner's), if not by name.
        target_dataset_id: Option<Uuid>,
        fired: std::sync::atomic::AtomicBool,
        /// The row the add returned.
        returned: std::sync::Mutex<Option<Data>>,
    }

    impl RacingAdd {
        fn new(
            processed: ProcessedInput,
            storage: Arc<dyn StorageTrait>,
            dataset_name: &'static str,
            owner_id: Uuid,
            target_dataset_id: Option<Uuid>,
        ) -> Box<Self> {
            Box::new(Self {
                processed,
                storage,
                dataset_name,
                owner_id,
                target_dataset_id,
                fired: std::sync::atomic::AtomicBool::new(false),
                returned: std::sync::Mutex::new(None),
            })
        }

        async fn run_once(
            &self,
            db: &cognee_database::DatabaseConnection,
        ) -> Result<(), cognee_database::DatabaseError> {
            if self.fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            let saved = persist_data_with_acl(
                &self.processed,
                &*self.storage,
                db,
                self.dataset_name,
                self.owner_id,
                None,
                None,
                self.target_dataset_id,
            )
            .await
            .map_err(|e| cognee_database::DatabaseError::QueryError(e.to_string()))?;
            // lock poison is unrecoverable
            *self.returned.lock().unwrap() = Some(saved);
            Ok(())
        }

        fn returned(&self) -> Data {
            // lock poison is unrecoverable
            self.returned
                .lock()
                .unwrap()
                .clone()
                .expect("the racing add ran")
        }
    }

    async fn processed_text(
        storage: &dyn StorageTrait,
        owner_id: Uuid,
        text: &str,
        pinned_id: Option<Uuid>,
        node_set: Option<&[&str]>,
        label: Option<&str>,
    ) -> ProcessedInput {
        let mut processed = process_input(
            &DataInput::Text(text.into()),
            storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        processed.pinned_id = pinned_id;
        processed.node_set = node_set.map(|names| names.iter().map(|n| n.to_string()).collect());
        processed.label = label.map(str::to_string);
        processed
    }

    /// Content-addressed storage in a fresh directory, so a re-add of the
    /// same content stores it at the same location — the interleaving tests
    /// must go stale on the column the racing add really changed, not on a
    /// location a mock minted anew.
    fn local_storage(dir: &tempfile::TempDir) -> Arc<cognee_storage::LocalStorage> {
        Arc::new(cognee_storage::LocalStorage::new(dir.path().to_path_buf()))
    }

    /// A first add of `text` by `owner_id` into `dataset`.
    async fn first_add(
        db: &cognee_database::DatabaseConnection,
        storage: &dyn StorageTrait,
        owner_id: Uuid,
        dataset: &str,
        text: &str,
    ) -> Data {
        let processed = processed_text(storage, owner_id, text, None, None, None).await;
        persist_data(&processed, storage, db, dataset, owner_id, None)
            .await
            .unwrap()
    }

    /// A pinned re-add and an unpinned add of the same content take different
    /// in-process locks (the pin, the content), so they overlap. Here the
    /// unpinned add tags the row `x` between the pinned add's read and its
    /// refresh; the pinned add passes no node set (keep the stored one). Its
    /// refresh used to write the node set and metadata it merged from its
    /// read, dropping `x` though the unpinned add had returned it as stored.
    #[tokio::test]
    async fn a_pinned_refresh_keeps_a_node_set_a_concurrent_add_wrote() {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let storage = local_storage(&dir);
        let owner_id = Uuid::new_v4();
        let first = first_add(&db, &*storage, owner_id, "race_ds", "content").await;
        let dataset_id = generate_dataset_id("race_ds", owner_id, None);

        let plain = processed_text(&*storage, owner_id, "content", None, Some(&["x"]), None).await;
        let racing = WritesBetweenReadAndRefresh {
            inner: db.clone(),
            dataset_id,
            hook: AfterRead::PlainAddOnPinnedRead(RacingAdd::new(
                plain,
                storage.clone(),
                "race_ds",
                owner_id,
                None,
            )),
        };
        let pinned = processed_text(
            &*storage,
            owner_id,
            "content",
            Some(first.id),
            None,
            Some("relabelled"),
        )
        .await;
        let refreshed = persist_data(&pinned, &*storage, &racing, "race_ds", owner_id, None)
            .await
            .unwrap();
        let AfterRead::PlainAddOnPinnedRead(plain_add) = &racing.hook else {
            unreachable!()
        };
        let tagged = plain_add.returned();
        assert_eq!(
            tagged.node_set.as_deref(),
            Some(r#"["x"]"#),
            "the unpinned add reported its tag as stored"
        );
        assert_eq!(
            tagged.raw_data_location, first.raw_data_location,
            "the same location: only the tag changed under the pinned add"
        );

        let stored = IngestDb::get_data(&*db, first.id).await.unwrap().unwrap();
        assert_eq!(
            stored.label.as_deref(),
            Some("relabelled"),
            "the pinned refresh landed"
        );
        assert_eq!(
            stored.node_set.as_deref(),
            Some(r#"["x"]"#),
            "the tag the unpinned add wrote after the pinned read survives"
        );
        assert_eq!(metadata_json(&stored)["node_set"], serde_json::json!(["x"]));
        assert_eq!(
            refreshed.node_set, stored.node_set,
            "and is what the pinned add returned"
        );
        assert_eq!(refreshed.external_metadata, stored.external_metadata);
        assert_eq!(refreshed.updated_at, stored.updated_at);
    }

    /// The other order: a pinned re-add tags the row `p` between an unpinned
    /// re-add's dedup lookup and its refresh. The unpinned add passes no node
    /// set, and used to write back the one it read.
    #[tokio::test]
    async fn a_dedup_refresh_keeps_a_node_set_a_concurrent_pinned_add_wrote() {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let storage = local_storage(&dir);
        let owner_id = Uuid::new_v4();
        let first = first_add(&db, &*storage, owner_id, "race_ds", "content").await;
        let dataset_id = generate_dataset_id("race_ds", owner_id, None);

        let pinned = processed_text(
            &*storage,
            owner_id,
            "content",
            Some(first.id),
            Some(&["p"]),
            None,
        )
        .await;
        let racing = WritesBetweenReadAndRefresh {
            inner: db.clone(),
            dataset_id,
            hook: AfterRead::PinnedAddOnDedupRead(RacingAdd::new(
                pinned,
                storage.clone(),
                "race_ds",
                owner_id,
                None,
            )),
        };
        let plain = processed_text(&*storage, owner_id, "content", None, None, Some("plain")).await;
        let refreshed = persist_data(&plain, &*storage, &racing, "race_ds", owner_id, None)
            .await
            .unwrap();
        assert_eq!(refreshed.id, first.id);
        let AfterRead::PinnedAddOnDedupRead(pinned_add) = &racing.hook else {
            unreachable!()
        };
        assert_eq!(
            pinned_add.returned().raw_data_location,
            first.raw_data_location,
            "the same location: only the tag changed under the unpinned add"
        );

        let stored = IngestDb::get_data(&*db, first.id).await.unwrap().unwrap();
        assert_eq!(
            stored.label.as_deref(),
            Some("plain"),
            "the dedup refresh landed"
        );
        assert_eq!(
            stored.node_set.as_deref(),
            Some(r#"["p"]"#),
            "the tag the pinned add wrote after the dedup lookup survives"
        );
        assert_eq!(metadata_json(&stored)["node_set"], serde_json::json!(["p"]));
        assert_eq!(refreshed.node_set, stored.node_set);
        assert_eq!(refreshed.updated_at, stored.updated_at);
    }

    /// A pinned re-add replaces the row's content between an unpinned add's
    /// dedup lookup (which found the row by its old content) and its refresh.
    /// The refresh used to write the old content's locations onto the row,
    /// which now holds the new content's hash. Now the unpinned add finds the
    /// row changed, looks its content up again and, as the row no longer holds
    /// it, adds a row of its own — whose file is still there: the pinned add's
    /// release of the old file skips it while this add's claim on it is held.
    #[tokio::test]
    async fn a_dedup_refresh_does_not_land_on_content_a_pinned_add_replaced() {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let storage = local_storage(&dir);
        let owner_id = Uuid::new_v4();
        let first = first_add(&db, &*storage, owner_id, "race_ds", "content").await;
        let dataset_id = generate_dataset_id("race_ds", owner_id, None);

        let replacing =
            processed_text(&*storage, owner_id, "changed", Some(first.id), None, None).await;
        let racing = WritesBetweenReadAndRefresh {
            inner: db.clone(),
            dataset_id,
            hook: AfterRead::PinnedAddOnDedupRead(RacingAdd::new(
                replacing,
                storage.clone(),
                "race_ds",
                owner_id,
                None,
            )),
        };
        let plain = processed_text(&*storage, owner_id, "content", None, None, Some("plain")).await;
        let added = persist_data(&plain, &*storage, &racing, "race_ds", owner_id, None)
            .await
            .unwrap();
        let AfterRead::PinnedAddOnDedupRead(pinned_add) = &racing.hook else {
            unreachable!()
        };
        let replaced = pinned_add.returned();

        let pinned_row = IngestDb::get_data(&*db, first.id).await.unwrap().unwrap();
        assert_eq!(pinned_row.content_hash, replaced.content_hash);
        assert_eq!(
            pinned_row.raw_data_location, replaced.raw_data_location,
            "the replaced row keeps the new content's file"
        );
        assert_eq!(
            pinned_row.label, None,
            "and the unpinned add did not refresh it"
        );
        assert_ne!(added.id, first.id, "the unpinned add got a row of its own");
        assert_eq!(added.content_hash, plain.content_hash);
        let own = IngestDb::get_data(&*db, added.id).await.unwrap().unwrap();
        assert_eq!(own.raw_data_location, plain.raw_data_uri);
        assert_eq!(own.label.as_deref(), Some("plain"));
        let own_file = uri_to_storage_location(storage.base_path(), &own.raw_data_location);
        assert!(
            storage.exists(&own_file).await.unwrap(),
            "the new row's file survived the pinned add's release of the old content"
        );
    }

    /// Another user's pinned re-add of the same content moves the row out of
    /// an unpinned add's dedup scope (owner and tenant) between its lookup and
    /// its refresh, leaving every other guarded column byte for byte as it
    /// was. The refresh used to land on the other user's row and report it as
    /// the caller's; now it goes stale, the lookup misses, and the caller gets
    /// a row of its own (Python: two users, two rows).
    #[tokio::test]
    async fn a_dedup_refresh_does_not_land_on_a_row_another_owner_took() {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let storage = local_storage(&dir);
        let (owner, other) = (Uuid::new_v4(), Uuid::new_v4());
        let first = first_add(&db, &*storage, owner, "race_ds", "content").await;
        let dataset_id = generate_dataset_id("race_ds", owner, None);
        // A pinned re-add by the owner first, so the metadata text is the one
        // the other owner's pinned refresh writes back unchanged.
        let settle = processed_text(&*storage, owner, "content", Some(first.id), None, None).await;
        persist_data(&settle, &*storage, &*db, "race_ds", owner, None)
            .await
            .unwrap();
        let settled = IngestDb::get_data(&*db, first.id).await.unwrap().unwrap();

        let taking = processed_text(&*storage, other, "content", Some(first.id), None, None).await;
        let racing = WritesBetweenReadAndRefresh {
            inner: db.clone(),
            dataset_id,
            hook: AfterRead::PinnedAddOnDedupRead(RacingAdd::new(
                taking,
                storage.clone(),
                "race_ds",
                other,
                Some(dataset_id),
            )),
        };
        let plain = processed_text(&*storage, owner, "content", None, None, Some("plain")).await;
        let added = persist_data(&plain, &*storage, &racing, "race_ds", owner, None)
            .await
            .unwrap();

        let taken = IngestDb::get_data(&*db, first.id).await.unwrap().unwrap();
        assert_eq!(
            taken.owner_id, other,
            "the other owner's pinned refresh landed"
        );
        assert_eq!(
            DataRowSnapshot {
                owner_id: owner,
                ..DataRowSnapshot::from(&taken)
            },
            DataRowSnapshot::from(&settled),
            "only the owner moved"
        );
        assert_eq!(
            taken.label, None,
            "the caller did not refresh the other owner's row"
        );
        assert_ne!(added.id, first.id, "the caller got a row of its own");
        assert_eq!(added.owner_id, owner);
        let found =
            IngestDb::find_data_in_dataset(&*db, dataset_id, &plain.content_hash, owner, None)
                .await
                .unwrap()
                .expect("the caller's content is stored under the caller");
        assert_eq!(found.id, added.id);
        assert_eq!(found.label.as_deref(), Some("plain"));
    }

    /// The access time [`AfterRead::WriteOtherColumnsOnPinnedRead`] writes.
    fn pinned_read_access() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("valid timestamp")
    }

    /// A pinned re-add refreshes its row with a targeted write. It used to
    /// write the whole row from the snapshot it read, so a completion marker,
    /// token count or last access a concurrent cognify or search wrote in
    /// between was rolled back — and a document that finished cognify while
    /// it was re-added with unchanged content was cognified again. Changed
    /// content still clears the markers (a reset), and nothing else.
    #[tokio::test]
    async fn a_pinned_refresh_keeps_columns_written_after_its_read() {
        for content_changed in [false, true] {
            let db = Arc::new(connect("sqlite::memory:").await.unwrap());
            initialize(&db).await.unwrap();
            let storage = MockStorage::new();
            let owner_id = Uuid::new_v4();
            let first = persist_text(&db, &storage, owner_id, "pinned_ds", "content", None)
                .await
                .unwrap();
            let dataset_id = generate_dataset_id("pinned_ds", owner_id, None);

            let racing = WritesBetweenReadAndRefresh {
                inner: db.clone(),
                dataset_id,
                hook: AfterRead::WriteOtherColumnsOnPinnedRead,
            };
            let text = if content_changed {
                "changed"
            } else {
                "content"
            };
            let mut processed = process_input(
                &DataInput::Text(text.into()),
                &storage,
                HashAlgorithm::Md5,
                owner_id,
                None,
            )
            .await
            .unwrap();
            processed.pinned_id = Some(first.id);
            let refreshed =
                persist_data(&processed, &storage, &racing, "pinned_ds", owner_id, None)
                    .await
                    .unwrap();
            assert_eq!(refreshed.id, first.id);

            let stored = IngestDb::get_data(&*db, first.id).await.unwrap().unwrap();
            assert_eq!(
                stored.content_hash, processed.content_hash,
                "the refresh landed"
            );
            assert_eq!(
                stored.token_count, 42,
                "content_changed={content_changed}: a token count written after the read survives"
            );
            assert_eq!(
                stored.last_accessed,
                Some(pinned_read_access()),
                "content_changed={content_changed}: and so does a last access"
            );
            assert_eq!(stored.created_at, first.created_at, "the identity stays");
            assert_eq!(
                refreshed.updated_at, stored.updated_at,
                "the stamp returned is the stored one"
            );
            if content_changed {
                assert_eq!(
                    stored.pipeline_status, None,
                    "changed content clears the markers"
                );
            } else {
                let status: serde_json::Value =
                    serde_json::from_str(stored.pipeline_status.as_deref().expect("markers kept"))
                        .unwrap();
                let key = ops::data::pipeline_status_dataset_key(dataset_id);
                assert_eq!(
                    status,
                    serde_json::json!({
                        "cognify_pipeline": { key.clone(): ops::data::DATA_ITEM_PROCESSING_COMPLETED },
                        "indexing_pipeline": { key: ops::data::DATA_ITEM_PROCESSING_COMPLETED },
                    }),
                    "both markers written after the read survive a refresh of unchanged content"
                );
            }
        }
    }

    /// A row deleted between the pipeline's dedup lookup and its refresh.
    /// Review finding #306 once reported it from the stale snapshot as a
    /// success; it then failed the add with `NotFound`. Python's merge
    /// re-inserts the row instead, and so does this: the lookup runs again,
    /// misses, and the content gets a new row — from the item, with no
    /// completion marker carried over from the deleted one.
    #[tokio::test]
    async fn re_add_refresh_of_a_row_deleted_after_the_read_adds_it_again() {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let dataset_id = generate_dataset_id("vanish_ds", owner_id, None);

        let mut processed = process_input(
            &DataInput::Text("Vanishing row".into()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        let first = persist_data(&processed, &storage, &*db, "vanish_ds", owner_id, None)
            .await
            .unwrap();
        ops::data::mark_cognify_pipeline_status_complete(&db, first.id, dataset_id)
            .await
            .unwrap();

        let racing = WritesBetweenReadAndRefresh {
            inner: db.clone(),
            dataset_id,
            hook: AfterRead::DeleteRow,
        };
        processed.node_set = Some(vec!["alpha".into()]);
        let added = persist_data(&processed, &storage, &racing, "vanish_ds", owner_id, None)
            .await
            .expect("a vanished row is added again");
        let stored = IngestDb::get_data(&*db, added.id)
            .await
            .unwrap()
            .expect("the returned row is stored");
        assert_eq!(stored.node_set.as_deref(), Some(r#"["alpha"]"#));
        assert_eq!(stored.dataset_id, Some(dataset_id));
        assert_eq!(stored.pipeline_status, None, "no marker carried over");
    }

    /// The pinned twin: a pinned row deleted between the pinned add's read and
    /// its refresh is created again under the pinned id, from the item.
    #[tokio::test]
    async fn pinned_refresh_of_a_row_deleted_after_the_read_adds_it_again() {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();
        let dataset_id = generate_dataset_id("vanish_ds", owner_id, None);
        let first = persist_text(&db, &storage, owner_id, "vanish_ds", "content", None)
            .await
            .unwrap();
        ops::data::mark_cognify_pipeline_status_complete(&db, first.id, dataset_id)
            .await
            .unwrap();

        let racing = WritesBetweenReadAndRefresh {
            inner: db.clone(),
            dataset_id,
            hook: AfterRead::DeleteRowOnPinnedRead,
        };
        let pinned = processed_text(
            &storage,
            owner_id,
            "content",
            Some(first.id),
            Some(&["alpha"]),
            None,
        )
        .await;
        let added = persist_data(&pinned, &storage, &racing, "vanish_ds", owner_id, None)
            .await
            .expect("a vanished pinned row is added again");
        assert_eq!(added.id, first.id, "under the pinned id");
        let stored = IngestDb::get_data(&*db, first.id)
            .await
            .unwrap()
            .expect("the returned row is stored");
        assert_eq!(stored.node_set.as_deref(), Some(r#"["alpha"]"#));
        assert_eq!(stored.dataset_id, Some(dataset_id));
        assert_eq!(stored.pipeline_status, None, "no marker carried over");
    }

    /// Review finding (#306): two concurrent re-adds of the same content used
    /// to interleave read-read-write-write, each merging its node set into the
    /// same stale metadata. The read-modify-write is now serialized per
    /// `data_id`, so no two calls are ever between their read and their write
    /// at once, and the stored row is the last writer's — column and metadata
    /// key agreeing.
    #[tokio::test]
    async fn concurrent_re_adds_of_one_row_are_serialized() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let storage = MockStorage::new();
        let owner_id = Uuid::new_v4();

        let processed = process_input(
            &DataInput::Text("Contended row".into()),
            &storage,
            HashAlgorithm::Md5,
            owner_id,
            None,
        )
        .await
        .unwrap();
        persist_data(&processed, &storage, &*db, "contended_ds", owner_id, None)
            .await
            .unwrap();

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let racing = WritesBetweenReadAndRefresh {
            inner: db.clone(),
            dataset_id: generate_dataset_id("contended_ds", owner_id, None),
            hook: AfterRead::CountOverlap {
                in_flight: Arc::clone(&in_flight),
                max_in_flight: Arc::clone(&max_in_flight),
            },
        };
        let mut with_a = processed.clone();
        with_a.node_set = Some(vec!["a".into()]);
        let mut with_b = processed.clone();
        with_b.node_set = Some(vec!["b".into()]);

        let (a, b) = tokio::join!(
            persist_data(&with_a, &storage, &racing, "contended_ds", owner_id, None),
            persist_data(&with_b, &storage, &racing, "contended_ds", owner_id, None),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            1,
            "the two re-adds' read-modify-writes must not overlap"
        );
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);

        // The later writer's row is the stored one, column and key agreeing.
        let stored = cognee_database::IngestDb::get_data(&*db, processed.data_id)
            .await
            .unwrap()
            .unwrap();
        let last = if a.updated_at >= b.updated_at { &a } else { &b };
        assert_eq!(stored.node_set, last.node_set);
        assert_eq!(stored.external_metadata, last.external_metadata);
        let column: serde_json::Value =
            serde_json::from_str(stored.node_set.as_deref().unwrap()).unwrap();
        assert_eq!(metadata_json(&stored)["node_set"], column);
    }

    // -- stored text of a re-add -----------------------------------------------

    /// A storage whose existence probe fails, as `fs::try_exists` does on a
    /// parent directory it may not read.
    struct ProbeFails(cognee_storage::LocalStorage);

    #[async_trait::async_trait]
    impl StorageTrait for ProbeFails {
        async fn store(
            &self,
            data: &[u8],
            file_name: &str,
        ) -> Result<String, cognee_storage::StorageError> {
            self.0.store(data, file_name).await
        }
        async fn store_stream_dyn(
            &self,
            reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            file_name: &str,
        ) -> Result<String, cognee_storage::StorageError> {
            self.0.store_stream_dyn(reader, file_name).await
        }
        async fn create_writer(
            &self,
            file_name: &str,
        ) -> Result<cognee_storage::StorageWriter, cognee_storage::StorageError> {
            self.0.create_writer(file_name).await
        }
        async fn retrieve(&self, location: &str) -> Result<Vec<u8>, cognee_storage::StorageError> {
            self.0.retrieve(location).await
        }
        async fn exists(&self, _location: &str) -> Result<bool, cognee_storage::StorageError> {
            Err(cognee_storage::StorageError::IoError(
                "Permission denied".to_string(),
            ))
        }
        async fn delete(&self, location: &str) -> Result<(), cognee_storage::StorageError> {
            self.0.delete(location).await
        }
        fn get_full_path(&self, location: &str) -> PathBuf {
            self.0.get_full_path(location)
        }
        fn base_path(&self) -> &str {
            self.0.base_path()
        }
        async fn initialize(&self) -> Result<(), cognee_storage::StorageError> {
            self.0.initialize().await
        }
        async fn remove_all(&self) -> Result<(), cognee_storage::StorageError> {
            self.0.remove_all().await
        }
    }

    /// A re-add reuses the stored transcript with the backend-relative
    /// `storage_location` every other path returns, not the row's `file://`
    /// URI; a failed storage probe extracts again instead of failing the add.
    #[cfg(feature = "audio-loader")]
    #[tokio::test]
    async fn a_reused_transcript_keeps_a_relative_location_and_a_failed_probe_extracts_again() {
        let dir = tempfile::tempdir().unwrap();
        let storage = cognee_storage::LocalStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();
        let db: Arc<dyn IngestDb> = Arc::new({
            let db = connect("sqlite::memory:").await.unwrap();
            initialize(&db).await.unwrap();
            db
        });
        let transcriber = Arc::new(cognee_test_utils::MockTranscriber::new(
            "mock-whisper",
            vec![cognee_llm::TranscriptionOutput {
                text: "Hello from the meeting.".to_string(),
                language: None,
                duration: None,
            }],
        ));
        let mut registry = LoaderRegistry::default_registry();
        registry.register_audio_loader(transcriber.clone());
        let lookup = StoredTextLookup {
            database: Arc::clone(&db),
            dataset_name: "meetings".to_string(),
            target_dataset_id: None,
        };
        let input = DataInput::Binary {
            data: b"RIFF\x24\x00\x00\x00WAVEfmt fake-wav-payload".to_vec(),
            name: "speech.wav".to_string(),
        };
        let owner_id = Uuid::new_v4();
        let process = || {
            process_input_reusing(
                &input,
                &storage,
                &registry,
                HashAlgorithm::Md5,
                owner_id,
                None,
                &[],
                Some(&lookup),
                None,
            )
        };

        let first = process().await.unwrap();
        persist_data(&first, &storage, &*db, "meetings", owner_id, None)
            .await
            .unwrap();
        let again = process().await.unwrap();

        assert_eq!(transcriber.calls(), 1, "the re-add reuses the transcript");
        assert_eq!(again.storage_location, first.storage_location);
        assert!(!again.storage_location.starts_with("file://"));
        assert_eq!(again.raw_data_uri, first.raw_data_uri);
        assert_eq!(again.loader_engine, "audio_loader");

        let probe_fails = ProbeFails(cognee_storage::LocalStorage::new(dir.path().to_path_buf()));
        let stored = reusable_stored_text(
            &lookup,
            &probe_fails,
            &first.content_hash,
            "audio_loader",
            owner_id,
            None,
            &ClaimScope::default(),
        )
        .await
        .expect("a failed probe must not fail the add");
        assert!(stored.is_none(), "a failed probe extracts again");
    }

    /// A reused row's URI goes back to the relative location every other path
    /// returns, and builds the same URI again; one outside the storage
    /// directory is kept as it is.
    #[test]
    fn stored_uri_round_trips_through_its_storage_location() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_str().unwrap();
        let uri = storage_location_to_uri(base, "ab/cd/text_x.txt");

        let location = uri_to_storage_location(base, &uri);
        assert_eq!(Path::new(&location), Path::new("ab/cd/text_x.txt"));
        assert_eq!(storage_location_to_uri(base, &location), uri);

        let other = tempfile::tempdir().unwrap();
        let outside = storage_location_to_uri(other.path().to_str().unwrap(), "text_y.txt");
        assert_eq!(uri_to_storage_location(base, &outside), outside);
        assert_eq!(storage_location_to_uri(base, &outside), outside);
    }
}
