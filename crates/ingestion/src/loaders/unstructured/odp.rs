//! ODP (OpenDocument Presentation) text extraction via `zip` + `quick-xml`.
//!
//! Opens the ODP file as a ZIP archive, reads `content.xml`, and
//! extracts text from `<text:p>` elements (same parser as ODT).
//! Paragraphs are joined with `"\n\n"`.

use std::io::Cursor;

use super::super::LoaderError;

/// Extract text from an ODP file, decompressing at most
/// `max_extracted_bytes` of `content.xml`.
pub(crate) fn extract(bytes: &[u8], max_extracted_bytes: usize) -> Result<String, LoaderError> {
    let cursor = Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| LoaderError::ExtractionFailed(format!("Failed to open ODP as ZIP: {e}")))?;

    let xml_content = {
        let file = archive.by_name("content.xml").map_err(|e| {
            LoaderError::ExtractionFailed(format!("Failed to find content.xml in ODP: {e}"))
        })?;
        super::ExtractBudget::new(max_extracted_bytes).read_entry(file, "content.xml")?
    };

    // Reuse the ODF content parser from the ODT module
    super::odt::parse_odf_content(&xml_content)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use crate::loaders::DEFAULT_MAX_EXTRACTED_BYTES;

    #[test]
    fn invalid_zip_returns_error() {
        let result = extract(b"not a zip file", DEFAULT_MAX_EXTRACTED_BYTES);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, LoaderError::ExtractionFailed(_)),
            "expected ExtractionFailed, got {err:?}"
        );
    }

    #[test]
    fn empty_bytes_returns_error() {
        let result = extract(b"", DEFAULT_MAX_EXTRACTED_BYTES);
        assert!(result.is_err());
    }

    fn odp_with_text(text: &str) -> Vec<u8> {
        let xml = format!(
            r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><text:p>{text}</text:p></office:body></office:document-content>"#
        );
        super::super::test_zip::zip_of(&[("content.xml", xml.as_bytes())])
    }

    /// SDK-2007: `content.xml` inflating past the budget is an error.
    #[test]
    fn content_xml_past_the_budget_is_limit_exceeded() {
        let bytes = odp_with_text(&"a".repeat(2 * 1024 * 1024));
        match extract(&bytes, 1024) {
            Err(LoaderError::LimitExceeded { limit, .. }) => assert_eq!(limit, 1024),
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
    }

    /// Under the budget the text is unchanged.
    #[test]
    fn content_under_the_budget_extracts_unchanged() {
        let bytes = odp_with_text("Hello world");
        assert_eq!(
            extract(&bytes, DEFAULT_MAX_EXTRACTED_BYTES).unwrap(),
            "Hello world"
        );
    }
}
