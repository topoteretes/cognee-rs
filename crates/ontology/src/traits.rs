//! Ontology resolver trait for entity enrichment.
//!
//! Provides graph-based entity matching and subgraph extraction for
//! validating and enriching LLM-extracted entities with ontology knowledge.

use crate::error::OntologyResult;
use crate::models::{AttachedOntologyNode, OntologyTerms};

pub type OntologyEdge = (String, String, String);
pub type OntologySubgraph = (
    Vec<AttachedOntologyNode>,
    Vec<OntologyEdge>,
    Option<AttachedOntologyNode>,
);

/// Ontology resolver for entity validation and graph enrichment.
///
/// This trait provides methods for fuzzy matching entity names against
/// ontology and extracting relationship subgraphs via BFS traversal.
///
/// Python reference: `BaseOntologyResolver` in `cognee/modules/ontology/`
///
/// # Synchronous API
///
/// Unlike the initial design, this trait uses synchronous methods to match
/// Python's `rdflib` behavior. Ontology loading is one-time (on initialization),
/// and graph queries are in-memory operations that don't benefit from async.
///
/// # Example
///
/// ```ignore
/// use cognee_ontology::{RdfLibOntologyResolver, OntologyResolver};
///
/// let resolver = RdfLibOntologyResolver::new(vec!["ontology.ttl".into()])?;
///
/// // Find closest matching entity
/// if let Some(matched_name) = resolver.find_closest_match("car", "classes")? {
///     println!("Matched: {}", matched_name);
///
///     // Extract subgraph from matched entity
///     let (nodes, edges, root) = resolver.get_subgraph(&matched_name, "classes", true)?;
///     for (source, rel, target) in edges {
///         println!("{} - {} -> {}", source, rel, target);
///     }
/// }
/// ```
pub trait OntologyResolver: Send + Sync {
    /// Find the closest matching entity name in the ontology.
    ///
    /// Uses fuzzy string matching (Jaro-Winkler) to find ontology entities
    /// that match the query string. Returns exact matches immediately, otherwise
    /// returns the best fuzzy match above the similarity threshold (0.8).
    ///
    /// Python reference: `RDFLibOntologyResolver.find_closest_match()`
    ///
    /// # Arguments
    ///
    /// * `name` - Entity name to match (e.g., "car", "vehicle")
    /// * `category` - Entity category: `"classes"` (types) or `"individuals"` (instances)
    ///
    /// # Returns
    ///
    /// * `Ok(Some(name))` - Matched entity name (may differ from query due to normalization)
    /// * `Ok(None)` - No match found above threshold
    /// * `Err(_)` - Invalid category or internal error
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Exact match
    /// assert_eq!(resolver.find_closest_match("Car", "classes")?, Some("Car".to_string()));
    ///
    /// // Fuzzy match (typo)
    /// assert_eq!(resolver.find_closest_match("veicle", "classes")?, Some("Vehicle".to_string()));
    ///
    /// // No match
    /// assert_eq!(resolver.find_closest_match("xyz", "classes")?, None);
    /// ```
    fn find_closest_match(&self, name: &str, category: &str) -> OntologyResult<Option<String>>;

