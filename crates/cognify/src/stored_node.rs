//! The properties a cognify node is stored with: in the graph and in the
//! `attributes` of its ownership-ledger rows.
//!
//! Python writes a DataPoint's graph node through `get_graph_from_model`'s
//! `_graph_node_from` (`cognee/modules/graph/utils/get_graph_from_model.py:87-106`):
//! every field that holds a DataPoint (or an `Edge` to one) becomes an edge
//! and is stripped from the node, so the node keeps only its plain fields. Its
//! ledger row stores that same stripped node (`upsert_nodes.py:56`).
//!
//! Rust's models carry those relations as plain ids (`DocumentChunk.is_part_of`
//! and `contains`, `Entity.is_a`, `TextSummary.made_from`), which serde wrote
//! as node properties. They stay on the models — the pipeline reads them in
//! memory and the bindings return them — and are left out here, where a node
//! is turned into what is stored. The structural edges carry them instead, as
//! in Python.
//!
//! A relation field that names no node yields no edge in Python
//! (`field_edges.py:31-50`), so it stays on the node as a plain value: a chunk
//! with no entities keeps `contains: []` (every chunker builds it with
//! `contains=[]`), an untyped entity keeps `is_a: null`. Such a field is kept
//! here too.
//!
//! The same goes for the fields only Rust's models have and nothing reads back
//! from a stored node (SDK-1828 N5): a document's `document_type`,
//! `extension` and `data_id` (its id already is the data item's id), a
//! summary's `model` and `description`, and an entity's `metadata.chunk_id`
//! and `metadata.original_node_id` (in-memory provenance of the extraction).
//!
//! A graph written before this keeps those properties; every reader tolerates
//! both shapes.

use serde::Serialize;
use serde_json::Value;

use crate::summarization::TextSummary;
use cognee_models::{Document, DocumentChunk, Entity, EntityType, Timestamp};

/// A cognify node, and the keys its stored form leaves out.
pub(crate) trait StoredNode: Serialize {
    /// Relation fields: left out of the stored node while they name a node
    /// (an id, or a non-empty list of ids), kept as stored otherwise.
    const RELATIONS: &'static [&'static str] = &[];
    /// Top-level keys always left out of the stored node.
    const DROPPED: &'static [&'static str] = &[];
    /// Keys left out of the stored node's `metadata` map.
    const DROPPED_METADATA: &'static [&'static str] = &[];

    /// The node's properties as the graph and the ledger store them.
    fn stored_node(&self) -> serde_json::Result<Value> {
        let mut value = serde_json::to_value(self)?;
        if let Value::Object(map) = &mut value {
            for key in Self::RELATIONS {
                let names_a_node = match map.get(*key) {
                    None | Some(Value::Null) => false,
                    Some(Value::Array(items)) => !items.is_empty(),
                    Some(_) => true,
                };
                if names_a_node {
                    map.remove(*key);
                }
            }
            for key in Self::DROPPED {
                map.remove(*key);
            }
            if let Some(Value::Object(metadata)) = map.get_mut("metadata") {
                for key in Self::DROPPED_METADATA {
                    metadata.remove(*key);
                }
            }
        }
        Ok(value)
    }
}

/// Python's `DocumentChunk.is_part_of` (a Document) and `contains` (entities)
/// are edges.
impl StoredNode for DocumentChunk {
    const RELATIONS: &'static [&'static str] = &["is_part_of", "contains"];
}

/// Python's `Entity.is_a` (an EntityType) is an edge. The two metadata keys
/// record which chunk and extractor node produced this copy.
impl StoredNode for Entity {
    const RELATIONS: &'static [&'static str] = &["is_a"];
    const DROPPED_METADATA: &'static [&'static str] = &["chunk_id", "original_node_id"];
}

/// Python's `TextSummary.made_from` (a DocumentChunk) is an edge; it has no
/// `model` or `description`.
impl StoredNode for TextSummary {
    const RELATIONS: &'static [&'static str] = &["made_from"];
    const DROPPED: &'static [&'static str] = &["model", "description"];
}

/// Python's Document classes have no `document_type` (the class is the
/// type), `extension` or `data_id` (the document's id is the data item's).
impl StoredNode for Document {
    const DROPPED: &'static [&'static str] = &["document_type", "extension", "data_id"];
}

impl StoredNode for EntityType {}

