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

use std::collections::HashSet;

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::graph_integration::GraphEdgePair;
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
    /// List fields Python's model declares and Rust's does not, stored as `[]`
    /// when absent: Python stores such a field on the node while it names no
    /// node, and Rust writes what it would hold only as edges.
    const EMPTY_LISTS: &'static [&'static str] = &[];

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
            for key in Self::EMPTY_LISTS {
                map.entry(*key).or_insert_with(|| Value::Array(Vec::new()));
            }
            if let Some(Value::Object(metadata)) = map.get_mut("metadata") {
                for key in Self::DROPPED_METADATA {
                    metadata.remove(*key);
                }
                // `DataPoint.metadata` is a `HashMap`, whose order differs
                // between two copies of one node; sorted, a node serialises
                // to the same bytes every time (the persist step fingerprints
                // them).
                metadata.sort_keys();
            }
        }
        Ok(value)
    }

    /// [`Self::stored_node`] in a write where this node does (`true`) or does
    /// not own a new relationship edge.
    ///
    /// Python appends every new relationship edge of an extraction batch,
    /// ontology edges included, to its source's `relations`
    /// (`attach_new_edges_to_data_points`, `expand_with_nodes_and_edges.py:346-366`;
    /// an edge the graph already holds is not attached), and
    /// `_graph_node_from` strips a field that names a node. So the stored
    /// form of a node that owns one has no `relations`; every other one keeps
    /// the `[]` [`Self::EMPTY_LISTS`] gives it. A type without a `relations`
    /// list is stored as it is.
    fn stored_node_owning(&self, owns_relations: bool) -> serde_json::Result<Value> {
        let mut value = self.stored_node()?;
        if owns_relations
            && Self::EMPTY_LISTS.contains(&RELATIONS_KEY)
            && let Value::Object(map) = &mut value
        {
            map.remove(RELATIONS_KEY);
        }
        Ok(value)
    }
}

/// Python's `Entity.relations` / `EntityType.relations`.
const RELATIONS_KEY: &str = "relations";

/// Python's `DocumentChunk.is_part_of` (a Document) and `contains` (entities)
/// are edges.
impl StoredNode for DocumentChunk {
    const RELATIONS: &'static [&'static str] = &["is_part_of", "contains"];
}

/// Python's `Entity.is_a` (an EntityType) is an edge. The two metadata keys
/// record which chunk and extractor node produced this copy. Python's
/// `Entity.relations` holds the entity's relationship edges; Rust has only
/// the edges, so the stored node carries `relations: []`, what Python's
/// carries while the list names no node. An entity that owns a new
/// relationship in the write is stored without it
/// ([`StoredNode::stored_node_owning`]).
impl StoredNode for Entity {
    const RELATIONS: &'static [&'static str] = &["is_a"];
    const DROPPED_METADATA: &'static [&'static str] = &["chunk_id", "original_node_id"];
    const EMPTY_LISTS: &'static [&'static str] = &["relations"];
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

/// Python's `EntityType.relations`: `[]` on a stored node, absent on one that
/// owns a new ontology edge in the write
/// ([`StoredNode::stored_node_owning`]).
impl StoredNode for EntityType {
    const EMPTY_LISTS: &'static [&'static str] = &["relations"];
}

impl StoredNode for Timestamp {}

