//! Unstructured document loader dispatching to format-specific extractors.
//!
//! Handles `document_type = "unstructured"` documents by dispatching
//! based on file extension to the appropriate format extractor.
//! Each format is behind its own feature flag.

#[cfg(feature = "unstructured-docx")]
mod docx;
#[cfg(feature = "unstructured-eml")]
mod eml;
#[cfg(feature = "unstructured-epub")]
mod epub;
#[cfg(feature = "unstructured-odp")]
mod odp;
#[cfg(feature = "unstructured-odt")]
mod odt;
#[cfg(feature = "unstructured-pptx")]
mod pptx;
#[cfg(feature = "unstructured-xlsx")]
mod xlsx;

use async_trait::async_trait;
use cognee_models::Document;

use super::{DEFAULT_MAX_EXTRACTED_BYTES, DocumentLoader, LoaderError, LoaderOutput};

/// Loader for unstructured document formats (XLSX, DOCX, PPTX, EPUB, EML, ODT, ODP).
///
/// Dispatches to format-specific extractors based on the document's file extension.
/// Each format extractor is behind a feature flag to keep the dependency tree minimal.
///
/// The ZIP-backed formats decompress at most `max_extracted_bytes`
/// (`ingestion.max_extracted_bytes`) per document, so a zip bomb fails with
/// [`LoaderError::LimitExceeded`] instead of filling memory. Rust-only
/// hardening: Python hands these files to `unstructured.partition.auto` with no
/// cap of its own (topoteretes/cognee@351fc3274
/// `cognee/infrastructure/loaders/external/unstructured_loader.py:95-120`), and
/// a document under the budget extracts exactly as before.
pub struct UnstructuredLoader {
    max_extracted_bytes: usize,
}

impl UnstructuredLoader {
    /// An unstructured loader with a per-document decompression budget of
    /// `max_extracted_bytes`.
    pub fn new(max_extracted_bytes: usize) -> Self {
        Self {
            max_extracted_bytes,
        }
    }
}

impl Default for UnstructuredLoader {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_EXTRACTED_BYTES)
    }
}

#[async_trait]
impl DocumentLoader for UnstructuredLoader {
    async fn extract(&self, bytes: &[u8], doc: &Document) -> Result<LoaderOutput, LoaderError> {
        let ext = doc.extension.to_lowercase();
        let text = dispatch_by_extension(&ext, bytes, self.max_extracted_bytes)?;
        Ok(LoaderOutput::Text(text))
    }

    fn engine_name(&self) -> &'static str {
        "unstructured_loader"
    }
}

/// One document's decompression budget, shared by every ZIP entry the
/// extractor reads (all of a pptx's slides, an epub's container, OPF and every
/// spine chapter, repeats included).
#[cfg(any(
    feature = "unstructured-docx",
    feature = "unstructured-epub",
    feature = "unstructured-odp",
    feature = "unstructured-odt",
    feature = "unstructured-pptx",
))]
pub(super) struct ExtractBudget {
    limit: usize,
    remaining: usize,
}

#[cfg(any(
    feature = "unstructured-docx",
    feature = "unstructured-epub",
    feature = "unstructured-odp",
    feature = "unstructured-odt",
    feature = "unstructured-pptx",
))]
impl ExtractBudget {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            remaining: limit,
        }
    }

    /// Read one ZIP entry as UTF-8 text, decompressing at most what is left of
    /// the budget (plus one byte, to tell "exactly at" from "past").
    ///
    /// Every byte decompressed is charged, whether or not the entry then turns
    /// out to be valid UTF-8 or the read fails partway, so an extractor that
    /// skips a bad entry (epub) still pays for it. `what` names the entry in
    /// errors, as `Failed to read {what}: …`.
    pub(super) fn read_entry(
        &mut self,
        entry: impl std::io::Read,
        what: &str,
    ) -> Result<String, LoaderError> {
        use std::io::Read;

        let mut buf = Vec::new();
        let cap = u64::try_from(self.remaining)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let read = entry.take(cap).read_to_end(&mut buf);
        if buf.len() > self.remaining {
            self.remaining = 0;
            return Err(LoaderError::LimitExceeded {
                what: what.to_string(),
                limit: self.limit,
            });
        }
        self.remaining -= buf.len();
        read.map_err(|e| LoaderError::ExtractionFailed(format!("Failed to read {what}: {e}")))?;
        String::from_utf8(buf)
            .map_err(|e| LoaderError::ExtractionFailed(format!("Failed to read {what}: {e}")))
    }
}