impl StoredNode for Timestamp {}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    fn keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn a_chunk_is_stored_without_its_relations() {
        let document = Uuid::new_v4();
        let mut chunk = DocumentChunk::new(
            Uuid::new_v4(),
            "text".into(),
            1,
            0,
            "sentence_end".into(),
            document,
        );
        chunk.contains.push(json!(Uuid::new_v4().to_string()));
        assert!(chunk.is_part_of.is_some());

        let stored = chunk.stored_node().unwrap();

        assert!(stored.get("is_part_of").is_none(), "{stored}");
        assert!(stored.get("contains").is_none(), "{stored}");
        assert_eq!(stored["document_id"], json!(document.to_string()));
        assert_eq!(stored["text"], json!("text"));
        // The model itself is unchanged: bindings still serialise both.
        let full = serde_json::to_value(&chunk).unwrap();
        assert_eq!(full["is_part_of"], json!(document.to_string()));
        assert_eq!(full["contains"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn a_chunk_without_entities_keeps_an_empty_contains_list() {
        let chunk = DocumentChunk::new(
            Uuid::new_v4(),
            "text".into(),
            1,
            0,
            "sentence_end".into(),
            Uuid::new_v4(),
        );
        assert!(chunk.contains.is_empty());

        let stored = chunk.stored_node().unwrap();

        // Python's chunkers build `contains=[]`, which yields no edge and so
        // stays on the node.
        assert_eq!(stored.get("contains"), Some(&json!([])), "{stored}");
        assert!(stored.get("is_part_of").is_none(), "{stored}");
    }

    #[test]
    fn an_untyped_entity_keeps_a_null_type() {
        let entity = Entity::new("Alice", None, "An engineer.", None);

        let stored = entity.stored_node().unwrap();

        // Python's `is_a: None` yields no edge and so stays on the node.
        assert_eq!(stored.get("is_a"), Some(&Value::Null), "{stored}");
    }

    #[test]
    fn an_entity_is_stored_without_its_type_and_extraction_stamps() {
        let mut entity = Entity::new("Alice", Some(Uuid::new_v4()), "An engineer.", None);
        entity
            .base
            .set_metadata("chunk_id", json!(Uuid::new_v4().to_string()));
        entity
            .base
            .set_metadata("original_node_id", json!("person:alice"));

        let stored = entity.stored_node().unwrap();

        assert!(stored.get("is_a").is_none(), "{stored}");
        assert_eq!(stored["metadata"], json!({"index_fields": ["name"]}));
        assert_eq!(stored["name"], json!("Alice"));
        assert_eq!(stored["description"], json!("An engineer."));
        let full = serde_json::to_value(&entity).unwrap();
        assert!(full["is_a"].is_string());
        assert_eq!(full["metadata"]["original_node_id"], json!("person:alice"));
    }

    #[test]
    fn a_summary_is_stored_with_python_fields_only() {
        let chunk = Uuid::new_v4();
        let summary = TextSummary::new(
            chunk,
            "A summary.".into(),
            Some("A description.".into()),
            "gpt-4".into(),
        );

        let stored = summary.stored_node().unwrap();

        for key in ["made_from", "model", "description"] {
            assert!(stored.get(key).is_none(), "{key}: {stored}");
        }
        assert_eq!(stored["text"], json!("A summary."));
        assert_eq!(stored["source_chunk_id"], json!(chunk.to_string()));
    }

    #[test]
    fn a_document_is_stored_with_python_fields_only() {
        let data = cognee_models::Data::builder(
            Uuid::new_v4(),
            "notes",
            "file:///notes.txt",
            "/notes.txt",
            "txt",
            "text/plain",
            "hash",
            Uuid::new_v4(),
        )
        .build();
        let document = cognee_models::classify_documents(std::slice::from_ref(&data))
            .pop()
            .unwrap();

        let stored = document.stored_node().unwrap();

        for key in ["document_type", "extension", "data_id"] {
            assert!(stored.get(key).is_none(), "{key}: {stored}");
        }
        for key in [
            "name",
            "raw_data_location",
            "mime_type",
            "external_metadata",
        ] {
            assert!(stored.get(key).is_some(), "{key}: {stored}");
        }
        assert_eq!(stored["id"], json!(data.id.to_string()));
    }

    #[test]
    fn an_entity_type_is_stored_whole() {
        let entity_type = EntityType::new("person", "A person.", None);
        assert_eq!(
            keys(&entity_type.stored_node().unwrap()),
            keys(&serde_json::to_value(&entity_type).unwrap())
        );
    }
}
