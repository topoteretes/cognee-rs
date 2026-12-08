//! Document loader dispatch architecture.
//!
//! Defines the [`DocumentLoader`] trait, [`LoaderOutput`] enum,
//! [`LoaderRegistry`] struct, and [`LoaderError`] type for routing
//! document content through type-specific extraction logic.

#[cfg(feature = "audio-loader")]
pub mod audio;
pub mod code;
#[cfg(feature = "csv-loader")]
pub mod csv_loader;
#[cfg(feature = "html-loader")]
pub mod html;
#[cfg(feature = "image-loader")]
pub mod image;
#[cfg(any(feature = "pdf-pdfium", feature = "pdf-pure-rust"))]
pub mod pdf;
pub mod text;
#[cfg(feature = "unstructured")]
pub mod unstructured;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use cognee_models::Document;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

/// Errors that can occur during document content extraction.
#[derive(Debug, Error)]
pub enum LoaderError {
    #[error("Invalid UTF-8 in document content: {0}")]
    InvalidUtf8(String),

    #[error("Unsupported document format: {0}")]
    UnsupportedFormat(String),

    #[error("IO error during extraction: {0}")]
    IoError(String),

    #[error("Extraction failed: {0}")]
    ExtractionFailed(String),

    /// The document would expand past the per-document extraction budget
    /// (`ingestion.max_extracted_bytes`). Rust-only: Python bounds neither its
    /// CSV output nor the ZIP entries it decompresses, so a document this
    /// large fails here where Python would try to hold it all in memory.
    #[error(
        "Extraction limit exceeded: {what} expands past {limit} bytes \
         (raise `ingestion.max_extracted_bytes` to allow it)"
    )]
    LimitExceeded {
        /// What hit the limit (a CSV's formatted rows, a ZIP entry, …).
        what: String,
        /// The per-document budget, in bytes.
        limit: usize,
    },
}

/// Default per-document extraction budget, in bytes (256 MiB): the most text
/// the CSV loader may produce, and the most the ZIP-backed extractors (docx,
/// epub, odp, odt, pptx; xlsx/ods by declared size) may decompress, for one
/// document. Settable as `ingestion.max_extracted_bytes`.
pub const DEFAULT_MAX_EXTRACTED_BYTES: usize = 256 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Trait
// ---------------------------------------------------------------------------

/// Async trait for extracting content from raw document bytes.
///
/// Implementations handle a specific document type (text, PDF, CSV, etc.).
/// The trait is `Send + Sync` for use in async pipelines with `Arc`.
#[async_trait]
pub trait DocumentLoader: Send + Sync {
    /// Extract text content from raw document bytes.
    ///
    /// `bytes` is the raw content retrieved from storage via
    /// `StorageTrait::retrieve`. `doc` provides metadata (extension,
    /// mime_type, etc.) that loaders may use for format decisions.
    async fn extract(&self, bytes: &[u8], doc: &Document) -> Result<LoaderOutput, LoaderError>;

    /// Python-compatible engine name for cross-SDK metadata parity.
    ///
    /// Must match the Python loader's `loader_name` property so that
    /// the `loader_engine` column in the metadata DB is comparable
    /// across SDKs.
    fn engine_name(&self) -> &'static str;
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// The result of a [`DocumentLoader::extract`] call, determining how
/// the extracted content is chunked downstream.
#[derive(Debug)]
pub enum LoaderOutput {
    /// Text content to be chunked via `chunk_text` (paragraph strategy).
    /// Used by: text, PDF, unstructured, image, audio, HTML loaders.
    Text(String),

    /// Pre-split rows to be chunked via `chunk_by_row`.
    /// Each string is one row (e.g., "col: val, col: val" for CSV).
    /// The rows are joined with `"\n\n"` before passing to `chunk_by_row`,
    /// matching the Python input format.
    /// Used by: CSV loader.
    Rows(Vec<String>),