/// The sources of `edges`, the new relationship edges of one write: the
/// nodes stored without `relations` ([`StoredNode::stored_node_owning`]).
pub(crate) fn relation_sources(edges: &[GraphEdgePair]) -> HashSet<Uuid> {
    edges.iter().map(|edge| edge.source_entity_id).collect()
}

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
        assert_eq!(
            stored["metadata"],
            json!({"identity_fields": ["name"], "index_fields": ["name"]})
        );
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
        .original_mime_type("text/markdown")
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
            "source_mime_type",
            "external_metadata",
        ] {
            assert!(stored.get(key).is_some(), "{key}: {stored}");
        }
        assert_eq!(stored["id"], json!(data.id.to_string()));
        // Python's `Document.source_mime_type` (e9942d7bc, Python SDK-2015).
        assert_eq!(stored["source_mime_type"], json!("text/markdown"));
    }

    /// A document node written before `source_mime_type` existed still reads
    /// back, with the field `None`: the document is built with a source mime
    /// type, so the `None` read back comes from the missing key, not from
    /// the value it was written with.
    #[test]
    fn a_document_node_without_source_mime_type_reads_back() {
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
        .original_mime_type("text/markdown")
        .build();
        let document = cognee_models::classify_documents(std::slice::from_ref(&data))
            .pop()
            .unwrap();
        let mut value = serde_json::to_value(&document).unwrap();
        assert_eq!(value["source_mime_type"], json!("text/markdown"));
        value.as_object_mut().unwrap().remove("source_mime_type");

        let read: Document = serde_json::from_value(value).unwrap();

        assert_eq!(read.source_mime_type, None);
        assert_eq!(read.mime_type, "text/plain");
    }

    #[test]
    fn an_entity_type_is_stored_whole_with_empty_relations() {
        let entity_type = EntityType::new("person", "A person.", None);
        let stored = entity_type.stored_node().unwrap();
        let full = serde_json::to_value(&entity_type).unwrap();
        let mut expected = keys(&full);
        expected.push("relations");
        expected.sort_unstable();
        assert_eq!(keys(&stored), expected);
        // Python's `EntityType.relations` and `metadata.identity_fields`.
        assert_eq!(stored["relations"], json!([]));
        assert_eq!(
            stored["metadata"],
            json!({"identity_fields": ["name"], "index_fields": ["name"]})
        );
    }

    #[test]
    fn an_entity_is_stored_with_python_relations_and_identity_fields() {
        let entity = Entity::new("Alice", Some(Uuid::new_v4()), "An engineer.", None);

        let stored = entity.stored_node().unwrap();

        // Python's `Entity.relations` names no node on a stored node: Rust
        // writes the relations only as edges.
        assert_eq!(stored["relations"], json!([]), "{stored}");
        assert_eq!(stored["metadata"]["identity_fields"], json!(["name"]));
        // The model itself has no `relations` field.
        assert!(
            serde_json::to_value(&entity)
                .unwrap()
                .get("relations")
                .is_none()
        );
    }

    /// Python strips `relations` from an entity (or entity type) that owns a
    /// new relationship edge in the write, and keeps `[]` on every other one.
    #[test]
    fn a_node_that_owns_a_relationship_is_stored_without_relations() {
        let alice = Entity::new("Alice", None, "An engineer.", None);
        let acme = Entity::new("Acme", None, "A company.", None);
        let person = EntityType::new("person", "A person.", None);
        let edges = [
            GraphEdgePair::new(alice.base.id, acme.base.id, "works_at"),
            GraphEdgePair::new(person.base.id, acme.base.id, "subclass_of"),
        ];
        let sources = relation_sources(&edges);
        let owning = |id: Uuid| sources.contains(&id);

        let source = alice.stored_node_owning(owning(alice.base.id)).unwrap();
        let target = acme.stored_node_owning(owning(acme.base.id)).unwrap();
        let typed = person.stored_node_owning(owning(person.base.id)).unwrap();

        assert!(source.get("relations").is_none(), "{source}");
        assert!(typed.get("relations").is_none(), "{typed}");
        assert_eq!(target["relations"], json!([]), "{target}");
        // Everything else is the node's stored form.
        let mut expected = alice.stored_node().unwrap();
        expected.as_object_mut().unwrap().remove("relations");
        assert_eq!(source, expected);
        assert_eq!(target, acme.stored_node().unwrap());
        // A type without a `relations` list is stored as it is.
        let chunk = DocumentChunk::new(
            Uuid::new_v4(),
            "text".into(),
            1,
            0,
            "sentence_end".into(),
            Uuid::new_v4(),
        );
        assert_eq!(
            chunk.stored_node_owning(true).unwrap(),
            chunk.stored_node().unwrap()
        );
    }

    #[test]
    fn stored_metadata_has_one_key_order() {
        let entity = Entity::new("Alice", None, "An engineer.", None);
        let order = |value: &Value| -> Vec<String> {
            value["metadata"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        let first = order(&entity.stored_node().unwrap());
        assert_eq!(first, ["identity_fields", "index_fields"]);
        for _ in 0..16 {
            let other = Entity::new("Alice", None, "An engineer.", None);
            assert_eq!(order(&other.stored_node().unwrap()), first);
        }
    }

    #[test]
    fn a_chunk_is_stored_with_its_python_fields() {
        let mut chunk = DocumentChunk::new(
            Uuid::new_v4(),
            "text".into(),
            1,
            0,
            "sentence_end".into(),
            Uuid::new_v4(),
        );
        chunk.content_hash = Some("abc".into());
        chunk.max_chunk_tokens = Some(512);
        chunk.document_name = Some("notes.txt".into());
        chunk.external_metadata = Some(r#"{"a": 1}"#.into());

        let stored = chunk.stored_node().unwrap();

        assert_eq!(stored["content_hash"], json!("abc"));
        assert_eq!(stored["max_chunk_tokens"], json!(512));
        assert_eq!(stored["document_name"], json!("notes.txt"));
        assert_eq!(stored["external_metadata"], json!(r#"{"a": 1}"#));
    }
}
