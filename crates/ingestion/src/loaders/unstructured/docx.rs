//! DOCX text extraction via `zip` + `quick-xml`.
//!
//! Opens the DOCX file as a ZIP archive, reads `word/document.xml`,
//! and extracts text from `<w:t>` elements within `<w:p>` paragraphs.
//! Paragraphs are joined with `"\n\n"`.

use std::io::Cursor;

use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

use super::super::LoaderError;

const WORD_NS: &[u8] = b"http://schemas.openxmlformats.org/wordprocessingml/2006/main";

/// Extract text from a DOCX file, decompressing at most
/// `max_extracted_bytes` of `word/document.xml`.
pub(crate) fn extract(bytes: &[u8], max_extracted_bytes: usize) -> Result<String, LoaderError> {
    let cursor = Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| LoaderError::ExtractionFailed(format!("Failed to open DOCX as ZIP: {e}")))?;

    let xml_content = {
        let file = archive.by_name("word/document.xml").map_err(|e| {
            LoaderError::ExtractionFailed(format!("Failed to find word/document.xml in DOCX: {e}"))
        })?;
        super::ExtractBudget::new(max_extracted_bytes).read_entry(file, "word/document.xml")?
    };

    parse_docx_xml(&xml_content)
}

fn parse_docx_xml(xml: &str) -> Result<String, LoaderError> {
    let mut reader = NsReader::from_str(xml);

    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_paragraph = String::new();
    let mut in_paragraph = false;
    let mut in_text = false;

    loop {
        match reader.read_resolved_event() {
            Ok((resolved, Event::Start(ref e))) => {
                let local = e.local_name();
                let is_word =
                    matches!(resolved, ResolveResult::Bound(ns) if ns.as_ref() == WORD_NS);
                if local.as_ref() == b"p" && is_word {
                    in_paragraph = true;
                    current_paragraph.clear();
                } else if local.as_ref() == b"t" && is_word && in_paragraph {
                    in_text = true;
                }
            }
            Ok((_, Event::End(ref e))) => {
                let local = e.local_name();
                if local.as_ref() == b"t" {
                    in_text = false;
                } else if local.as_ref() == b"p" && in_paragraph {
                    in_paragraph = false;
                    let trimmed = current_paragraph.trim().to_string();
                    if !trimmed.is_empty() {
                        paragraphs.push(trimmed);
                    }
                }
            }
            Ok((_, Event::Text(ref e))) if in_text => {
                let raw = std::str::from_utf8(e.as_ref()).map_err(|err| {
                    LoaderError::ExtractionFailed(format!("Invalid UTF-8 in DOCX XML: {err}"))
                })?;
                current_paragraph.push_str(raw);
            }
            Ok((_, Event::GeneralRef(ref e))) if in_text => {
                current_paragraph.push_str(resolve_xml_entity(e.as_ref()));
            }
            Ok((_, Event::Eof)) => break,
            Err(e) => {
                return Err(LoaderError::ExtractionFailed(format!(
                    "XML parse error in DOCX: {e}"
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
    fn parse_simple_docx_xml() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:t>Hello world</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Second paragraph</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>  </w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;

        let result = parse_docx_xml(xml).unwrap();
        assert_eq!(result, "Hello world\n\nSecond paragraph");
    }

    #[test]
    fn parse_multiple_runs_in_paragraph() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:t>Hello </w:t></w:r>
      <w:r><w:t>world</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;

        let result = parse_docx_xml(xml).unwrap();
        assert_eq!(result, "Hello world");
    }

    #[test]
    fn parse_entities_in_text() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:t>A &amp; B</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;

        let result = parse_docx_xml(xml).unwrap();
        assert_eq!(result, "A & B");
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

    fn docx_with_text(text: &str) -> Vec<u8> {
        let xml = format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
        );
        super::super::test_zip::zip_of(&[("word/document.xml", xml.as_bytes())])
    }

    /// SDK-2007: `word/document.xml` inflating past the budget is an error;
    /// the archive itself is a few KB.
    #[test]
    fn document_xml_past_the_budget_is_limit_exceeded() {
        let bytes = docx_with_text(&"a".repeat(2 * 1024 * 1024));
        assert!(bytes.len() < 64 * 1024, "deflate shrinks the bomb");
        match extract(&bytes, 1024) {
            Err(LoaderError::LimitExceeded { limit, .. }) => assert_eq!(limit, 1024),
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
    }

    /// Under the budget the text is unchanged.
    #[test]
    fn document_under_the_budget_extracts_unchanged() {
        let bytes = docx_with_text("Hello world");
        assert_eq!(
            extract(&bytes, DEFAULT_MAX_EXTRACTED_BYTES).unwrap(),
            "Hello world"
        );
    }
}
