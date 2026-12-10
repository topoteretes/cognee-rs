//! The one derivation of an edge's `EdgeType` id from a graph edge, used only
//! as a dedupe key.
//!
//! Edges have no vectors of their own any more (SDK-1613): cognify does not
//! write an `EdgeType_relationship_name` collection and search does not read
//! one. The id survives as the key two edges that say the same thing share,
//! so the hybrid retriever does not print a fact an entity bullet already
//! shows (Python's `connection_edge_type_id`, `hybrid/facts.py`, keeps
//! `EdgeType.id_for` for the same purpose).
//!
//! The id is `EdgeType::deterministic_id(retrieval_text)`, where the retrieval
//! text is the nonblank `edge_text` edge property falling back to the bare
//! `relationship_name` ([`EdgeType::retrieval_text`], a port of Python's
//! `get_edge_retrieval_text`). The hybrid lane extracts `edge_text` from its
//! JSON edge payload and calls [`edge_type_point_id`] for the hashing, so the
//! rule exists in exactly one place.

use cognee_models::EdgeType;

/// The `EdgeType` id of one graph edge's retrieval text: its dedupe key.
///
/// `edge_text` is the edge's description when it has one; a `None`, empty or
/// whitespace-only value falls back to `relationship_name`. Returns `None` when
/// both are blank: such an edge says nothing to dedupe on, and the caller
/// leaves it out of the fact candidates.
pub(crate) fn edge_type_point_id(
    edge_text: Option<&str>,
    relationship_name: &str,
) -> Option<String> {
    // SDK-699: the derivation itself lives in `cognee-models` as
    // `EdgeType::point_id_for`. This wrapper only adapts it to the `String`
    // shape the hybrid lane compares against.
    EdgeType::point_id_for(edge_text, relationship_name).map(|id| id.to_string())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    #[test]
    fn prefers_the_edge_text_over_the_relationship_name() {
        let with_text = edge_type_point_id(Some("Alice works at Acme"), "works_at").unwrap();
        assert_eq!(
            with_text,
            EdgeType::deterministic_id("Alice works at Acme").to_string()
        );
        assert_ne!(
            with_text,
            EdgeType::deterministic_id("works_at").to_string(),
            "a described edge must NOT hash to the bare relation name"
        );
    }

    #[test]
    fn falls_back_to_the_relationship_name() {
        let expected = EdgeType::deterministic_id("works_at").to_string();
        assert_eq!(
            edge_type_point_id(None, "works_at").as_deref(),
            Some(&*expected)
        );
        assert_eq!(
            edge_type_point_id(Some("   "), "works_at").as_deref(),
            Some(&*expected)
        );
    }

    #[test]
    fn returns_none_when_both_sources_are_blank() {
        assert_eq!(edge_type_point_id(None, ""), None);
        assert_eq!(edge_type_point_id(Some("  "), "  "), None);
    }
}