    /// A single pre-formed chunk. No further chunking applied.
    /// Used by: DLT short-circuit (though DLT is handled before loader
    /// dispatch, this variant exists for any future loader that needs
    /// to emit exactly one chunk).
    SingleChunk {
        text: String,
        cut_type: &'static str,
    },
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

/// Python's universal newlines, used by `text_loader` and `code_loader`;
/// it lives in `cognee-utils` so chunking can share it.
pub use cognee_utils::universal_newlines;

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Maps document type strings to their corresponding [`DocumentLoader`]
/// implementations.
///
/// The add pipeline runs it on each input at ingest time (Python parity,
/// `ingest_data.py`), and cognify runs it again on the stored text in
/// `extract_chunks_from_documents`.
pub struct LoaderRegistry {
    loaders: HashMap<String, Arc<dyn DocumentLoader>>,
}

impl LoaderRegistry {
    pub fn new() -> Self {
        Self {
            loaders: HashMap::new(),
        }
    }

    /// Register a loader for a document type.
    ///
    /// `document_type` values match `Document.document_type`:
    /// "text", "code", "pdf", "csv", "html", "image", "audio", "unstructured".
    pub fn register(&mut self, document_type: &str, loader: Arc<dyn DocumentLoader>) {
        self.loaders.insert(document_type.to_string(), loader);
    }

    /// Look up the loader for a document type.
    pub fn get(&self, document_type: &str) -> Option<&Arc<dyn DocumentLoader>> {
        self.loaders.get(document_type)
    }

    /// Every path extension a registered non-code loader names. Python's
    /// `_document_extensions()` (`code_repo.py`): a code project's files
    /// whose extension no registered loader names are skipped, not added, so
    /// a build or registry without a loader never gets a file it cannot read.
    /// Keyed on extensions only, lowercase.
    pub fn document_extensions(&self) -> std::collections::HashSet<&'static str> {
        let code = code::SUPPORTED_CODE_EXTENSIONS;
        self.loaders
            .keys()
            .flat_map(|doc_type| {
                crate::file_type::loader_extensions(doc_type)
                    .iter()
                    .copied()
            })
            .filter(|extension| !code.contains(extension))
            .collect()
    }

    /// Build a registry with all currently-available loaders.
    ///
    /// Feature-gated loaders are only registered when their feature
    /// is enabled. If a feature is disabled, the corresponding
    /// document type simply has no registered loader and will produce
    /// an `UnsupportedDocumentType` error at dispatch time.
    ///
    /// The CSV and unstructured loaders get the default extraction budget,
    /// [`DEFAULT_MAX_EXTRACTED_BYTES`]; see
    /// [`Self::default_registry_with_max_extracted_bytes`].
    pub fn default_registry() -> Self {
        Self::default_registry_with_max_extracted_bytes(DEFAULT_MAX_EXTRACTED_BYTES)
    }

    /// [`Self::default_registry`] with a per-document extraction budget of
    /// `max_extracted_bytes` (`ingestion.max_extracted_bytes`) for the CSV and
    /// unstructured loaders. A document that would expand past it fails with
    /// [`LoaderError::LimitExceeded`].
    #[cfg_attr(
        not(any(feature = "csv-loader", feature = "unstructured")),
        allow(unused_variables)
    )]
    pub fn default_registry_with_max_extracted_bytes(max_extracted_bytes: usize) -> Self {
        let mut registry = Self::new();
        registry.register("text", Arc::new(text::TextLoader));
        registry.register("code", Arc::new(code::CodeLoader));

        #[cfg(feature = "html-loader")]
        registry.register("html", Arc::new(html::HtmlLoader));

        #[cfg(any(feature = "pdf-pdfium", feature = "pdf-pure-rust"))]
        registry.register("pdf", Arc::new(pdf::PdfLoader));

        #[cfg(feature = "csv-loader")]
        registry.register(
            "csv",
            Arc::new(csv_loader::CsvLoader::new(max_extracted_bytes)),
        );

        #[cfg(feature = "unstructured")]
        registry.register(
            "unstructured",
            Arc::new(unstructured::UnstructuredLoader::new(max_extracted_bytes)),
        );

        registry
    }

    /// Register the vision-LLM [`image::ImageLoader`] for `"image"` documents.
    ///
    /// Python's image loader runs at `add` (`ingest_data.py`), so the add
    /// pipeline registers it whenever an LLM is available, as cognify does.
    #[cfg(feature = "image-loader")]
    pub fn register_image_loader(&mut self, llm: Arc<dyn cognee_llm::Llm>) {
        self.register("image", Arc::new(image::ImageLoader::new(llm)));
    }

    /// Register the Whisper [`audio::AudioLoader`] for `"audio"` documents.
    ///
    /// Python's audio loader runs at `add` (`ingest_data.py`), so the add
    /// pipeline registers it whenever a transcriber is available, as cognify
    /// does.
    #[cfg(feature = "audio-loader")]
    pub fn register_audio_loader(&mut self, transcriber: Arc<dyn cognee_llm::Transcriber>) {
        self.register("audio", Arc::new(audio::AudioLoader::new(transcriber)));
    }
}

