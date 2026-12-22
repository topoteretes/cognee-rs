use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::Data;
use crate::DataPoint;
use crate::has_datapoint::HasDataPoint;

/// A classified document derived from a Data item.
///
/// Mirrors the Python `Document` class hierarchy. In Python, each document type
/// is a separate class (TextDocument, PdfDocument, etc.). In Rust we use a single
/// struct with a `document_type` field and the `base.data_type` discriminator
/// set to the class name (e.g. "TextDocument", "PdfDocument").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    /// DataPoint base — carries id, timestamps, metadata, data_type discriminator.
    #[serde(flatten)]
    pub base: DataPoint,
    /// Document type category: "text", "pdf", "csv", "html", "image", "audio", "unstructured", "dlt_row".
    pub document_type: String,
    pub name: String,
    pub raw_data_location: String,
    /// The stored text's mime type (`Data.mime_type`): `text/plain` for every
    /// text upload.
    pub mime_type: String,
    /// The uploaded file's mime type (`Data.original_mime_type`), Python's
    /// `Document.source_mime_type` (`Document.py`, e9942d7bc, Python SDK-2015).
    /// Stored on the document node as Python stores it, `null` when the row
    /// has none. A document node written before the field existed reads back
    /// with `None`: serde already reads a missing `Option` key as `None`, and
    /// `#[serde(default)]` only makes that explicit.
    #[serde(default)]
    pub source_mime_type: Option<String>,
    pub extension: String,
    /// Reference back to the source Data record.
    pub data_id: Uuid,
    /// Pretty-printed external metadata JSON, if any.
    pub external_metadata: Option<String>,
}

impl Document {
    /// The document's display name, as Python's chunkers stamp it on
    /// `DocumentChunk.document_name`: `name or basename(raw_data_location)`
    /// (`TextChunker.py:19`). The location is split on `\` as well as `/`,
    /// so a Windows path also yields its file name.
    pub fn display_name(&self) -> &str {
        if !self.name.is_empty() {
            return &self.name;
        }
        self.raw_data_location
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(self.raw_data_location.as_str())
    }
}

/// Map a file extension to a document type string, returning `None` for
/// an extension the table does not list.
///
/// Public wrapper over the internal [`extension_to_doc_type`] mapping, the
/// extension → document-type table that [`classify_documents`] uses at cognify
/// time. `None` means "not in the table", not "unsupported":
/// [`classify_documents`] reads such an item as text
/// ([`FALLBACK_DOC_TYPE`]), as Python does. At ADD time the ingestion pipeline
/// routes by sniffed content type instead and consults this table only for
/// the office (`unstructured`) formats.
pub fn doc_type_for_extension(ext: &str) -> Option<&'static str> {
    extension_to_doc_type(ext)
}

/// The document type of an item whose extension the table does not list
/// (or that has none): plain text, read by the strict UTF-8 text loader.
///
/// Python's `document_class_for` ends with
/// `EXTENSION_TO_DOCUMENT_CLASS.get(extension, TextDocument)`
/// (`cognee/tasks/documents/classify_documents.py:130-131`), and
/// `TextDocument.read` opens the file with `encoding="utf-8"` in strict mode,
/// so bytes that are not UTF-8 fail that one item there as they do here.
pub const FALLBACK_DOC_TYPE: &str = "text";

/// Whether `data` is a binary row an earlier Rust `add` stored without a
/// loader, which cognify skips rather than reading as text.
///
/// Two shapes, both of which no current `add` writes:
///
/// * **v0.1.0 to v0.2.0 raw blobs.** A file whose document type was text
///   (an extension the table then mapped to text, `txt`, or none it listed,
///   or none at all) and whose bytes were not UTF-8 was stored verbatim as
///   `text_<content_hash>.bin`, keeping its own extension (`zip`, `exe`,
///   `mp4`, `bin`, none, and also `txt`, `md`, `json`, `xml`, `yaml`, which
///   the table lists as text today). Removed by SDK-1039 P20, which routes by
///   sniffed content and refuses bytes no loader claims. No other document
///   type (pdf, csv, office, image, audio, html) was ever stored this way.
/// * **URL fetches typed `bin`.** A fetched `image/*` or `audio/*` body whose
///   subtype the URL resolver did not map (TIFF, BMP, FLAC, ...) was stored
///   verbatim with extension `bin`: as `text_placeholder.bin` up to v0.2.0,
///   as `fetched_<content_hash>.bin` after it. Since SDK-1694 O10 the
///   resolver maps such a body to its real type or refuses it.
///
/// The rule needs one of those stored names (the last segment of
/// `raw_data_location`, with a hex hash) together with an extension of a
/// text document type: one the table does not list, or, for the
/// `text_<hash>.bin` raw blobs only, one it lists as text. A row any current `add` or Python writes has neither
/// name: text is stored as `text_<hash>.txt`, a fetched page as
/// `text_<hash>.html` then `.txt`, another fetch as
/// `fetched_<hash>.<listed extension>`, and Python stores loader text as
/// `text_<hash>.txt`. Python has no such rows, so it has no counterpart for
/// the skip: its `TextDocument` would read one and fail on the bytes.
pub fn is_legacy_binary_row(data: &Data) -> bool {
    if is_dlt_sourced(&data.external_metadata) {
        return false;
    }
    let doc_type = extension_to_doc_type(&data.extension);
    if !matches!(doc_type, None | Some("text")) {
        return false;
    }
    let location = data.raw_data_location.trim_end_matches('/');
    let name = location.rsplit(['/', '\\']).next().unwrap_or(location);
    let Some(stem) = name.strip_suffix(".bin") else {
        return false;
    };
    let is_hash = |hash: &str| hash.len() >= 32 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    if stem.strip_prefix("text_").is_some_and(is_hash) {
        // A raw blob: any text-typed extension, listed or not.
        return true;
    }
    // A URL fetch typed `bin`: never a listed extension.
    doc_type.is_none()
        && (stem == "text_placeholder" || stem.strip_prefix("fetched_").is_some_and(is_hash))
}

