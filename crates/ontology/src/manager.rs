//! Ontology file management (CRUD operations with per-user storage).
//!
//! Provides [`OntologyManager`] for uploading, listing, retrieving, and deleting
//! ontology files, with per-user isolation and a JSON metadata index.
//!
//! Matches the Python `OntologyService` in
//! `cognee/api/v1/ontologies/ontologies.py`, file for file, so a data root
//! one SDK wrote can be read by the other.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use blake2::Blake2s;
use blake2::digest::Digest;
use blake2::digest::consts::U16;
use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{OntologyError, OntologyResult};
use crate::loader::{OntologySource, RdfFormat, normalize_content_type};

/// Longest accepted ontology key, in characters.
const MAX_KEY_LEN: usize = 128;

/// The ontology key as Python stores it, or an error when the key does not
/// match `^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$` after trimming (Python's
/// `_validate_ontology_key`).
pub fn validate_ontology_key(key: &str) -> OntologyResult<&str> {
    let key = key.trim();
    let mut chars = key.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if first_ok && rest_ok && key.len() <= MAX_KEY_LEN {
        Ok(key)
    } else {
        Err(OntologyError::InvalidKey("Invalid ontology key".into()))
    }
}

/// The name an ontology is stored under: the 16-byte BLAKE2s digest of the
/// validated key, in hex, plus `.owl` — whatever the upload's syntax (Python's
/// `_get_ontology_path`).
pub fn stored_file_name(ontology_key: &str) -> OntologyResult<String> {
    let key = validate_ontology_key(ontology_key)?;
    let digest = Blake2s::<U16>::digest(key.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{hex}.owl"))
}

/// Client-facing text for a rejected upload format, built only from the
/// accepted lists (Python's `unsupported_ontology_format_message`).
pub fn unsupported_ontology_format_message() -> String {
    format!(
        "Unsupported ontology format. Accepted file extensions: {}. \
         Accepted content types (for filenames without a known extension): {}.",
        RdfFormat::supported_extensions().join(", "),
        RdfFormat::supported_content_types().join(", ")
    )
}

/// Metadata for a single uploaded ontology file.
///
/// Matches Python's `OntologyMetadata` dataclass, plus the `content_type` and
/// `format` Python records in its index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OntologyMetadata {
    /// User-defined key identifying this ontology.
    pub ontology_key: String,
    /// Original filename (base name) as provided at upload time.
    pub filename: String,
    /// Size of the file in bytes.
    pub size_bytes: u64,
    /// Timestamp when the file was uploaded (UTC).
    pub uploaded_at: DateTime<Utc>,
    /// Optional human-readable description.
    pub description: Option<String>,
    /// The upload's MIME type, normalized; `None` when it had none.
    pub content_type: Option<String>,
    /// The RDF format detected at upload (an rdflib parser name such as
    /// `xml` or `turtle`); `None` for an index entry that predates it.
    pub format: Option<String>,
}

/// One entry of `metadata.json`, as Python writes it: keyed by ontology key,
/// so the key itself is not a field. Fields this version does not know are
/// kept, so rewriting the index never drops what the other SDK recorded.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct IndexEntry {
    filename: String,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    format: Option<String>,
    size_bytes: u64,
    #[serde(with = "python_isoformat")]
    uploaded_at: DateTime<Utc>,
    #[serde(default)]
    description: Option<String>,
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

impl IndexEntry {
    fn to_metadata(&self, ontology_key: &str) -> OntologyMetadata {
        OntologyMetadata {
            ontology_key: ontology_key.to_string(),
            filename: self.filename.clone(),
            size_bytes: self.size_bytes,
            uploaded_at: self.uploaded_at,
            description: self.description.clone(),
            content_type: self.content_type.clone(),
            format: self.format.clone(),
        }
    }
}

type Index = BTreeMap<String, IndexEntry>;

