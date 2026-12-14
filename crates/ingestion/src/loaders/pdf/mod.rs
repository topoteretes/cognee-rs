//! PDF document loader with dual-backend support.
//!
//! Backend selection (compile-time):
//! - `pdf-pdfium` feature: high-fidelity extraction via PDFium (preferred)
//! - `pdf-pure-rust` feature: pure-Rust extraction via `pdf-extract`
//! - If both are enabled, pdfium takes priority
//! - If neither is enabled, this module is not compiled
//!
//! # What is guaranteed: structural parity only
//!
//! PDF extraction guarantees **structural (page-envelope) parity** with Python's
//! `pypdf_loader.py` for a document that extracts, and nothing finer. Every
//! backend, like Python, produces the same structure: one `"Page N:\n{text}\n"`
//! block per page that has text, pages numbered from 1 in document order,
//! blocks joined with `"\n"`, and pages with no text left out
//! (`format::format_pages`, a port of topoteretes/cognee@351fc327
//! `cognee/infrastructure/loaders/external/pypdf_loader.py:71-87`).
//!
//! Failure handling is **not** the same across backends. `pdf-pdfium` and
//! Python read each page on its own, so a page that fails is left out and the
//! rest of the document is kept. `pdf-pure-rust` has no per-page error
//! recovery: `pdf-extract` parses the document as a whole, so a parse error
//! fails the whole extraction (and the add of that file) instead of dropping
//! one page. See `pure_rust::extract_text`.
//!
//! The whitespace *inside* a page's text is **not** guaranteed: line endings
//! and leading blank lines may differ between `pdf-pdfium`, `pdf-pure-rust` and
//! Python's pypdf, and no normalisation is applied to make them match. This is
//! a decision, not a bug (SDK-667, 2026-10-06): byte parity would change the
//! ingested text of every PDF on every surface, while the downstream effect of
//! these differences on chunking and graph extraction is negligible and within
//! the cross-SDK structural tolerances. Do not "fix" it by normalising here, or
//! by making one backend's expected file match the other's.
//!
//! MEASURED over `tests/fixtures/pdf/sample.pdf` (PDFium builds 7690 and 7961,
//! `pdf-extract` as pinned, pypdf 6.18.1):
//!
//! - PDFium separates lines within a page with `\r\n` and adds nothing else.
//! - `pdf-extract` separates them with `\n` and prefixes every page's text with
//!   two blank lines.
//! - Python's pypdf separates them with `\n` and adds no leading blank lines.
//!
//! So the same document ingested through a `pdf-pure-rust` build (the Python,
//! TS and Java bindings, `android-default`, and any container build that wants
//! no native library), through a `pdf-pdfium` build (the default SDK and CLI)
//! and through Python yields text that is structurally the same but not
//! byte-identical. Chunk boundaries, and therefore embeddings and extracted
//! graph nodes, can differ slightly between them. The dedup key is unaffected:
//! `content_hash` is the hash of the original PDF bytes (MD5 by default), so
//! the same PDF still dedups to one row whichever backend (or SDK) extracted
//! it, and the stored text keeps the name `text_<content_hash>.txt`. Only
//! `raw_content_hash`, the hash of the extracted text, can differ with the
//! backend — and only for newly extracted text: once a
//! `text_<content_hash>.txt` is stored, later adds reuse it (Python's
//! `overwrite=False`), so they inherit the first extractor's text and hash.
//! `tests/pdf_fixture_extraction.rs` and
//! `tests/pdf_pure_rust_fixture_extraction.rs` pin each backend's output
//! against its own expected file; the two files differ by design.
//!
//! Both backends also share one rule, in `format::format_document`: a document
//! with no pages, or whose every page failed, is
//! `LoaderError::ExtractionFailed`, never an empty text. Pages that were read
//! but have no text (scanned, image-only) still extract to `""`.

mod format;

#[cfg(feature = "pdf-pdfium")]
mod pdfium;

#[cfg(all(feature = "pdf-pure-rust", not(feature = "pdf-pdfium")))]
mod pure_rust;

#[cfg(all(feature = "pdf-pure-rust", not(feature = "pdf-pdfium")))]
mod startxref;

// With both PDF features on, PDFium wins and `pure_rust` is compiled out, which
// leaves `pdf-extract` linked but unreferenced. Cargo's `unused_dependencies`
// lint (denied workspace-wide) would then fail the build, and a unified
// workspace build turns both features on, so mark it used here.
#[cfg(all(feature = "pdf-pure-rust", feature = "pdf-pdfium"))]
use pdf_extract as _;

use async_trait::async_trait;
use cognee_models::Document;

use super::{DocumentLoader, LoaderError, LoaderOutput};

/// PDF document loader.
///
/// Extracts text page-by-page from PDF files, producing output in the
/// Python-compatible format: `"Page 1:\n{text}\n\nPage 2:\n{text}\n"`.
///
/// The extraction backend is selected at compile time based on enabled
/// features. See the module-level documentation for details.
pub struct PdfLoader;

#[async_trait]
impl DocumentLoader for PdfLoader {
    async fn extract(&self, bytes: &[u8], _doc: &Document) -> Result<LoaderOutput, LoaderError> {
        let text = extract_impl(bytes).await?;
        Ok(LoaderOutput::Text(text))
    }

    fn engine_name(&self) -> &'static str {
        "pypdf_loader"
    }
}

/// Resolving the PDFium library is async because on a cold cache it downloads
/// libpdfium with a *blocking* HTTP client, which has to be driven from
/// `spawn_blocking` — doing it inline aborted the process. See
/// [`pdfium`] for the full story.
#[cfg(feature = "pdf-pdfium")]
async fn extract_impl(bytes: &[u8]) -> Result<String, LoaderError> {
    let lib_path = pdfium::ensure_library().await?;
    pdfium::extract_text(bytes, lib_path)
}

#[cfg(all(feature = "pdf-pure-rust", not(feature = "pdf-pdfium")))]
async fn extract_impl(bytes: &[u8]) -> Result<String, LoaderError> {
    pure_rust::extract_text(bytes)
}