/// Map a file extension to a document type string, or `None` when the
/// extension is not in the table.
///
/// Matches the 39-entry `EXTENSION_TO_DOCUMENT_CLASS` mapping in the Python SDK
/// (`cognee/tasks/documents/classify_documents.py`).
fn extension_to_doc_type(ext: &str) -> Option<&'static str> {
    match ext.to_lowercase().as_str() {
        "pdf" => Some("pdf"),
        "txt" => Some("text"),
        // Python maps these to TextDocument explicitly
        // (classify_documents.py:26-29).
        "md" | "json" | "xml" | "yaml" => Some("text"),
        "csv" => Some("csv"),
        "docx" | "doc" | "odt" | "xls" | "xlsx" | "ppt" | "pptx" | "odp" | "ods" => {
            Some("unstructured")
        }
        "png" | "dwg" | "xcf" | "jpg" | "jpx" | "apng" | "gif" | "webp" | "cr2" | "tif" | "bmp"
        | "jxr" | "psd" | "ico" | "heic" | "avif" => Some("image"),
        "aac" | "mid" | "mp3" | "m4a" | "ogg" | "flac" | "wav" | "amr" | "aiff" => Some("audio"),
        // HTML — handled by the BeautifulSoup-equivalent loader. Note: Python's
        // `EXTENSION_TO_DOCUMENT_CLASS` has no `html` entry because its
        // BeautifulSoupLoader runs at add-time and stores extracted text as a
        // TextDocument. Rust runs loaders at cognify-time keyed on
        // `document_type`, so we classify html/htm to a dedicated "html"
        // document type while keeping the `TextDocument` class discriminator
        // (see `doc_type_to_class_name`) for cross-SDK DB parity.
        "html" | "htm" => Some("html"),
        _ => None,
    }
}

/// Return the `data_type` discriminator (Python class name) for a document type.
fn doc_type_to_class_name(doc_type: &str) -> &'static str {
    match doc_type {
        "text" => "TextDocument",
        "pdf" => "PdfDocument",
        "csv" => "CsvDocument",
        "image" => "ImageDocument",
        "audio" => "AudioDocument",
        // HTML content becomes text; Python stores it as a TextDocument, so we
        // match that node `data_type` for cross-SDK graph parity.
        "html" => "TextDocument",
        "unstructured" => "UnstructuredDocument",
        "dlt_row" => "DltRowDocument",
        _ => "Document",
    }
}

/// Check whether the `external_metadata` JSON indicates a DLT source.
///
/// Mirrors Python `cognee/tasks/ingestion/dlt_utils.py:is_dlt_sourced`.
fn is_dlt_sourced(external_metadata: &Option<String>) -> bool {
    external_metadata
        .as_ref()
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .map(|v| metadata_value_is_dlt_sourced(&v))
        .unwrap_or(false)
}

fn metadata_value_is_dlt_sourced(value: &serde_json::Value) -> bool {
    value
        .get("source")
        .and_then(|source| source.as_str())
        .map(|source| source == "dlt")
        .unwrap_or(false)
        // Rows written before SDK-1039 P19 nested an item's metadata here when
        // it clashed with the Rust-only URL keys; nothing writes it any more.
        || value
            .get("data_item_external_metadata")
            .map(metadata_value_is_dlt_sourced)
            .unwrap_or(false)
}