/// `datetime.isoformat()` of an aware UTC datetime: `+00:00`, microseconds
/// only when there are some. Reading takes any RFC 3339 timestamp.
mod python_isoformat {
    use chrono::{DateTime, SecondsFormat, Timelike, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &DateTime<Utc>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format(value))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DateTime<Utc>, D::Error> {
        let raw = String::deserialize(deserializer)?;
        DateTime::parse_from_rfc3339(&raw)
            .map(|parsed| parsed.with_timezone(&Utc))
            .map_err(serde::de::Error::custom)
    }

    pub(super) fn format(value: &DateTime<Utc>) -> String {
        let micros_only = value
            .with_nanosecond(value.nanosecond() / 1_000 * 1_000)
            .unwrap_or(*value);
        let precision = if micros_only.nanosecond() == 0 {
            SecondsFormat::Secs
        } else {
            SecondsFormat::Micros
        };
        micros_only.to_rfc3339_opts(precision, false)
    }
}

/// What one upload carries.
#[derive(Debug, Clone)]
pub struct OntologyUpload {
    /// The key the ontology is stored and referenced under.
    pub ontology_key: String,
    /// The uploaded file's name; only its base name is kept.
    pub filename: String,
    /// The upload's MIME type, when the client sent one.
    pub content_type: Option<String>,
    /// The file's bytes.
    pub content: Vec<u8>,
    /// Optional human-readable description.
    pub description: Option<String>,
}

/// A stored ontology with what is needed to parse it: Python's
/// `OntologyFile`.
#[derive(Debug, Clone)]
pub struct StoredOntology {
    /// The stored bytes.
    pub content: Vec<u8>,
    /// The original filename (base name).
    pub filename: String,
    /// The upload's MIME type, when it had one.
    pub content_type: Option<String>,
    /// The format detected at upload, when recorded.
    pub format: Option<RdfFormat>,
}

impl StoredOntology {
    /// A loader source trying the stored format first, then the filename,
    /// content type and fallback chain.
    pub fn into_source(self) -> OntologySource {
        let mut source = OntologySource::new(Box::new(std::io::Cursor::new(self.content)))
            .with_filename(self.filename);
        if let Some(content_type) = self.content_type {
            source = source.with_content_type(content_type);
        }
        if let Some(format) = self.format {
            source = source.with_format(format);
        }
        source
    }
}

/// File management layer for per-user ontology CRUD operations.
///
/// Storage layout, the same as Python's `OntologyService` under its data root:
/// ```text
/// <root>/<user_id>/
///   metadata.json                          # { "key1": { ... }, "key2": { ... } }
///   <blake2s-128 hex of "key1">.owl        # whatever the upload's syntax
/// ```
pub struct OntologyManager {
    root: PathBuf,
}

impl OntologyManager {
    /// Create a manager storing ontologies under `root/<user_id>/`. Pass the
    /// data root to share uploads with a Python server on the same root.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Directory for a specific user's ontology files.
    fn user_dir(&self, user_id: Uuid) -> PathBuf {
        self.root.join(user_id.to_string())
    }

    /// Path to the per-user metadata index.
    fn metadata_path(&self, user_id: Uuid) -> PathBuf {
        self.user_dir(user_id).join("metadata.json")
    }

    /// Where the file for `ontology_key` is stored.
    fn ontology_path(&self, user_id: Uuid, ontology_key: &str) -> OntologyResult<PathBuf> {
        Ok(self.user_dir(user_id).join(stored_file_name(ontology_key)?))
    }

    /// Load the metadata index for a user, empty when none exists.
    ///
    /// An index that is not JSON, not UTF-8 included, is
    /// [`OntologyError::ParseError`]: Python's `json.loads` raises a
    /// `ValueError` (`JSONDecodeError` / `UnicodeDecodeError`) for both.
    async fn load_index(&self, user_id: Uuid) -> OntologyResult<Index> {
        let path = self.metadata_path(user_id);
        if !tokio::fs::try_exists(&path)
            .await
            .map_err(|e| OntologyError::Io(e.to_string()))?
        {
            return Ok(Index::new());
        }
        let content = tokio::fs::read(&path)
            .await
            .map_err(|e| OntologyError::Io(e.to_string()))?;
        serde_json::from_slice(&content)
            .map_err(|e| OntologyError::ParseError(format!("metadata.json: {e}")))
    }