impl Default for LoaderRegistry {
    fn default() -> Self {
        Self::default_registry()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_has_text_loader() {
        let registry = LoaderRegistry::default();
        let loader = registry.get("text");
        assert!(loader.is_some());
        assert_eq!(
            loader.expect("just checked is_some").engine_name(),
            "text_loader"
        );
    }

    #[test]
    fn default_registry_has_code_loader() {
        let registry = LoaderRegistry::default();
        let loader = registry
            .get("code")
            .expect("the code loader is always registered");
        assert_eq!(loader.engine_name(), "code_loader");
    }

    #[test]
    fn get_nonexistent_returns_none() {
        let registry = LoaderRegistry::default();
        assert!(registry.get("nonexistent").is_none());
    }

    #[test]
    fn custom_registration_works() {
        let mut registry = LoaderRegistry::new();
        registry.register("custom", Arc::new(text::TextLoader));
        let loader = registry.get("custom");
        assert!(loader.is_some());
        assert_eq!(
            loader.expect("just checked is_some").engine_name(),
            "text_loader"
        );
    }

    #[test]
    fn register_replaces_existing() {
        let mut registry = LoaderRegistry::default();
        // Re-register "text" with the same loader — should not panic
        registry.register("text", Arc::new(text::TextLoader));
        let loader = registry.get("text");
        assert!(loader.is_some());
    }

    /// Verify that the default registry exposes an "html" loader with the
    /// Python-compatible engine name when the `html-loader` feature is on.
    #[cfg(feature = "html-loader")]
    #[test]
    fn default_registry_has_html_loader() {
        let registry = LoaderRegistry::default_registry();
        let loader = registry.get("html");
        assert!(loader.is_some(), "registry must contain an \"html\" loader");
        assert_eq!(
            loader.expect("just checked is_some").engine_name(),
            "beautiful_soup_loader",
            "HtmlLoader engine_name must be \"beautiful_soup_loader\""
        );
    }

    /// Verify that an `ImageLoader` can be registered under "image" and is
    /// discoverable by `get("image")` with the correct engine name.
    #[cfg(feature = "image-loader")]
    #[test]
    fn test_registry_has_image_loader() {
        use std::sync::Arc;

        use cognee_test_utils::MockLlm;

        use super::image::ImageLoader;

        let mock_llm = Arc::new(MockLlm::empty());
        let image_loader = ImageLoader::new(mock_llm);

        let mut registry = LoaderRegistry::default_registry();
        registry.register("image", Arc::new(image_loader));

        let loader = registry.get("image");
        assert!(
            loader.is_some(),
            "registry must contain an \"image\" loader"
        );
        assert_eq!(
            loader.expect("just checked is_some").engine_name(),
            "image_loader",
            "ImageLoader engine_name must be \"image_loader\""
        );
    }

    /// Verify that an `AudioLoader` can be registered under "audio" and is
    /// discoverable by `get("audio")` with the correct engine name.
    #[cfg(feature = "audio-loader")]
    #[test]
    fn test_registry_has_audio_loader() {
        use std::sync::Arc;

        use cognee_llm::TranscriptionOutput;
        use cognee_test_utils::MockTranscriber;

        use super::audio::AudioLoader;

        let mock_transcriber = Arc::new(MockTranscriber::new(
            "mock-whisper",
            vec![TranscriptionOutput {
                text: "hello".to_string(),
                language: None,
                duration: None,
            }],
        ));
        let audio_loader = AudioLoader::new(mock_transcriber);

        let mut registry = LoaderRegistry::default_registry();
        registry.register("audio", Arc::new(audio_loader));

        let loader = registry.get("audio");
        assert!(
            loader.is_some(),
            "registry must contain an \"audio\" loader"
        );
        assert_eq!(
            loader.expect("just checked is_some").engine_name(),
            "audio_loader",
            "AudioLoader engine_name must be \"audio_loader\""
        );
    }
}
