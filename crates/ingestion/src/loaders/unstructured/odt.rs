//! ODT (OpenDocument Text) extraction via `zip` + `quick-xml`.
//!
//! Opens the ODT file as a ZIP archive, reads `content.xml`, and
//! extracts text from `<text:p>` elements. Paragraphs are joined
//! with `"\n\n"`.

use std::io::Cursor;

use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

use super::super::LoaderError;

const ODF_TEXT_NS: &[u8] = b"urn:oasis:names:tc:opendocument:xmlns:text:1.0";

/// Extract text from an ODT file, decompressing at most
/// `max_extracted_bytes` of `content.xml`.
pub(crate) fn extract(bytes: &[u8], max_extracted_bytes: usize) -> Result<String, LoaderError> {
    let cursor = Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| LoaderError::ExtractionFailed(format!("Failed to open ODT as ZIP: {e}")))?;

    let xml_content = {
        let file = archive.by_name("content.xml").map_err(|e| {
            LoaderError::ExtractionFailed(format!("Failed to find content.xml in ODT: {e}"))
        })?;
        super::ExtractBudget::new(max_extracted_bytes).read_entry(file, "content.xml")?
    };

    parse_odf_content(&xml_content)
}

/// Parse ODF content.xml extracting text from `<text:p>` elements.
///
/// Shared between ODT and ODP extraction since both use the same
/// ODF text namespace and paragraph structure.
pub(crate) fn parse_odf_content(xml: &str) -> Result<String, LoaderError> {
    let mut reader = NsReader::from_str(xml);

    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_paragraph = String::new();
    let mut in_paragraph = false;
    let mut depth: u32 = 0;

    loop {
        match reader.read_resolved_event() {
            Ok((resolved, Event::Start(ref e))) => {
                let local = e.local_name();
                let is_text_ns =
                    matches!(resolved, ResolveResult::Bound(ns) if ns.as_ref() == ODF_TEXT_NS);
                if local.as_ref() == b"p" && is_text_ns {
                    in_paragraph = true;
                    depth = 1;
                    current_paragraph.clear();
                } else if in_paragraph {
                    depth += 1;
                }
            }
            Ok((_, Event::End(ref e))) if in_paragraph => {
                let local = e.local_name();
                if local.as_ref() == b"p" && depth == 1 {
                    in_paragraph = false;
                    let trimmed = current_paragraph.trim().to_string();
                    if !trimmed.is_empty() {
                        paragraphs.push(trimmed);
                    }
                } else {
                    depth = depth.saturating_sub(1);
                }
            }
            Ok((_, Event::Text(ref e))) if in_paragraph => {
                let raw = std::str::from_utf8(e.as_ref()).map_err(|err| {
                    LoaderError::ExtractionFailed(format!("Invalid UTF-8 in ODF XML: {err}"))
                })?;
                current_paragraph.push_str(raw);
            }
            Ok((_, Event::GeneralRef(ref e))) if in_paragraph => {
                current_paragraph.push_str(resolve_xml_entity(e.as_ref()));
            }
            Ok((_, Event::Eof)) => break,
            Err(e) => {
                return Err(LoaderError::ExtractionFailed(format!(
                    "XML parse error in ODF: {e}"
                )));
            }
            _ => {}
        }
    }

    Ok(paragraphs.join("\n\n"))
}

/// Resolve standard XML entities.
fn resolve_xml_entity(name: &[u8]) -> &'static str {
    match name {
        b"amp" => "&",
        b"lt" => "<",
        b"gt" => ">",
        b"apos" => "'",
        b"quot" => "\"",
        _ => "",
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
    use crate::loaders::DEFAULT_MAX_EXTRACTED_BYTES;

    #[test]
    fn parse_simple_odf_content() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body>
    <office:text>
      <text:p>First paragraph</text:p>
      <text:p>Second paragraph</text:p>
      <text:p>  </text:p>
    </office:text>
  </office:body>
</office:document-content>"#;

        let result = parse_odf_content(xml).unwrap();
        assert_eq!(result, "First paragraph\n\nSecond paragraph");
    }

    #[test]
    fn parse_odf_with_spans() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
    xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body>
    <office:text>
      <text:p><text:span>Hello </text:span><text:span>world</text:span></text:p>
    </office:text>
  </office:body>
</office:document-content>"#;

        let result = parse_odf_content(xml).unwrap();
        assert_eq!(result, "Hello world");
    }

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

    fn odt_with_text(text: &str) -> Vec<u8> {
        let xml = format!(
            r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><text:p>{text}</text:p></office:body></office:document-content>"#
        );
        super::super::test_zip::zip_of(&[("content.xml", xml.as_bytes())])
    }

    /// SDK-2007: `content.xml` inflating past the budget is an error.
    #[test]
    fn content_xml_past_the_budget_is_limit_exceeded() {
        let bytes = odt_with_text(&"a".repeat(2 * 1024 * 1024));
        match extract(&bytes, 1024) {
            Err(LoaderError::LimitExceeded { limit, .. }) => assert_eq!(limit, 1024),
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
    }

    /// Under the budget the text is unchanged.
    #[test]
    fn content_under_the_budget_extracts_unchanged() {
        let bytes = odt_with_text("Hello world");
        assert_eq!(
            extract(&bytes, DEFAULT_MAX_EXTRACTED_BYTES).unwrap(),
            "Hello world"
        );
    }
}