/// Classify Data items into Documents based on file extension.
///
/// Mirrors the Python `classify_documents` function and returns one
/// `Document` per item, in input order. DLT-sourced items are classified as
/// `DltRowDocument`; all others use the extension-to-document-type mapping.
/// `md`/`json`/`xml`/`yaml` map to text as they do in Python, and so does an
/// extension the table does not list, or none at all ([`FALLBACK_DOC_TYPE`]):
/// Python's `document_class_for` falls back to `TextDocument`
/// (`classify_documents.py:130-131`). Source-code files are kept out of this
/// pipeline by their `system_metadata.source == "code"` stamp, which cognify
/// routes ahead of classification, not by their extension.
pub fn classify_documents(data_items: &[Data]) -> Vec<Document> {
    data_items
        .iter()
        .map(|data| {
            // DLT detection takes priority
            let doc_type = if is_dlt_sourced(&data.external_metadata) {
                "dlt_row"
            } else {
                extension_to_doc_type(&data.extension).unwrap_or(FALLBACK_DOC_TYPE)
            };

            let class_name = doc_type_to_class_name(doc_type);
            let mut base = DataPoint::new(class_name, None);
            base.id = data.id; // use Data's deterministic ID
            // Port of classify_documents.py:144-146 — coalesce None to 0.5.
            base.importance_weight = Some(data.importance_weight.unwrap_or(0.5));
            base.set_metadata("index_fields", json!(["name"]));
            // The data item's content hash, Python's `source_content_hash` on
            // the document node: `run_tasks_base._extract_content_hash` reads
            // `Data.content_hash` off the classify task's input and the
            // provenance stamp writes it on every Document it yields
            // (`run_tasks_base.py:132-147,203`). Chunks and summaries copy it
            // from here, as Python's stamp propagates it down the pipeline.
            if !data.content_hash.is_empty() {
                base.source_content_hash = Some(data.content_hash.clone());
            }

            // Python: `json.dumps(data_item.external_metadata, indent=4)`
            // (`classify_documents.py:171`). A row without metadata reads as
            // `{}`; text that is not JSON is passed through.
            let formatted_metadata = match data.external_metadata.as_deref() {
                None => Some(python_json_dumps_indent4(&json!({}))),
                Some(text) => serde_json::from_str::<serde_json::Value>(text)
                    .ok()
                    .map(|v| python_json_dumps_indent4(&v)),
            };

            let mut doc = Document {
                base,
                document_type: doc_type.to_string(),
                name: data.name.clone(),
                raw_data_location: data.raw_data_location.clone(),
                mime_type: data.mime_type.clone(),
                // Python: `source_mime_type=data_item.original_mime_type`
                // (`classify_documents.py:171`).
                source_mime_type: data.original_mime_type.clone(),
                extension: data.extension.clone(),
                data_id: data.id,
                external_metadata: formatted_metadata.or_else(|| data.external_metadata.clone()),
            };

            // update_node_set: parse external_metadata for node_set array
            // Mirrors Python cognee/tasks/documents/classify_documents.py:update_node_set()
            if let Some(node_set_value) =
                node_set_value(doc.external_metadata.as_deref(), data.node_set.as_deref())
                && let Some(node_set_array) = node_set_value.as_array()
            {
                // Build NodeSet-like JSON values with deterministic IDs
                // Python: NodeSet(id=generate_node_id(f"NodeSet:{name}"), name=name)
                let node_set_values: Vec<serde_json::Value> = node_set_array
                    .iter()
                    .filter_map(|v| {
                        let name = v.as_str()?;
                        let key = format!("NodeSet:{name}")
                            .to_lowercase()
                            .replace(' ', "_")
                            .replace('\'', "");
                        let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, key.as_bytes());
                        Some(json!({
                            "id": id.to_string(),
                            "name": name,
                            "type": "NodeSet"
                        }))
                    })
                    .collect();

                if !node_set_values.is_empty() {
                    // source_node_set = comma-separated names (Python: ", ".join(node_set))
                    let names: Vec<&str> =
                        node_set_array.iter().filter_map(|v| v.as_str()).collect();
                    doc.base.source_node_set = Some(names.join(", "));
                    doc.base.belongs_to_set = Some(node_set_values);
                }
            }

            doc
        })
        .collect()
}

/// The `node_set` value a document is tagged from: the `node_set` key of its
/// `external_metadata` when the metadata is a JSON object carrying that key
/// (whatever it holds — Python reads only that key), else the `Data.node_set`
/// column.
///
/// The column fallback has no Python counterpart. Before SDK-1129 the Rust
/// `add` wrote the node set to the column only, so every row ingested with a
/// node set until then has the column and no metadata key; without the
/// fallback those rows would stay untagged until a re-add. That legacy shape
/// includes metadata that is not a JSON object at all: the old
/// `merge_external_metadata` stored a `DataItem`'s metadata text verbatim
/// (`"crm export"`, `"[1,2]"`, `"null"`) when there was no URL metadata, so
/// the column is the only place such a row's node set lives. The fallback
/// therefore applies whenever the metadata carries no `node_set` key —
/// absent, not JSON, not an object, or an object without the key.
///
/// Parity is unaffected: Python always writes `node_set` inside a dict
/// metadata (`ext_metadata["node_set"] = ...`), so it never produces a row
/// with a set column and non-object metadata, and a row carrying the key
/// behaves exactly as in Python — the key wins whenever it is present, even
/// when it holds `null` or a malformed value.
fn node_set_value(
    external_metadata: Option<&str>,
    node_set_column: Option<&str>,
) -> Option<serde_json::Value> {
    let from_key = external_metadata
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| match v {
            serde_json::Value::Object(mut object) => object.remove("node_set"),
            _ => None,
        });
    from_key.or_else(|| node_set_column.and_then(|c| serde_json::from_str(c).ok()))
}

impl HasDataPoint for Document {
    fn data_point(&self) -> &DataPoint {
        &self.base
    }
    fn data_point_mut(&mut self) -> &mut DataPoint {
        &mut self.base
    }
    // for_each_child_mut: default no-op — Document has no nested
    // DataPoint-bearing fields (links to its source `Data` by `data_id: Uuid`).
}