    /// Persist the metadata index for a user (write a temp file, then rename).
    async fn save_index(&self, user_id: Uuid, index: &Index) -> OntologyResult<()> {
        let path = self.metadata_path(user_id);
        let content = serde_json::to_string_pretty(index)
            .map_err(|e| OntologyError::ParseError(format!("metadata.json: {e}")))?;
        let tmp_path = path.with_extension("json.tmp");
        tokio::fs::write(&tmp_path, content)
            .await
            .map_err(|e| OntologyError::Io(e.to_string()))?;
        tokio::fs::rename(&tmp_path, &path)
            .await
            .map_err(|e| OntologyError::Io(e.to_string()))?;
        Ok(())
    }

    /// Upload a single ontology file.
    ///
    /// The key must match Python's key rule; the format comes from the
    /// filename's extension, else the content type, and is recorded in the
    /// index. The file is stored as `<blake2s(key)>.owl`.
    ///
    /// Matches Python's `OntologyService.upload_ontology()`.
    ///
    /// # Errors
    ///
    /// - [`OntologyError::InvalidKey`] if the key or filename is not acceptable
    /// - [`OntologyError::UnsupportedFormat`] if neither the extension nor the
    ///   content type names an RDF format
    /// - [`OntologyError::DuplicateKey`] if the key already exists for this user
    /// - [`OntologyError::Io`] on file system errors
    pub async fn upload(
        &self,
        user_id: Uuid,
        upload: OntologyUpload,
    ) -> OntologyResult<OntologyMetadata> {
        let ontology_key = validate_ontology_key(&upload.ontology_key)?.to_string();
        let filename = base_name(&upload.filename)
            .ok_or_else(|| OntologyError::InvalidKey("File must have a filename".into()))?;
        let content_type = upload
            .content_type
            .as_deref()
            .and_then(normalize_content_type);
        let format =
            RdfFormat::detect(Some(&filename), content_type.as_deref()).ok_or_else(|| {
                OntologyError::UnsupportedFormat(unsupported_ontology_format_message())
            })?;

        let mut index = self.load_index(user_id).await?;
        if index.contains_key(&ontology_key) {
            return Err(OntologyError::DuplicateKey(ontology_key));
        }

        tokio::fs::create_dir_all(self.user_dir(user_id))
            .await
            .map_err(|e| OntologyError::Io(e.to_string()))?;
        tokio::fs::write(self.ontology_path(user_id, &ontology_key)?, &upload.content)
            .await
            .map_err(|e| OntologyError::Io(e.to_string()))?;

        let entry = IndexEntry {
            filename,
            content_type,
            format: Some(format.rdflib_name().to_string()),
            size_bytes: upload.content.len() as u64,
            // Python's datetime keeps microseconds; so does metadata.json, so
            // the returned value equals what a later list reads back.
            uploaded_at: Utc::now().trunc_subsecs(6),
            description: upload.description,
            other: serde_json::Map::new(),
        };
        let metadata = entry.to_metadata(&ontology_key);
        index.insert(ontology_key, entry);
        self.save_index(user_id, &index).await?;
        Ok(metadata)
    }