    /// Extract subgraph from ontology starting at a given entity (BFS traversal).
    ///
    /// Performs breadth-first search from the starting entity, extracting
    /// all reachable nodes and edges. Extracts hierarchical relationships
    /// (RDF.type, RDFS.subClassOf) and OWL object properties.
    ///
    /// Python reference: `RDFLibOntologyResolver.get_subgraph()`
    ///
    /// # Arguments
    ///
    /// * `node_name` - Starting entity name (will be fuzzy-matched first)
    /// * `node_type` - Entity category: `"classes"` or `"individuals"`
    /// * `directed` - If `false`, also extract inverse edges (source → current)
    ///
    /// # Returns
    ///
    /// A tuple of:
    /// 1. `Vec<AttachedOntologyNode>` - All nodes discovered in BFS
    /// 2. `Vec<(String, String, String)>` - Edges as (source_name, relationship, target_name)
    /// 3. `Option<AttachedOntologyNode>` - Root node if match found, None otherwise
    ///
    /// # Edge Types
    ///
    /// - `"is_a"` - Hierarchical relationships (RDF.type, RDFS.subClassOf)
    /// - Property labels - OWL object properties (e.g., "hasPart", "locatedIn")
    ///
    /// # Example
    ///
    /// ```ignore
    /// let (nodes, edges, root) = resolver.get_subgraph("Car", "classes", true)?;
    ///
    /// if let Some(root_node) = root {
    ///     println!("Root: {} ({})", root_node.name, root_node.uri);
    /// }
    ///
    /// for (source, rel, target) in edges {
    ///     println!("{} --[{}]-> {}", source, rel, target);
    /// }
    /// // Output might be: "Car --[is_a]-> Vehicle"
    /// ```
    fn get_subgraph(
        &self,
        node_name: &str,
        node_type: &str,
        directed: bool,
    ) -> OntologyResult<OntologySubgraph>;

    /// Check if ontology is loaded (has data).
    ///
    /// Returns `true` if an ontology file has been successfully loaded
    /// and is available for matching/enrichment. Returns `false` for
    /// the no-op resolver or when all file loads failed.
    ///
    /// # Example
    ///
    /// ```ignore
    /// if resolver.is_loaded() {
    ///     // Perform ontology-based validation
    ///     let matched = resolver.find_closest_match("car", "classes")?;
    /// } else {
    ///     // Skip ontology enrichment
    /// }
    /// ```
    fn is_loaded(&self) -> bool;

    /// Classes and object properties of the loaded ontology.
    ///
    /// Returns `owl:Class` and `owl:ObjectProperty` subjects with their raw
    /// `rdfs:label` and `rdfs:comment`, URI-sorted — the raw material for
    /// deriving a closed-set extraction schema (a fixed list of entity and
    /// relation types) from an ontology.
    ///
    /// # Default
    ///
    /// The default returns an empty [`OntologyTerms`], which is the right
    /// answer for any resolver without an RDF graph.
    ///
    /// # Divergence from Python (deliberate)
    ///
    /// Python's `schema_from_ontology_resolver` *raises* when the resolver
    /// exposes no graph, and separately returns an empty schema when
    /// `graph is None`. Rust collapses both into "empty": there is no
    /// `hasattr`-style distinction to make, every implementor answers this
    /// call, and callers treat empty as "fall through to the label-bank
    /// probe" — which is exactly what Python does for `graph is None`. The
    /// raise exists in Python only to catch a duck-typing mistake that the
    /// trait makes impossible. This is a decision, not an oversight.
    ///
    /// # Errors
    ///
    /// Implementations that walk a graph may fail; the default cannot.
    fn terms(&self) -> OntologyResult<OntologyTerms> {
        Ok(OntologyTerms::default())
    }

    /// The lookup keys of one category (`"classes"` or `"individuals"`): the
    /// normalized names the resolver matches against, Python's
    /// `resolver.lookup[category]`. Grounding builds a
    /// [`crate::term_matching::compact_key_index`] of the classes from them.
    ///
    /// # Default
    ///
    /// Empty, as Python treats a custom resolver without a `lookup` dict: the
    /// name-contains-a-class rule then finds nothing.
    fn lookup_keys(&self, category: &str) -> Vec<String> {
        let _ = category;
        Vec::new()
    }

    /// Whether the lookup holds no class and no individual: `Some(true)` for
    /// an ontology that loaded nothing, `None` when the resolver does not say
    /// (Python checks only a resolver with a `lookup` dict). Strict mode
    /// refuses a run over `Some(true)`
    /// ([`crate::mode::ensure_ontology_usable_in_strict_mode`]).
    ///
    /// # Default
    ///
    /// `None`: not checked.
    fn lookup_is_empty(&self) -> Option<bool> {
        None
    }
}
