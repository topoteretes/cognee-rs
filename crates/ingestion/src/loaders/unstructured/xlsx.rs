//! XLSX/XLS/ODS spreadsheet text extraction via `calamine`.
//!
//! Iterates all sheets and rows, formatting cell values as
//! comma-separated strings. Non-empty rows are joined with `"\n\n"`
//! to match the Python unstructured output format.

use std::io::Cursor;

use calamine::{Data, Reader, open_workbook_auto_from_rs};

use super::super::LoaderError;

/// Extract text from an XLSX, XLS, or ODS spreadsheet.
///
/// An xlsx or ods is a ZIP archive that calamine decompresses itself, so its
/// reads cannot be wrapped in a budget. Instead the uncompressed sizes the
/// archive declares are summed first and checked against
/// `max_extracted_bytes` ([`check_declared_size`]).
pub(crate) fn extract(bytes: &[u8], max_extracted_bytes: usize) -> Result<String, LoaderError> {
    check_declared_size(bytes, max_extracted_bytes)?;
    let cursor = Cursor::new(bytes);
    let mut workbook = open_workbook_auto_from_rs(cursor)
        .map_err(|e| LoaderError::ExtractionFailed(format!("Failed to open spreadsheet: {e}")))?;

    let sheet_names: Vec<String> = workbook.sheet_names().to_vec();
    let mut elements: Vec<String> = Vec::new();

    for name in &sheet_names {
        let range = workbook.worksheet_range(name).map_err(|e| {
            LoaderError::ExtractionFailed(format!("Failed to read sheet '{name}': {e}"))
        })?;

        for row in range.rows() {
            let cells: Vec<String> = row
                .iter()
                .map(|cell| match cell {
                    Data::Empty => String::new(),
                    Data::String(s) => s.clone(),
                    Data::Int(i) => i.to_string(),
                    Data::Float(f) => f.to_string(),
                    Data::Bool(b) => b.to_string(),
                    Data::Error(e) => format!("#ERR:{e:?}"),
                    Data::DateTime(dt) => dt.to_string(),
                    Data::DateTimeIso(s) => s.clone(),
                    Data::DurationIso(s) => s.clone(),
                })
                .collect();

            let row_text = cells.join(", ").trim().to_string();
            if !row_text.is_empty() {
                elements.push(row_text);
            }
        }
    }

    Ok(elements.join("\n\n"))
}

/// Reject a ZIP-based spreadsheet (xlsx, ods) whose entries declare more than
/// `max_extracted_bytes` of uncompressed data in total, before calamine
/// inflates any of it. Rust-only hardening; Python applies no such cap
/// (topoteretes/cognee@351fc3274
/// `cognee/infrastructure/loaders/external/unstructured_loader.py:95-120`).
///
/// **Best effort: declared sizes can lie.** They are the central directory's
/// `uncompressed_size` fields, written by whoever made the file, and calamine
/// (on its own `zip` version) does not hold an entry to its declared size. So
/// this stops an honest bomb — a small file that truthfully declares
/// gigabytes — but not one that under-declares. Bytes that are not a ZIP at
/// all (an `.xls`, which is CFB/OLE) are left to calamine unchecked.
fn check_declared_size(bytes: &[u8], max_extracted_bytes: usize) -> Result<(), LoaderError> {
    let Ok(mut archive) = zip::ZipArchive::new(Cursor::new(bytes)) else {
        return Ok(());
    };
    let limit = u64::try_from(max_extracted_bytes).unwrap_or(u64::MAX);
    let mut declared: u64 = 0;
    for index in 0..archive.len() {
        // An entry whose header cannot be read is calamine's error to report.
        let Ok(entry) = archive.by_index_raw(index) else {
            continue;
        };
        declared = declared.saturating_add(entry.size());
        if declared > limit {
            return Err(LoaderError::LimitExceeded {
                what: "the spreadsheet's declared uncompressed size".to_string(),
                limit: max_extracted_bytes,
            });
        }
    }
    Ok(())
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
    fn invalid_bytes_returns_error() {
        let result = extract(b"not a valid spreadsheet", DEFAULT_MAX_EXTRACTED_BYTES);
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

    /// SDK-2007: a ZIP spreadsheet whose entries declare more than the budget
    /// is rejected before calamine opens it.
    #[test]
    fn declared_size_past_the_budget_is_limit_exceeded() {
        let big = vec![b'a'; 2 * 1024 * 1024];
        let bytes = super::super::test_zip::zip_of(&[("xl/worksheets/sheet1.xml", &big)]);
        match extract(&bytes, 1024) {
            Err(LoaderError::LimitExceeded { limit, .. }) => assert_eq!(limit, 1024),
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
    }

    /// Bytes that are not a ZIP (an `.xls` is CFB/OLE) are left to calamine.
    #[test]
    fn non_zip_bytes_pass_the_declared_size_check() {
        assert!(check_declared_size(b"\xD0\xCF\x11\xE0 not a zip", 1).is_ok());
        assert!(check_declared_size(&super::super::test_zip::zip_of(&[("a", b"abc")]), 3).is_ok());
    }
}