    /// Upload several ontology files with their keys, one after another.
    ///
    /// Keys must be unique within the batch. If an upload fails, the ones
    /// before it stay stored (no rollback), as in Python.
    ///
    /// Matches Python's `OntologyService.upload_ontologies()`.
    pub async fn upload_batch(
        &self,
        user_id: Uuid,
        uploads: Vec<OntologyUpload>,
    ) -> OntologyResult<Vec<OntologyMetadata>> {
        let unique: HashSet<&str> = uploads.iter().map(|u| u.ontology_key.as_str()).collect();
        if unique.len() != uploads.len() {
            return Err(OntologyError::DuplicateKey(
                "Duplicate ontology keys not allowed".into(),
            ));
        }

        let mut results = Vec::with_capacity(uploads.len());
        for upload in uploads {
            results.push(self.upload(user_id, upload).await?);
        }
        Ok(results)
    }

    /// List all ontologies for a user, keyed by ontology key; empty when the
    /// user has none.
    ///
    /// Matches Python's `OntologyService.list_ontologies()`.
    pub async fn list(&self, user_id: Uuid) -> OntologyResult<HashMap<String, OntologyMetadata>> {
        Ok(self
            .load_index(user_id)
            .await?
            .iter()
            .map(|(key, entry)| (key.clone(), entry.to_metadata(key)))
            .collect())
    }

    /// Resolve each key to its stored file and index entry, in order.
    ///
    /// Python's `_locate_ontologies`: a key not in the index, or whose file is
    /// gone, is [`OntologyError::NotFound`].
    async fn locate(
        &self,
        user_id: Uuid,
        ontology_keys: &[&str],
    ) -> OntologyResult<Vec<(PathBuf, IndexEntry)>> {
        let index = self.load_index(user_id).await?;
        let mut located = Vec::with_capacity(ontology_keys.len());
        for key in ontology_keys {
            let key = validate_ontology_key(key)?;
            let entry = index.get(key).ok_or_else(|| {
                OntologyError::NotFound(format!("Ontology key '{key}' not found"))
            })?;
            let path = self.ontology_path(user_id, key)?;
            if !tokio::fs::metadata(&path)
                .await
                .is_ok_and(|meta| meta.is_file())
            {
                return Err(OntologyError::NotFound(format!(
                    "Ontology file for key '{key}' not found"
                )));
            }
            located.push((path, entry.clone()));
        }
        Ok(located)
    }

    /// The stored ontologies for `ontology_keys`, in order, each with the
    /// filename, content type and format recorded at upload: what cognify and
    /// remember load (Python's `get_ontology_files`).
    ///
    /// # Errors
    ///
    /// - [`OntologyError::InvalidKey`] if a key breaks the key rule
    /// - [`OntologyError::NotFound`] if a key or its file does not exist
    pub async fn get_files(
        &self,
        user_id: Uuid,
        ontology_keys: &[&str],
    ) -> OntologyResult<Vec<StoredOntology>> {
        let mut files = Vec::with_capacity(ontology_keys.len());
        for (path, entry) in self.locate(user_id, ontology_keys).await? {
            let content = tokio::fs::read(&path)
                .await
                .map_err(|e| OntologyError::Io(e.to_string()))?;
            files.push(StoredOntology {
                content,
                filename: entry.filename,
                content_type: entry.content_type,
                format: entry
                    .format
                    .as_deref()
                    .and_then(RdfFormat::from_rdflib_name),
            });
        }
        Ok(files)
    }

    /// The stored bytes of one ontology.
    pub async fn get_contents(&self, user_id: Uuid, ontology_key: &str) -> OntologyResult<Vec<u8>> {
        let mut files = self.get_files(user_id, &[ontology_key]).await?;
        files.pop().map(|file| file.content).ok_or_else(|| {
            OntologyError::NotFound(format!("Ontology key '{ontology_key}' not found"))
        })
    }

    /// The stored bytes of several ontologies, in order.
    pub async fn get_contents_batch(
        &self,
        user_id: Uuid,
        ontology_keys: &[&str],
    ) -> OntologyResult<Vec<Vec<u8>>> {
        Ok(self
            .get_files(user_id, ontology_keys)
            .await?
            .into_iter()
            .map(|file| file.content)
            .collect())
    }