#[cfg_attr(
    not(any(
        feature = "unstructured-docx",
        feature = "unstructured-epub",
        feature = "unstructured-odp",
        feature = "unstructured-odt",
        feature = "unstructured-pptx",
        feature = "unstructured-xlsx",
    )),
    allow(unused_variables)
)]
fn dispatch_by_extension(
    ext: &str,
    bytes: &[u8],
    max_extracted_bytes: usize,
) -> Result<String, LoaderError> {
    match ext {
        #[cfg(feature = "unstructured-xlsx")]
        "xlsx" | "xls" | "ods" => xlsx::extract(bytes, max_extracted_bytes),

        #[cfg(not(feature = "unstructured-xlsx"))]
        "xlsx" | "xls" | "ods" => Err(LoaderError::UnsupportedFormat(format!(
            "Spreadsheet format '.{ext}' requires the 'unstructured-xlsx' feature"
        ))),

        #[cfg(feature = "unstructured-docx")]
        "docx" => docx::extract(bytes, max_extracted_bytes),

        #[cfg(not(feature = "unstructured-docx"))]
        "docx" => Err(LoaderError::UnsupportedFormat(
            "DOCX format requires the 'unstructured-docx' feature".to_string(),
        )),

        "doc" => Err(LoaderError::UnsupportedFormat(
            "Format '.doc' is not supported in the Rust SDK; use the Python SDK or convert to .docx".to_string(),
        )),

        #[cfg(feature = "unstructured-pptx")]
        "pptx" => pptx::extract(bytes, max_extracted_bytes),

        #[cfg(not(feature = "unstructured-pptx"))]
        "pptx" => Err(LoaderError::UnsupportedFormat(
            "PPTX format requires the 'unstructured-pptx' feature".to_string(),
        )),

        "ppt" => Err(LoaderError::UnsupportedFormat(
            "Format '.ppt' is not supported in the Rust SDK; use the Python SDK or convert to .pptx".to_string(),
        )),

        #[cfg(feature = "unstructured-epub")]
        "epub" => epub::extract(bytes, max_extracted_bytes),

        #[cfg(not(feature = "unstructured-epub"))]
        "epub" => Err(LoaderError::UnsupportedFormat(
            "EPUB format requires the 'unstructured-epub' feature".to_string(),
        )),

        #[cfg(feature = "unstructured-eml")]
        "eml" => eml::extract(bytes),

        #[cfg(not(feature = "unstructured-eml"))]
        "eml" => Err(LoaderError::UnsupportedFormat(
            "EML format requires the 'unstructured-eml' feature".to_string(),
        )),

        #[cfg(feature = "unstructured-odt")]
        "odt" => odt::extract(bytes, max_extracted_bytes),

        #[cfg(not(feature = "unstructured-odt"))]
        "odt" => Err(LoaderError::UnsupportedFormat(
            "ODT format requires the 'unstructured-odt' feature".to_string(),
        )),

        #[cfg(feature = "unstructured-odp")]
        "odp" => odp::extract(bytes, max_extracted_bytes),

        #[cfg(not(feature = "unstructured-odp"))]
        "odp" => Err(LoaderError::UnsupportedFormat(
            "ODP format requires the 'unstructured-odp' feature".to_string(),
        )),

        "rtf" => Err(LoaderError::UnsupportedFormat(
            "Format '.rtf' is not supported in the Rust SDK; use the Python SDK or convert to a supported format (.docx, .txt)".to_string(),
        )),

        "msg" => Err(LoaderError::UnsupportedFormat(
            "Format '.msg' is not supported in the Rust SDK; use the Python SDK or convert to .eml".to_string(),
        )),

        _ => Err(LoaderError::UnsupportedFormat(format!(
            "Unstructured format '.{ext}' is not supported"
        ))),
    }
}

/// Builds in-memory ZIP archives for the extractors' tests.
#[cfg(all(
    test,
    any(
        feature = "unstructured-docx",
        feature = "unstructured-epub",
        feature = "unstructured-odp",
        feature = "unstructured-odt",
        feature = "unstructured-pptx",
        feature = "unstructured-xlsx",
    )
))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
pub(super) mod test_zip {
    use std::io::{Cursor, Write};

    /// A deflated ZIP holding `entries` (name, content) in order.
    pub(crate) fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in entries {
            writer.start_file(*name, options).expect("start zip entry");
            writer.write_all(content).expect("write zip entry");
        }
        writer.finish().expect("finish zip").into_inner()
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
    use cognee_models::DataPoint;
    use uuid::Uuid;

    fn make_doc(ext: &str) -> Document {
        Document {
            base: DataPoint::new("UnstructuredDocument", None),
            document_type: "unstructured".to_string(),
            name: format!("test.{ext}"),
            raw_data_location: format!("file:///tmp/test.{ext}"),
            mime_type: "application/octet-stream".to_string(),
            source_mime_type: None,
            extension: ext.to_string(),
            data_id: Uuid::new_v4(),
            external_metadata: None,
        }
    }

    #[tokio::test]
    async fn engine_name_is_unstructured_loader() {
        assert_eq!(
            UnstructuredLoader::default().engine_name(),
            "unstructured_loader"
        );
    }

    #[tokio::test]
    async fn unsupported_doc_format() {
        let loader = UnstructuredLoader::default();
        let doc = make_doc("doc");
        let result = loader.extract(b"data", &doc).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, LoaderError::UnsupportedFormat(_)));
        assert!(err.to_string().contains(".doc"));
    }

    #[tokio::test]
    async fn unsupported_ppt_format() {
        let loader = UnstructuredLoader::default();
        let doc = make_doc("ppt");
        let result = loader.extract(b"data", &doc).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, LoaderError::UnsupportedFormat(_)));
        assert!(err.to_string().contains(".ppt"));
    }

    #[tokio::test]
    async fn unsupported_rtf_format() {
        let loader = UnstructuredLoader::default();
        let doc = make_doc("rtf");
        let result = loader.extract(b"data", &doc).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, LoaderError::UnsupportedFormat(_)));
        assert!(err.to_string().contains(".rtf"));
    }

    #[tokio::test]
    async fn unsupported_msg_format() {
        let loader = UnstructuredLoader::default();
        let doc = make_doc("msg");
        let result = loader.extract(b"data", &doc).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, LoaderError::UnsupportedFormat(_)));
        assert!(err.to_string().contains(".msg"));
    }

    #[tokio::test]
    async fn unknown_extension_returns_error() {
        let loader = UnstructuredLoader::default();
        let doc = make_doc("xyz");
        let result = loader.extract(b"data", &doc).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, LoaderError::UnsupportedFormat(_)));
    }
}
