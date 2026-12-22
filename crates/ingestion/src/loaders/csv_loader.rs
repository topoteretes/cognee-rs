use async_trait::async_trait;
use cognee_models::Document;

use super::{DEFAULT_MAX_EXTRACTED_BYTES, DocumentLoader, LoaderError, LoaderOutput};

/// Loader for CSV documents.
///
/// Parses the input bytes as UTF-8 CSV with headers. Each data row is
/// formatted as `"col1: val1, col2: val2, ..."` and returned as
/// [`LoaderOutput::Rows`], matching Python's `CsvDocument.py:24-25`.
///
/// The formatted rows are bounded by a per-document budget
/// (`ingestion.max_extracted_bytes`): a row repeats every header, so a wide
/// header over many tiny rows expands far past the input. Passing the budget
/// is a [`LoaderError::LimitExceeded`], never a truncation. This is a
/// Rust-only hardening: Python builds every row in memory with no bound
/// (topoteretes/cognee@351fc3274
/// `cognee/infrastructure/loaders/core/csv_loader.py:74-85`), and output under
/// the budget is unchanged.
pub struct CsvLoader {
    max_extracted_bytes: usize,
}

impl CsvLoader {
    /// A CSV loader whose formatted rows may total at most
    /// `max_extracted_bytes` (counting the `"\n\n"` cognify joins them with).
    pub fn new(max_extracted_bytes: usize) -> Self {
        Self {
            max_extracted_bytes,
        }
    }
}

impl Default for CsvLoader {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_EXTRACTED_BYTES)
    }
}