    /// Delete an ontology by key: its index entry, and its file when present
    /// (a file that is already gone is not an error).
    ///
    /// Matches Python's `OntologyService.delete_ontology()`.
    ///
    /// # Errors
    ///
    /// - [`OntologyError::InvalidKey`] if the key breaks the key rule
    /// - [`OntologyError::NotFound`] if the key does not exist
    /// - [`OntologyError::Io`] on file system errors
    pub async fn delete(&self, user_id: Uuid, ontology_key: &str) -> OntologyResult<()> {
        let key = validate_ontology_key(ontology_key)?;
        let mut index = self.load_index(user_id).await?;
        if index.remove(key).is_none() {
            return Err(OntologyError::NotFound(format!(
                "Ontology key '{key}' not found"
            )));
        }

        match tokio::fs::remove_file(self.ontology_path(user_id, key)?).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(OntologyError::Io(e.to_string())),
        }
        self.save_index(user_id, &index).await
    }
}

/// The base name of an uploaded filename (Python's `Path(filename).name`);
/// `None` when there is none.
fn base_name(filename: &str) -> Option<String> {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or_default();
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

/// The `uploaded_at` text Python writes for `value`.
pub fn python_uploaded_at(value: &DateTime<Utc>) -> String {
    python_isoformat::format(value)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn temp_manager() -> (tempfile::TempDir, OntologyManager) {
        let dir = tempfile::tempdir().expect("tempdir should be creatable");
        let manager = OntologyManager::new(dir.path());
        (dir, manager)
    }

    fn upload(key: &str, filename: &str, content: &[u8]) -> OntologyUpload {
        OntologyUpload {
            ontology_key: key.to_string(),
            filename: filename.to_string(),
            content_type: None,
            content: content.to_vec(),
            description: None,
        }
    }

    #[test]
    fn stored_name_is_python_blake2s() {
        // hashlib.blake2s(key.encode(), digest_size=16).hexdigest()
        assert_eq!(
            stored_file_name("k").unwrap(),
            "00475d662d075671c1e363e7f7d7bb48.owl"
        );
        assert_eq!(
            stored_file_name("vehicles").unwrap(),
            "167bda89a76760cb7b6e21648ebe8df7.owl"
        );
        assert_eq!(
            stored_file_name(" medical_ontology_v1 ").unwrap(),
            "339a279148c1649fd1533ed62f128c92.owl"
        );
    }

    #[test]
    fn key_rule_matches_python() {
        for ok in ["a", "A9", "my-onto_v1.2", &"x".repeat(128), "  padded  "] {
            assert!(validate_ontology_key(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            " ",
            "-lead",
            ".lead",
            "_lead",
            "a/b",
            "a b",
            "..",
            "é",
            &"x".repeat(129),
        ] {
            assert!(
                matches!(
                    validate_ontology_key(bad),
                    Err(OntologyError::InvalidKey(_))
                ),
                "{bad:?}"
            );
        }
        assert_eq!(validate_ontology_key(" key ").unwrap(), "key");
    }

    #[test]
    fn uploaded_at_is_python_isoformat() {
        let with_micros = Utc.with_ymd_and_hms(2026, 12, 2, 16, 55, 5).unwrap()
            + chrono::Duration::microseconds(38_123);
        assert_eq!(
            python_uploaded_at(&with_micros),
            "2026-12-02T16:55:05.038123+00:00"
        );
        let whole = Utc.with_ymd_and_hms(2026, 12, 2, 16, 55, 5).unwrap();
        assert_eq!(python_uploaded_at(&whole), "2026-12-02T16:55:05+00:00");
    }

    #[test]
    fn base_name_drops_directories() {
        assert_eq!(base_name("dir/sub/onto.ttl").as_deref(), Some("onto.ttl"));
        assert_eq!(base_name("C:\\x\\onto.owl").as_deref(), Some("onto.owl"));
        assert_eq!(base_name("dir/"), None);
        assert_eq!(base_name(""), None);
    }

    #[test]
    fn unsupported_format_message_lists_python_tables() {
        let message = unsupported_ontology_format_message();
        assert!(message.starts_with(
            "Unsupported ontology format. Accepted file extensions: .owl, .rdf, .xml, .ttl, .n3, .jsonld, .nt, .nq, .trig."
        ), "{message}");
        assert!(
            message.contains("application/ld+json, application/n-quads"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn upload_stores_under_the_hashed_name_with_python_metadata() {
        let (dir, mgr) = temp_manager();
        let user = Uuid::new_v4();
        let meta = mgr
            .upload(
                user,
                OntologyUpload {
                    content_type: Some("Text/Turtle; charset=utf-8".into()),
                    description: Some("Vehicles".into()),
                    ..upload(
                        " vehicles ",
                        "some/dir/vehicles.data",
                        b"@prefix ex: <http://e/> .",
                    )
                },
            )
            .await
            .unwrap();

        assert_eq!(meta.ontology_key, "vehicles");
        assert_eq!(meta.filename, "vehicles.data");
        assert_eq!(meta.content_type.as_deref(), Some("text/turtle"));
        assert_eq!(meta.format.as_deref(), Some("turtle"));

        let user_dir = dir.path().join(user.to_string());
        assert!(
            user_dir
                .join("167bda89a76760cb7b6e21648ebe8df7.owl")
                .is_file()
        );

        let index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(user_dir.join("metadata.json")).unwrap())
                .unwrap();
        let entry = &index["vehicles"];
        assert!(
            entry.get("ontology_key").is_none(),
            "Python keys the map, not the entry"
        );
        assert_eq!(entry["filename"], "vehicles.data");
        assert_eq!(entry["content_type"], "text/turtle");
        assert_eq!(entry["format"], "turtle");
        assert_eq!(entry["description"], "Vehicles");
        assert!(entry["uploaded_at"].as_str().unwrap().ends_with("+00:00"));
    }

    #[tokio::test]
    async fn upload_rejects_unknown_formats_and_bad_keys() {
        let (_dir, mgr) = temp_manager();
        let user = Uuid::new_v4();
        let err = mgr
            .upload(user, upload("k", "onto.txt", b"x"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, OntologyError::UnsupportedFormat(_)),
            "{err:?}"
        );
        let err = mgr
            .upload(user, upload("../k", "onto.owl", b"x"))
            .await
            .unwrap_err();
        assert!(matches!(err, OntologyError::InvalidKey(_)), "{err:?}");
        let err = mgr.upload(user, upload("k", "", b"x")).await.unwrap_err();
        assert!(matches!(err, OntologyError::InvalidKey(_)), "{err:?}");
        // A MIME type rescues a filename with no known extension.
        mgr.upload(
            user,
            OntologyUpload {
                content_type: Some("application/ld+json".into()),
                ..upload("k", "onto", b"{}")
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn reads_an_index_python_wrote() {
        let (dir, mgr) = temp_manager();
        let user = Uuid::new_v4();
        let user_dir = dir.path().join(user.to_string());
        std::fs::create_dir_all(&user_dir).unwrap();
        // json.dumps(metadata, indent=2) from OntologyService.upload_ontology,
        // plus an entry from before `content_type`/`format` were recorded and a
        // field this version does not know.
        std::fs::write(
            user_dir.join("metadata.json"),
            r#"{
  "vehicles": {
    "filename": "vehicles.ttl",
    "content_type": null,
    "format": "turtle",
    "size_bytes": 26,
    "uploaded_at": "2026-12-02T16:55:05.038123+00:00",
    "description": null,
    "future_field": [1, 2]
  },
  "k": {
    "filename": "old.owl",
    "size_bytes": 3,
    "uploaded_at": "2026-01-01T00:00:00+00:00",
    "description": "legacy"
  }
}"#,
        )
        .unwrap();
        std::fs::write(
            user_dir.join("167bda89a76760cb7b6e21648ebe8df7.owl"),
            "@prefix ex: <http://e/> .",
        )
        .unwrap();

        let list = mgr.list(user).await.unwrap();
        assert_eq!(list["vehicles"].ontology_key, "vehicles");
        assert_eq!(list["vehicles"].format.as_deref(), Some("turtle"));
        assert_eq!(list["k"].format, None);
        assert_eq!(list["k"].description.as_deref(), Some("legacy"));

        let files = mgr.get_files(user, &["vehicles"]).await.unwrap();
        assert_eq!(files[0].format, Some(RdfFormat::Turtle));
        assert_eq!(files[0].filename, "vehicles.ttl");

        // The legacy entry's file is missing: Python's "file not found".
        let err = mgr.get_files(user, &["k"]).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Ontology file for key 'k' not found"),
            "{err}"
        );

        // Rewriting the index keeps fields another SDK version wrote.
        mgr.delete(user, "k").await.unwrap();
        let index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(user_dir.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(index["vehicles"]["future_field"], serde_json::json!([1, 2]));
        assert_eq!(
            index["vehicles"]["uploaded_at"],
            "2026-12-02T16:55:05.038123+00:00"
        );
        assert!(index.get("k").is_none());
    }

    #[tokio::test]
    async fn get_files_feed_the_loader_with_the_stored_format() {
        let (_dir, mgr) = temp_manager();
        let user = Uuid::new_v4();
        // N-Triples uploaded as `.nt`: also valid Turtle, so only the stored
        // format picks the N-Triples parser.
        let nt = b"<http://e/a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e/B> .\n";
        mgr.upload(user, upload("nt", "data.nt", nt)).await.unwrap();
        let file = mgr.get_files(user, &["nt"]).await.unwrap().remove(0);
        assert_eq!(file.format, Some(RdfFormat::NTriples));
        assert_eq!(
            file.into_source().candidate_formats()[0],
            RdfFormat::NTriples
        );
    }

    /// A `metadata.json` that does not parse, or is not UTF-8, is a
    /// `ParseError` on every read of the index, as Python's `json.loads`
    /// raises a `ValueError` for both.
    #[tokio::test]
    async fn a_corrupt_index_is_a_parse_error() {
        let (dir, mgr) = temp_manager();
        let user = Uuid::new_v4();
        let user_dir = dir.path().join(user.to_string());
        std::fs::create_dir_all(&user_dir).unwrap();
        for corrupt in [&b"{not json"[..], &[0xff, 0xfe, b'{', b'}'][..]] {
            std::fs::write(user_dir.join("metadata.json"), corrupt).unwrap();
            assert!(
                matches!(mgr.list(user).await, Err(OntologyError::ParseError(_))),
                "list"
            );
            assert!(
                matches!(
                    mgr.upload(user, upload("k", "a.ttl", b"x")).await,
                    Err(OntologyError::ParseError(_))
                ),
                "upload"
            );
            assert!(
                matches!(
                    mgr.get_files(user, &["k"]).await,
                    Err(OntologyError::ParseError(_))
                ),
                "get_files"
            );
        }
    }

    #[tokio::test]
    async fn delete_tolerates_a_missing_file() {
        let (dir, mgr) = temp_manager();
        let user = Uuid::new_v4();
        mgr.upload(user, upload("gone", "a.ttl", b"x"))
            .await
            .unwrap();
        std::fs::remove_file(
            dir.path()
                .join(user.to_string())
                .join(stored_file_name("gone").unwrap()),
        )
        .unwrap();
        mgr.delete(user, "gone").await.unwrap();
        assert!(mgr.list(user).await.unwrap().is_empty());
        assert!(matches!(
            mgr.delete(user, "gone").await,
            Err(OntologyError::NotFound(_))
        ));
    }
}