/// `json.dumps(value, indent=4)` as Python writes it: four-space indent,
/// `", "`-free item separators, `": "` key separators, non-ASCII escaped as
/// `\uXXXX` (`ensure_ascii=True`), key order as inserted.
fn python_json_dumps_indent4(value: &serde_json::Value) -> String {
    use serde::Serialize;
    use serde_json::ser::{Formatter, PrettyFormatter};

    struct AsciiPretty(PrettyFormatter<'static>);

    impl Formatter for AsciiPretty {
        fn begin_array<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
            self.0.begin_array(w)
        }
        fn end_array<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
            self.0.end_array(w)
        }
        fn begin_array_value<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            first: bool,
        ) -> std::io::Result<()> {
            self.0.begin_array_value(w, first)
        }
        fn end_array_value<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
        ) -> std::io::Result<()> {
            self.0.end_array_value(w)
        }
        fn begin_object<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
            self.0.begin_object(w)
        }
        fn end_object<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
            self.0.end_object(w)
        }
        fn begin_object_key<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            first: bool,
        ) -> std::io::Result<()> {
            self.0.begin_object_key(w, first)
        }
        fn begin_object_value<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
        ) -> std::io::Result<()> {
            self.0.begin_object_value(w)
        }
        fn end_object_value<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
        ) -> std::io::Result<()> {
            self.0.end_object_value(w)
        }
        fn write_string_fragment<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            fragment: &str,
        ) -> std::io::Result<()> {
            write_ascii_fragment(w, fragment)
        }
    }

    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(
        &mut out,
        AsciiPretty(PrettyFormatter::with_indent(b"    ")),
    );
    if value.serialize(&mut serializer).is_err() {
        return value.to_string();
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

/// A string fragment as Python's `ensure_ascii=True` writes it: characters
/// outside printable ASCII escaped as `\uXXXX` UTF-16 units. Python's
/// `ESCAPE_ASCII` (`[^\ -~]`) also escapes DEL (`\u007f`); serde_json escapes
/// the other control characters before a fragment reaches here.
fn write_ascii_fragment<W: ?Sized + std::io::Write>(
    w: &mut W,
    fragment: &str,
) -> std::io::Result<()> {
    let mut buf = [0u16; 2];
    for ch in fragment.chars() {
        if ch.is_ascii() && ch != '\u{7f}' {
            w.write_all(&[ch as u8])?;
        } else {
            for unit in ch.encode_utf16(&mut buf) {
                write!(w, "\\u{unit:04x}")?;
            }
        }
    }
    Ok(())
}

/// `json.dumps(value)` as Python writes it: one line, `", "` item and `": "`
/// key separators, non-ASCII escaped as `\uXXXX` (`ensure_ascii=True`), key
/// order as inserted.
fn python_json_dumps(value: &serde_json::Value) -> String {
    use serde::Serialize;
    use serde_json::ser::Formatter;

    struct PythonCompact;

    impl Formatter for PythonCompact {
        fn begin_array_value<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            first: bool,
        ) -> std::io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_key<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            first: bool,
        ) -> std::io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_value<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
        ) -> std::io::Result<()> {
            w.write_all(b": ")
        }
        fn write_string_fragment<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            fragment: &str,
        ) -> std::io::Result<()> {
            write_ascii_fragment(w, fragment)
        }
    }

    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, PythonCompact);
    if value.serialize(&mut serializer).is_err() {
        return value.to_string();
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

/// A document's `external_metadata` as its chunks carry it: the compact JSON
/// text of a non-empty object, `None` for anything else (empty, not an
/// object, not JSON).
///
/// Port of Python's `normalize_external_metadata`
/// (`cognee/modules/chunking/external_metadata.py`), which
/// `DocumentChunk._inherit_document_external_metadata` applies to the parent
/// document's `external_metadata` on every chunk: `json.loads` the text, then
/// `json.dumps` it back, so the chunk carries Python's one-line rendering, not
/// the document's `indent=4` one.
pub fn normalize_external_metadata(value: Option<&str>) -> Option<String> {
    let text = value?;
    if text.trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(text).ok()? {
        serde_json::Value::Object(map) if !map.is_empty() => {
            Some(python_json_dumps(&serde_json::Value::Object(map)))
        }
        _ => None,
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

    fn make_data(mime_type: &str, extension: &str) -> Data {
        Data::builder(
            Uuid::new_v4(),
            format!("test.{extension}"),
            "/storage/test",
            "text://test",
            extension,
            mime_type,
            "hash123",
            Uuid::new_v4(),
        )
        .build()
    }

    fn make_data_with_metadata(mime_type: &str, extension: &str, metadata: &str) -> Data {
        Data::builder(
            Uuid::new_v4(),
            format!("test.{extension}"),
            "/storage/test",
            "text://test",
            extension,
            mime_type,
            "hash123",
            Uuid::new_v4(),
        )
        .external_metadata(metadata)
        .build()
    }

    fn make_data_with_importance(
        mime_type: &str,
        extension: &str,
        importance_weight: Option<f64>,
    ) -> Data {
        let mut builder = Data::builder(
            Uuid::new_v4(),
            format!("test.{extension}"),
            "/storage/test",
            "text://test",
            extension,
            mime_type,
            "hash123",
            Uuid::new_v4(),
        );
        if let Some(w) = importance_weight {
            builder = builder.importance_weight(w);
        }
        builder.build()
    }

    // ----- Extension-based classification tests -----

    #[test]
    fn classify_documents_propagates_importance_weight() {
        let data = vec![make_data_with_importance("text/plain", "txt", Some(0.9))];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].base.importance_weight, Some(0.9));
    }

    #[test]
    fn classify_documents_coalesces_none_importance_weight_to_default() {
        let data = vec![make_data_with_importance("text/plain", "txt", None)];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].base.importance_weight, Some(0.5));
    }

    #[test]
    fn classifies_text_plain() {
        let data = vec![make_data("text/plain", "txt")];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "text");
        assert_eq!(docs[0].base.data_type, "TextDocument");
        assert_eq!(docs[0].mime_type, "text/plain");
        assert_eq!(docs[0].data_id, data[0].id);
        assert_eq!(docs[0].base.id, data[0].id);
        assert_eq!(docs[0].base.data_type, "TextDocument");
        assert_eq!(
            docs[0].base.get_metadata("index_fields"),
            Some(&serde_json::json!(["name"]))
        );
    }

    #[test]
    fn classifies_fetched_url_page_as_text_document() {
        let data = vec![
            Data::builder(
                Uuid::new_v4(),
                "text_hash",
                "file:///storage/text_hash.txt",
                "file:///storage/text_hash.html",
                "txt",
                "text/plain",
                "hash123",
                Uuid::new_v4(),
            )
            .original_extension("txt")
            .original_mime_type("text/plain")
            .loader_engine("text_loader")
            .external_metadata(r#"{"_cognee":{"source_uri":"https://example.test"}}"#)
            .build(),
        ];

        let docs = classify_documents(&data);

        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "text");
        assert_eq!(docs[0].base.data_type, "TextDocument");
        assert_eq!(docs[0].extension, "txt");
        assert_eq!(docs[0].mime_type, "text/plain");
    }

    /// Python's `test_a_document_keeps_its_uploaded_files_mime_type`
    /// (e9942d7bc): a `.md` upload is stored as `text/plain` text, and the
    /// document keeps the uploaded file's type as `source_mime_type`.
    #[test]
    fn a_document_keeps_its_uploaded_files_mime_type() {
        let markdown = Data::builder(
            Uuid::new_v4(),
            "notes",
            "file:///storage/notes.txt",
            "file:///storage/notes.md",
            "txt",
            "text/plain",
            "hash123",
            Uuid::new_v4(),
        )
        .original_mime_type("text/markdown")
        .build();
        let legacy = make_data("text/plain", "txt");

        let docs = classify_documents(&[markdown, legacy]);

        assert_eq!(docs[0].mime_type, "text/plain");
        assert_eq!(docs[0].source_mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(docs[1].source_mime_type, None, "a row without one");
    }

    #[test]
    fn classifies_pdf() {
        let data = vec![make_data("application/pdf", "pdf")];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "pdf");
        assert_eq!(docs[0].base.data_type, "PdfDocument");
    }

    #[test]
    fn classifies_csv() {
        let data = vec![make_data("text/csv", "csv")];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "csv");
        assert_eq!(docs[0].base.data_type, "CsvDocument");
    }

    #[test]
    fn classifies_image_extensions() {
        for ext in &[
            "png", "dwg", "xcf", "jpg", "jpx", "apng", "gif", "webp", "cr2", "tif", "bmp", "jxr",
            "psd", "ico", "heic", "avif",
        ] {
            let data = vec![make_data(&format!("image/{ext}"), ext)];
            let docs = classify_documents(&data);
            assert_eq!(docs.len(), 1, "failed for extension: {ext}");
            assert_eq!(
                docs[0].document_type, "image",
                "failed for extension: {ext}"
            );
            assert_eq!(
                docs[0].base.data_type, "ImageDocument",
                "failed for extension: {ext}"
            );
        }
    }

    #[test]
    fn classifies_audio_extensions() {
        for ext in &[
            "aac", "mid", "mp3", "m4a", "ogg", "flac", "wav", "amr", "aiff",
        ] {
            let data = vec![make_data(&format!("audio/{ext}"), ext)];
            let docs = classify_documents(&data);
            assert_eq!(docs.len(), 1, "failed for extension: {ext}");
            assert_eq!(
                docs[0].document_type, "audio",
                "failed for extension: {ext}"
            );
            assert_eq!(
                docs[0].base.data_type, "AudioDocument",
                "failed for extension: {ext}"
            );
        }
    }

    #[test]
    fn classifies_unstructured_extensions() {
        for ext in &[
            "docx", "doc", "odt", "xls", "xlsx", "ppt", "pptx", "odp", "ods",
        ] {
            let data = vec![make_data("application/octet-stream", ext)];
            let docs = classify_documents(&data);
            assert_eq!(docs.len(), 1, "failed for extension: {ext}");
            assert_eq!(
                docs[0].document_type, "unstructured",
                "failed for extension: {ext}"
            );
            assert_eq!(
                docs[0].base.data_type, "UnstructuredDocument",
                "failed for extension: {ext}"
            );
        }
    }

    #[test]
    fn classifies_html_extensions() {
        for ext in &["html", "htm"] {
            let data = vec![make_data("text/html", ext)];
            let docs = classify_documents(&data);
            assert_eq!(docs.len(), 1, "failed for extension: {ext}");
            assert_eq!(docs[0].document_type, "html", "failed for extension: {ext}");
            // Cross-SDK parity: Python's BeautifulSoupLoader produces a
            // TextDocument, so HTML documents carry the TextDocument data_type.
            assert_eq!(
                docs[0].base.data_type, "TextDocument",
                "failed for extension: {ext}"
            );
        }
    }

    // ----- Unknown extensions are read as text (Python's fallback) -----

    /// Python: `EXTENSION_TO_DOCUMENT_CLASS.get(extension, TextDocument)`
    /// (`classify_documents.py:131`).
    #[test]
    fn unknown_extensions_classify_as_text() {
        let data = vec![make_data("application/octet-stream", "xyz")];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, FALLBACK_DOC_TYPE);
        assert_eq!(docs[0].base.data_type, "TextDocument");
        assert_eq!(docs[0].extension, "xyz", "the item keeps its extension");
        assert_eq!(docs[0].mime_type, "application/octet-stream");
    }

    /// Python lower-cases `data_item.extension or ""`, so a missing extension
    /// is an unknown one too.
    #[test]
    fn an_item_without_an_extension_classifies_as_text() {
        let docs = classify_documents(&[make_data("text/plain", "")]);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "text");
        assert_eq!(docs[0].base.data_type, "TextDocument");
    }

    /// A code file reaches classification only without its
    /// `system_metadata.source == "code"` stamp (cognify routes a stamped one
    /// first), and Python then reads it as text, extension or not.
    #[test]
    fn source_code_extensions_classify_as_text() {
        for ext in &["py", "rs", "js", "ts", "c", "cpp", "go", "java", "rb", "sh"] {
            let docs = classify_documents(&[make_data("text/plain", ext)]);
            assert_eq!(docs.len(), 1, "extension .{ext}");
            assert_eq!(docs[0].document_type, "text", "extension .{ext}");
            assert_eq!(docs[0].base.data_type, "TextDocument", "extension .{ext}");
        }
    }

    #[test]
    fn the_table_still_reports_an_unlisted_extension_as_none() {
        assert_eq!(doc_type_for_extension("xyz"), None);
        assert_eq!(doc_type_for_extension(""), None);
        assert_eq!(doc_type_for_extension("docx"), Some("unstructured"));
    }

    // ----- Legacy binary rows -----

    fn row_at(extension: &str, location: &str) -> Data {
        let mut data = make_data("application/octet-stream", extension);
        data.raw_data_location = location.to_string();
        data
    }

    #[test]
    fn legacy_binary_rows_are_recognised_by_stored_name_and_extension() {
        let hash = "0123456789abcdef0123456789abcdef";
        for (extension, location) in [
            // v0.1.0..v0.2.0 raw blobs, whatever their own extension,
            // including the ones the table lists as text.
            ("zip", format!("text_{hash}.bin")),
            ("txt", format!("text_{hash}.bin")),
            ("MD", format!("text_{hash}.bin")),
            ("json", format!("text_{hash}.bin")),
            ("", format!("/data/.cognee_data/text_{hash}.bin")),
            ("bin", format!("file:///srv/data/text_{hash}.bin")),
            // URL fetches typed `bin`, both names.
            ("bin", "text_placeholder.bin".to_string()),
            ("bin", format!("fetched_{hash}.bin")),
        ] {
            assert!(
                is_legacy_binary_row(&row_at(extension, &location)),
                "{extension} at {location}"
            );
        }
    }

    #[test]
    fn other_rows_are_not_legacy_binary_rows() {
        let hash = "0123456789abcdef0123456789abcdef";
        for (extension, location) in [
            // A listed extension of another type is never skipped, and a
            // URL name never with a listed extension.
            ("pdf", format!("text_{hash}.bin")),
            ("docx", format!("text_{hash}.bin")),
            ("html", format!("text_{hash}.bin")),
            ("png", format!("fetched_{hash}.bin")),
            ("txt", format!("fetched_{hash}.bin")),
            ("txt", "text_placeholder.bin".to_string()),
            // Current names.
            ("xyz", format!("text_{hash}.txt")),
            ("bin", format!("fetched_{hash}.tif")),
            ("bin", format!("{hash}/upload.bin")),
            // Not a hash.
            ("bin", "text_notes.bin".to_string()),
            ("bin", "fetched_.bin".to_string()),
            (
                "bin",
                "my_text_0123456789abcdef0123456789abcdef.bin".to_string(),
            ),
        ] {
            assert!(
                !is_legacy_binary_row(&row_at(extension, &location)),
                "{extension} at {location}"
            );
        }
        // A DLT row is a `dlt_row` whatever its name.
        let mut dlt =
            make_data_with_metadata("application/octet-stream", "bin", r#"{"source": "dlt"}"#);
        dlt.raw_data_location = format!("text_{hash}.bin");
        assert!(!is_legacy_binary_row(&dlt));
    }

    // ----- Mixed input: one document per item, in input order -----

    #[test]
    fn mixed_input_classifies_every_item_in_order() {
        let data = vec![
            make_data("text/plain", "txt"),
            make_data("application/octet-stream", "xyz"),
            make_data("application/pdf", "pdf"),
            make_data("image/png", "png"),
            make_data("audio/mp3", "mp3"),
        ];
        let docs = classify_documents(&data);
        let ids: Vec<Uuid> = docs.iter().map(|d| d.data_id).collect();
        assert_eq!(ids, data.iter().map(|d| d.id).collect::<Vec<_>>());
        let types: Vec<&str> = docs.iter().map(|d| d.document_type.as_str()).collect();
        assert_eq!(types, ["text", "text", "pdf", "image", "audio"]);
    }

    // ----- DLT detection -----

    #[test]
    fn classifies_dlt_sourced_data() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"source": "dlt"}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "dlt_row");
        assert_eq!(docs[0].base.data_type, "DltRowDocument");
    }

    #[test]
    fn dlt_detection_with_unknown_extension() {
        // DLT sourced items should be classified even with unknown extensions
        let data = vec![make_data_with_metadata(
            "application/octet-stream",
            "xyz",
            r#"{"source": "dlt"}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "dlt_row");
    }

    #[test]
    fn dlt_detection_survives_url_metadata_merge_conflict() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"source":"url","url":"https://example.test","data_item_external_metadata":{"source":"dlt","table":"events"}}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "dlt_row");
        assert_eq!(docs[0].base.data_type, "DltRowDocument");
    }

    #[test]
    fn non_dlt_metadata_does_not_affect_classification() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"source": "other"}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].document_type, "text");
    }

    // ----- External metadata formatting -----

    #[test]
    fn normalizes_external_metadata_as_python() {
        // Python: `json.dumps(json.loads(json.dumps(value, indent=4)))`.
        let document_text = python_json_dumps_indent4(&serde_json::json!({
            "source": "manual",
            "tags": ["a", "\u{e9}"],
            "n": {"x": 1.5, "y": null, "z": true}
        }));
        assert_eq!(
            normalize_external_metadata(Some(&document_text)).as_deref(),
            Some(
                r#"{"source": "manual", "tags": ["a", "\u00e9"], "n": {"x": 1.5, "y": null, "z": true}}"#
            )
        );
        // Python: `json.dumps({"a": "\x7f\U0001F600\n\x01"})`.
        assert_eq!(
            normalize_external_metadata(Some("{\"a\": \"\u{7f}\u{1F600}\\n\\u0001\"}")).as_deref(),
            Some(r#"{"a": "\u007f\ud83d\ude00\n\u0001"}"#)
        );
        // Empty, non-object and invalid inputs are `None`.
        for text in ["", "  ", "{}", "[1]", "\"text\"", "not json", "null"] {
            assert_eq!(normalize_external_metadata(Some(text)), None, "{text:?}");
        }
        assert_eq!(normalize_external_metadata(None), None);
    }

    #[test]
    fn formats_external_metadata_as_python_indent_4() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"_cognee":{"source_uri":"file:///tmp/a.txt"},"tags":["x","é","😀"],"empty":{}}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        // `json.dumps(..., indent=4)`: four spaces, `": "`, insertion order,
        // `ensure_ascii`.
        assert_eq!(
            docs[0].external_metadata.as_deref(),
            Some(
                "{\n    \"_cognee\": {\n        \"source_uri\": \"file:///tmp/a.txt\"\n    },\n    \"tags\": [\n        \"x\",\n        \"\\u00e9\",\n        \"\\ud83d\\ude00\"\n    ],\n    \"empty\": {}\n}"
            )
        );
    }

    #[test]
    fn row_without_external_metadata_classifies_to_empty_object() {
        let mut data = make_data_with_metadata("text/plain", "txt", "{}");
        data.external_metadata = None;
        let docs = classify_documents(&[data]);
        assert_eq!(docs[0].external_metadata.as_deref(), Some("{}"));
    }

    #[test]
    fn empty_object_metadata_stays_empty_object() {
        let data = vec![make_data_with_metadata("text/plain", "txt", "{}")];
        let docs = classify_documents(&data);
        assert_eq!(docs[0].external_metadata.as_deref(), Some("{}"));
    }

    #[test]
    fn invalid_json_metadata_passed_through_as_is() {
        let data = vec![make_data_with_metadata("text/plain", "txt", "not-json")];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        // Invalid JSON can't be pretty-printed, so original is kept
        assert_eq!(docs[0].external_metadata.as_ref().unwrap(), "not-json");
    }

    // ----- DataPoint base -----

    #[test]
    fn document_has_index_fields_metadata() {
        let data = vec![make_data("text/plain", "txt")];
        let docs = classify_documents(&data);
        assert_eq!(
            docs[0].base.get_metadata("index_fields"),
            Some(&json!(["name"]))
        );
    }

    #[test]
    fn document_id_matches_data_id() {
        let data = vec![make_data("text/plain", "txt")];
        let docs = classify_documents(&data);
        assert_eq!(docs[0].base.id, data[0].id);
        assert_eq!(docs[0].data_id, data[0].id);
    }

    // ----- Empty input -----

    #[test]
    fn empty_input() {
        let docs = classify_documents(&[]);
        assert!(docs.is_empty());
    }

    // ----- Case insensitivity -----

    #[test]
    fn extension_matching_is_case_insensitive() {
        assert_eq!(extension_to_doc_type("PDF"), Some("pdf"));
        assert_eq!(extension_to_doc_type("Txt"), Some("text"));
        assert_eq!(extension_to_doc_type("PNG"), Some("image"));
        assert_eq!(extension_to_doc_type("MP3"), Some("audio"));
    }

    // ----- NodeSet handling (update_node_set) -----

    #[test]
    fn node_set_populates_belongs_to_set_and_source_node_set() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"node_set": ["setA", "setB"]}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);

        // belongs_to_set should have two NodeSet entries
        let bts = docs[0].base.belongs_to_set.as_ref().unwrap();
        assert_eq!(bts.len(), 2);

        // Each entry should have id, name, type
        assert_eq!(bts[0]["name"], "setA");
        assert_eq!(bts[0]["type"], "NodeSet");
        assert_eq!(bts[1]["name"], "setB");
        assert_eq!(bts[1]["type"], "NodeSet");

        // IDs should be deterministic UUID5
        let key_a = "nodeset:seta"; // lowercased, spaces→underscores
        let expected_id_a =
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, key_a.as_bytes()).to_string();
        assert_eq!(bts[0]["id"], expected_id_a);

        // source_node_set should be comma-separated names
        assert_eq!(docs[0].base.source_node_set.as_ref().unwrap(), "setA, setB");
    }

    #[test]
    fn node_set_single_entry() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"node_set": ["only_one"]}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);

        let bts = docs[0].base.belongs_to_set.as_ref().unwrap();
        assert_eq!(bts.len(), 1);
        assert_eq!(bts[0]["name"], "only_one");

        assert_eq!(docs[0].base.source_node_set.as_ref().unwrap(), "only_one");
    }

    #[test]
    fn no_node_set_key_leaves_belongs_to_set_unset() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"other_key": "value"}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].base.belongs_to_set.is_none());
        assert!(docs[0].base.source_node_set.is_none());
    }

    #[test]
    fn node_set_not_array_leaves_belongs_to_set_unset() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"node_set": "not_an_array"}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].base.belongs_to_set.is_none());
        assert!(docs[0].base.source_node_set.is_none());
    }

    #[test]
    fn node_set_empty_array_leaves_belongs_to_set_unset() {
        let data = vec![make_data_with_metadata(
            "text/plain",
            "txt",
            r#"{"node_set": []}"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        // Empty array produces no NodeSet values, so stays unset
        assert!(docs[0].base.belongs_to_set.is_none());
        assert!(docs[0].base.source_node_set.is_none());
    }

    fn make_data_with_node_set_column(metadata: Option<&str>, column: &str) -> Data {
        let mut builder = Data::builder(
            Uuid::new_v4(),
            "test.txt",
            "/storage/test",
            "text://test",
            "txt",
            "text/plain",
            "hash123",
            Uuid::new_v4(),
        )
        .node_set(column);
        if let Some(metadata) = metadata {
            builder = builder.external_metadata(metadata);
        }
        builder.build()
    }

    /// Rows ingested before SDK-1129 carry the node set in the `Data.node_set`
    /// column only; they are tagged from it whenever the metadata carries no
    /// `node_set` key — no metadata, an object without the key, or metadata
    /// that is not a JSON object at all (the pre-SDK-1129
    /// `merge_external_metadata` stored a `DataItem`'s metadata text
    /// verbatim, so `"crm export"`, `"[1,2]"` or `"null"` are real legacy
    /// shapes).
    #[test]
    fn node_set_column_tags_rows_without_the_metadata_key() {
        for metadata in [
            None,
            Some(r#"{"other_key": "value"}"#),
            Some("{}"),
            Some("crm export"),
            Some("not json"),
            Some("[1,2]"),
            Some("null"),
            Some(r#""a string""#),
            Some("42"),
            Some("true"),
        ] {
            let data = vec![make_data_with_node_set_column(metadata, r#"["legacy"]"#)];
            let docs = classify_documents(&data);
            assert_eq!(docs.len(), 1);
            let bts =
                docs[0].base.belongs_to_set.as_ref().unwrap_or_else(|| {
                    panic!("metadata {metadata:?} must fall back to the column")
                });
            assert_eq!(bts.len(), 1, "metadata {metadata:?}");
            assert_eq!(bts[0]["name"], "legacy");
            assert_eq!(docs[0].base.source_node_set.as_deref(), Some("legacy"));
        }
    }

    /// The metadata key wins whenever it is present — even holding `null` or
    /// a non-list — so a row with both behaves exactly as Python's
    /// `update_node_set`, which reads the key alone.
    #[test]
    fn node_set_metadata_key_wins_over_the_column() {
        let data = vec![make_data_with_node_set_column(
            Some(r#"{"node_set": ["from_metadata"]}"#),
            r#"["from_column"]"#,
        )];
        let docs = classify_documents(&data);
        assert_eq!(
            docs[0].base.source_node_set.as_deref(),
            Some("from_metadata")
        );

        for present_but_empty in [r#"{"node_set": null}"#, r#"{"node_set": "x"}"#] {
            let data = vec![make_data_with_node_set_column(
                Some(present_but_empty),
                r#"["from_column"]"#,
            )];
            let docs = classify_documents(&data);
            assert!(docs[0].base.belongs_to_set.is_none(), "{present_but_empty}");
            assert!(docs[0].base.source_node_set.is_none());
        }
    }

    #[test]
    fn unreadable_node_set_column_leaves_belongs_to_set_unset() {
        for column in ["not json", r#""a string""#, "[]"] {
            let data = vec![make_data_with_node_set_column(None, column)];
            let docs = classify_documents(&data);
            assert!(docs[0].base.belongs_to_set.is_none(), "{column}");
            assert!(docs[0].base.source_node_set.is_none());
        }
    }

    #[test]
    fn node_set_with_no_metadata_leaves_belongs_to_set_unset() {
        let data = vec![make_data("text/plain", "txt")];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        assert!(docs[0].base.belongs_to_set.is_none());
        assert!(docs[0].base.source_node_set.is_none());
    }

    /// The document carries its data item's content hash as
    /// `source_content_hash`, Python's provenance stamp from `Data.content_hash`
    /// (`run_tasks_base.py:132-147,203`); a row without a hash gets none.
    #[test]
    fn classify_documents_stamps_the_data_content_hash() {
        let data = vec![make_data("text/plain", "txt")];
        let docs = classify_documents(&data);
        assert_eq!(docs[0].base.source_content_hash.as_deref(), Some("hash123"));

        let mut unhashed = make_data("text/plain", "txt");
        unhashed.content_hash = String::new();
        let docs = classify_documents(std::slice::from_ref(&unhashed));
        assert_eq!(docs[0].base.source_content_hash, None);
    }

    #[test]
    fn document_implements_has_datapoint() {
        let data = vec![make_data("text/plain", "txt")];
        let docs = classify_documents(&data);
        assert_eq!(docs.len(), 1);
        let dp_id = docs[0].base.id;
        assert_eq!(docs[0].data_point().id, dp_id);
        let mut doc = docs[0].clone();
        assert_eq!(doc.data_point_mut().id, dp_id);
    }
}