#[async_trait]
impl DocumentLoader for CsvLoader {
    fn engine_name(&self) -> &'static str {
        "csv_loader"
    }

    async fn extract(&self, bytes: &[u8], _doc: &Document) -> Result<LoaderOutput, LoaderError> {
        // Validate in place: no second copy of the input.
        let text =
            std::str::from_utf8(bytes).map_err(|e| LoaderError::InvalidUtf8(e.to_string()))?;

        let mut reader = csv::Reader::from_reader(text.as_bytes());

        let headers: Vec<String> = reader
            .headers()
            .map_err(|e| LoaderError::ExtractionFailed(e.to_string()))?
            .iter()
            .map(|h| h.to_string())
            .collect();

        if headers.is_empty() {
            return Ok(LoaderOutput::Rows(Vec::new()));
        }

        let mut rows = Vec::new();
        // Bytes of the joined text cognify builds (`rows.join("\n\n")`): each
        // row plus the separator before it.
        let mut produced: usize = 0;
        for result in reader.records() {
            let record = result.map_err(|e| LoaderError::ExtractionFailed(e.to_string()))?;
            let pairs: Vec<String> = headers
                .iter()
                .zip(record.iter())
                .map(|(col, val)| format!("{col}: {val}"))
                .collect();
            let row = pairs.join(", ");
            let separator = if rows.is_empty() { 0 } else { 2 };
            produced = produced.saturating_add(row.len() + separator);
            if produced > self.max_extracted_bytes {
                return Err(LoaderError::LimitExceeded {
                    what: "the CSV's formatted rows".to_string(),
                    limit: self.max_extracted_bytes,
                });
            }
            rows.push(row);
        }

        Ok(LoaderOutput::Rows(rows))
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

    fn test_doc() -> Document {
        Document {
            base: DataPoint::new("CsvDocument", None),
            document_type: "csv".to_string(),
            name: "test.csv".to_string(),
            raw_data_location: "file:///tmp/test.csv".to_string(),
            mime_type: "text/csv".to_string(),
            source_mime_type: None,
            extension: "csv".to_string(),
            data_id: uuid::Uuid::new_v4(),
            external_metadata: None,
        }
    }

    /// No newline translation here (SDK-1379): Python's `csv_loader` opens
    /// with `newline=""` (`csv_loader.py:77`), so CRLF only ends rows and a
    /// quoted CRLF is kept. Python 3 `csv.DictReader` on these bytes gives
    /// `{'name': 'Alice', 'note': 'x\r\ny'}` and `{'name': 'Bob', 'note': 'z'}`.
    #[tokio::test]
    async fn crlf_ends_rows_and_a_quoted_crlf_is_kept() {
        let csv_data = b"name,note\r\nAlice,\"x\r\ny\"\r\nBob,z\r\n";
        match CsvLoader::default()
            .extract(csv_data, &test_doc())
            .await
            .unwrap()
        {
            LoaderOutput::Rows(rows) => {
                assert_eq!(
                    rows,
                    vec!["name: Alice, note: x\r\ny", "name: Bob, note: z"]
                );
            }
            other => panic!("expected LoaderOutput::Rows, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn basic_csv() {
        let csv_data = b"name,age,city\nAlice,30,NYC\nBob,25,LA\n";
        let loader = CsvLoader::default();
        let result = loader
            .extract(csv_data, &test_doc())
            .await
            .expect("should succeed");
        match result {
            LoaderOutput::Rows(rows) => {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0], "name: Alice, age: 30, city: NYC");
                assert_eq!(rows[1], "name: Bob, age: 25, city: LA");
            }
            other => panic!("expected Rows, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn headers_only() {
        let csv_data = b"name,age,city\n";
        let loader = CsvLoader::default();
        let result = loader
            .extract(csv_data, &test_doc())
            .await
            .expect("should succeed");
        match result {
            LoaderOutput::Rows(rows) => {
                assert!(rows.is_empty(), "no data rows expected");
            }
            other => panic!("expected Rows, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn special_characters() {
        let csv_data = b"col\nvalue with \"quotes\"\n\"commas, here\"\n";
        let loader = CsvLoader::default();
        let result = loader
            .extract(csv_data, &test_doc())
            .await
            .expect("should succeed");
        match result {
            LoaderOutput::Rows(rows) => {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0], "col: value with \"quotes\"");
                assert_eq!(rows[1], "col: commas, here");
            }
            other => panic!("expected Rows, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_utf8() {
        let loader = CsvLoader::default();
        let result = loader.extract(&[0xFF, 0xFE, 0x00], &test_doc()).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, LoaderError::InvalidUtf8(_)),
            "expected InvalidUtf8 error, got {err:?}"
        );
    }

    #[tokio::test]
    async fn empty_input() {
        let loader = CsvLoader::default();
        let result = loader
            .extract(b"", &test_doc())
            .await
            .expect("should succeed");
        match result {
            LoaderOutput::Rows(rows) => {
                assert!(rows.is_empty());
            }
            other => panic!("expected Rows, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn engine_name_matches() {
        assert_eq!(CsvLoader::default().engine_name(), "csv_loader");
    }

    /// SDK-2007: a wide header over many one-byte rows expands each input row
    /// into a full copy of the header. Past the budget it is an error, not a
    /// truncation, so no unbounded `Rows` reaches cognify's join.
    #[tokio::test]
    async fn rows_past_the_extraction_budget_are_an_error() {
        let header = "h".repeat(512);
        let mut csv_data = format!("{header}\n");
        for _ in 0..64 {
            csv_data.push_str("x\n");
        }
        // 64 rows of 515 bytes each (plus separators) dwarf a 4 KiB budget,
        // though the input itself is under 1 KiB.
        let loader = CsvLoader::new(4096);
        match loader.extract(csv_data.as_bytes(), &test_doc()).await {
            Err(LoaderError::LimitExceeded { limit, .. }) => assert_eq!(limit, 4096),
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
    }

    /// The budget counts exactly what `rows.join("\n\n")` holds: output that
    /// fills it to the byte is accepted unchanged.
    #[tokio::test]
    async fn rows_exactly_at_the_budget_are_kept() {
        let csv_data = b"a,b\n1,2\n3,4\n";
        // "a: 1, b: 2" + "\n\n" + "a: 3, b: 4" = 22 bytes.
        match CsvLoader::new(22)
            .extract(csv_data, &test_doc())
            .await
            .unwrap()
        {
            LoaderOutput::Rows(rows) => assert_eq!(rows, vec!["a: 1, b: 2", "a: 3, b: 4"]),
            other => panic!("expected Rows, got {other:?}"),
        }
        assert!(matches!(
            CsvLoader::new(21).extract(csv_data, &test_doc()).await,
            Err(LoaderError::LimitExceeded { .. })
        ));
    }
}
