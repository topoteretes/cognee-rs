//! Graph database trait interface.
//!
//! Defines the complete async API for graph database operations.

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::temporal::{TemporalAnchors, WindowTimestamp};
use crate::{EdgeData, GraphDBResult, GraphNode, NodeData};

/// Composite key uniquely identifying an edge in the graph:
/// `(source_id, target_id, relationship_name)`.
pub type EdgeKey = (String, String, String);

/// Per-node truth-subspace alignment state: coordinates against the current
/// centroid slots plus the epoch they were computed against.
///
/// `truth_epoch` uses `-1` as the "never scored" sentinel (NOT `0`, which is a
/// legitimate first real epoch). [`Default`] yields `truth_epoch = 0`, so the
/// read path must default a MISSING/invalid epoch to `-1` explicitly rather
/// than relying on `Default`. Callers must treat `-1` (not `0`) as "no truth
/// state yet" and fall back to unweighted scoring.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodeTruthState {
    pub truth_alignment: Vec<f64>,
    pub truth_epoch: i64,
}

/// Extract a `truth_alignment` coordinate vector from a stored JSON property.
///
/// If the value is a JSON array, each element is coerced via `.as_f64()` and
/// non-numeric elements are dropped (a structural-parity approximation of
/// Python's dynamically-typed pass-through). Any non-array/missing value
/// yields an empty vector.
pub fn extract_truth_alignment(value: Option<&Value>) -> Vec<f64> {
    match value.and_then(|v| v.as_array()) {
        Some(arr) => arr.iter().filter_map(|e| e.as_f64()).collect(),
        None => Vec::new(),
    }
}

/// Extract a `truth_epoch` version stamp from a stored JSON property.
///
/// Accepts a JSON integer, a float-encoded number (e.g. `3.0`, truncated toward
/// zero to match Python's `int(epoch)` in the ladybug adapter), or a numeric
/// JSON string (e.g. `"3"`), matching Python's tolerance for stringly-typed
/// epoch values. Anything missing, non-numeric, or non-finite (`NaN`/`inf`)
/// yields the `-1` "never scored" sentinel.
pub fn extract_truth_epoch(value: Option<&Value>) -> i64 {
    match value {
        Some(v) => v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            // Float-encoded epochs (e.g. `3.0`) are rejected by `as_i64()`;
            // truncate toward zero like Python's `int()`. Guard against
            // `NaN`/`inf` so they fall through to the -1 sentinel instead of
            // producing a bogus value.
            .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            .unwrap_or(-1),
        None => -1,
    }
}

/// The node properties that can carry a node's type-ish label.
///
/// cognee's graph rows reach Rust from several writers — the Rust pipeline, the
/// Python SDK, and hand-written imports — which disagree on where they put a
/// node's kind. Postgres and ladybug both have a first-class `type` column, but
/// anything the writer put under `node_type`, `kind`, `label` or `labels` lands
/// in the JSON `properties` blob and is merged back into the flat [`NodeData`]
/// map on read, so a reader that only looks at `type` misses those rows.
pub const NODE_LABEL_KEYS: [&str; 5] = ["type", "node_type", "kind", "label", "labels"];

/// Whether any of [`NODE_LABEL_KEYS`] on `node_data` contains `needle`,
/// compared ASCII-case-insensitively.
///
/// A key holding a JSON string matches on substring; a key holding a JSON array
/// matches if any string element does (Neo4j-style multi-`labels`).
///
/// `needle` is normalised here rather than required to arrive lowercase. The
/// precondition version of this was a footgun: `PgGraphAdapter` lowercases the
/// needle for its own SQL, so an uppercase `"Rule"` would return candidate rows
/// from Postgres and then lose every one of them to this post-filter, while
/// Ladybug returned an empty vec outright — a silent empty result rather than a
/// failure. The one extra `to_ascii_lowercase` per call is noise next to the one
/// already paid per candidate *value*.
///
/// This is the exact predicate that
/// [`GraphDBTrait::get_candidate_nodes_by_label`] narrows towards, factored out
/// so that the needle a caller pushes into the query cannot drift from the one
/// it re-applies to the rows that come back.
pub fn node_label_contains(node_data: &NodeData, needle: &str) -> bool {
    let needle = needle.to_ascii_lowercase();
    let needle = needle.as_str();
    NODE_LABEL_KEYS.iter().any(|key| {
        node_data
            .get(*key)
            .map(|value| match value {
                Value::String(text) => text.to_ascii_lowercase().contains(needle),
                Value::Array(values) => values.iter().any(|item| {
                    item.as_str()
                        .is_some_and(|text| text.to_ascii_lowercase().contains(needle))
                }),
                _ => false,
            })
            .unwrap_or(false)
    })
}

/// Graph database interface trait.
///
/// This trait defines the complete set of operations for graph database interaction,
/// providing a consistent API for any graph database backend.
///
/// # Methods
///
/// ## Core Operations
/// - `initialize()` - Set up database schema
/// - `is_empty()` - Check if database is empty
/// - `query()` - Execute raw query
/// - `delete_graph()` - Remove all data
///
/// ## Node Operations
/// - `add_node()` - Add single node
/// - `add_nodes()` - Add multiple nodes
/// - `delete_node()` - Delete single node
/// - `delete_nodes()` - Delete multiple nodes
/// - `get_node()` - Get single node
/// - `get_nodes()` - Get multiple nodes
/// - `has_node()` - Check node existence
///
/// ## Edge Operations
/// - `add_edge()` - Add single edge
/// - `add_edges()` - Add multiple edges
/// - `has_edge()` - Check edge existence
/// - `has_edges()` - Check multiple edges existence
/// - `get_edges()` - Get all edges for a node
///
/// ## Graph Queries
/// - `get_neighbors()` - Get neighboring nodes
/// - `get_connections()` - Get all connections (nodes + edges)
/// - `get_graph_data()` - Get all nodes and edges
/// - `get_graph_metrics()` - Get graph statistics
/// - `get_filtered_graph_data()` - Get filtered subgraph
/// - `get_nodeset_subgraph()` - Get subgraph for specific nodes
/// - `get_neighborhood()` - Get k-hop subgraph around a set of seed nodes
/// - `get_candidate_nodes_by_label()` - Get nodes-only candidates by type-ish label
#[async_trait]
pub trait GraphDBTrait: Send + Sync {
    /// Initialize the database schema.
    ///
    /// Creates necessary tables, indexes, and constraints.
    ///
    async fn initialize(&self) -> GraphDBResult<()>;

    /// Release the OS resources this store owns, instead of waiting for `Drop`.
    ///
    /// Mirrors `cognee_database::close` for the relational pool: a `Drop` is
    /// not a close. An embedded file-backed graph (ladybug) holds a write lock
    /// on its main database file plus an un-checkpointed `.wal` (ladybug's own
    /// suffix — not SQLite's `-wal`, which the relational pool leaves), and a Postgres
    /// adapter holds its **own** sqlx pool whose destructor only flags the pool
    /// closed and lets each connection tear down on an arbitrary thread. Both
    /// outlive the last `Arc` by an unbounded amount of time, which is
    /// observable as orphaned sidecar files and as server-side backends that
    /// stay open until the process exits (topoteretes/cognee-rs#132).
    ///
    /// Contract:
    /// - **Idempotent.** Calling it twice is a no-op the second time.
    /// - **Safe to call while other `Arc` clones are alive.** The closed state
    ///   lives *inside* the shared inner handle (as sqlx puts its closed flag
    ///   inside `PoolInner`), so surviving clones fail their next operation with
    ///   a "closed" error rather than silently reconnecting or reopening.
    /// - **Post-close operations fail — for backends that actually close
    ///   something.** This is a deliberate, user-visible extension of the
    ///   relational contract, not a bug. It does *not* bind an implementor whose
    ///   `close` is the no-op default below: with nothing to release there is
    ///   nothing to invalidate, so such a backend keeps serving, and the unit
    ///   test for the default asserts exactly that.
    /// - The **default body is a no-op**, meaning "this backend owns nothing
    ///   closable beyond memory". An adapter that does own OS resources must
    ///   override it, or it will leak invisibly.
    async fn close(&self) -> GraphDBResult<()> {
        Ok(())
    }

    /// The canonical roots of the embedded stores this engine holds open in
    /// this process, as claimed in `cognee_utils::store_claim` — empty for a
    /// backend that claims none (a server-backed or in-memory store) or once
    /// closed. The manager compares a refused open's path against these to
    /// tell its own engine from another holder.
    fn store_paths(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    /// Make everything written so far durable, **without** closing.
    ///
    /// The graph counterpart of the flush the vector store already does after
    /// every write. An embedded, file-backed graph (ladybug) keeps recent writes
    /// in an un-checkpointed `.wal` and only folds them into the main database
    /// file at a checkpoint; until then the data is visible to this process and
    /// nowhere else. A server-backed adapter has already committed, so for it
    /// this is nothing.
    ///
    /// Contract:
    /// - **Idempotent**, and cheap when there is nothing to flush.
    /// - **Not a close.** The handle stays usable: callers flush at a quiet point
    ///   (the end of a pipeline, an app being backgrounded) and keep working.
    ///   This is the distinction that matters on mobile, where closing the store
    ///   under an in-flight pipeline is its own, worse failure.
    /// - **Best effort — it must not fail the work that preceded it.** An
    ///   implementor reports a skipped or failed flush as `Ok(false)`, never as
    ///   `Err`; an `Err` here means the flush could not even be attempted.
    /// - The **default body is a no-op**, meaning "this backend has nothing
    ///   buffered that a restart would lose".
    ///
    /// # Returns
    ///
    /// `Ok(true)` when everything written is now durable — either because a
    /// checkpoint succeeded or because this backend never had anything
    /// buffered — and `Ok(false)` when a checkpoint was needed and did not
    /// happen. A caller that reports this outward (the `flush` op's
    /// `{"flushed": …}`) must report the value, not the fact that the call
    /// returned `Ok`: a failed checkpoint is deliberately not an `Err`, so `Ok`
    /// alone says nothing about durability.
    async fn flush(&self) -> GraphDBResult<bool> {
        Ok(true)
    }

    /// Check if the database is empty (no nodes).
    ///
    async fn is_empty(&self) -> GraphDBResult<bool>;

    /// Execute a raw database query.
    ///
    /// # Arguments
    /// * `query` - Query string (Cypher-like for Ladybug)
    /// * `params` - Query parameters
    ///
    async fn query(
        &self,
        query: &str,
        params: Option<HashMap<Cow<'static, str>, serde_json::Value>>,
    ) -> GraphDBResult<Vec<Vec<serde_json::Value>>>;

    /// Execute a raw query that must not change anything: not the graph, and
    /// nothing outside it (no file written or read, no extension installed or
    /// loaded, no database attached). A query that would is refused with an
    /// error before it runs.
    ///
    /// The CYPHER and NATURAL_LANGUAGE search types run their query text,
    /// which comes from the caller or from an LLM, through this method rather
    /// than [`query`](Self::query).
    ///
    /// The default **fails closed**: it refuses every query, so a backend
    /// that has not opted in serves no raw query to those search types. A
    /// backend that can enforce read-only execution overrides it. This is a
    /// Rust-only hardening: Python (topoteretes/cognee@351fc3274
    /// `cognee/modules/retrieval/cypher_search_retriever.py:64`) runs the
    /// query on its normal, writable adapter; for a query that only reads,
    /// the rows are the same.
    async fn query_read_only(
        &self,
        query: &str,
        params: Option<HashMap<Cow<'static, str>, serde_json::Value>>,
    ) -> GraphDBResult<Vec<Vec<serde_json::Value>>> {
        let _ = (query, params);
        Err(crate::GraphDBError::QueryError(
            "this graph backend does not support read-only raw queries \
             (GraphDBTrait::query_read_only), so it cannot serve the CYPHER and \
             NATURAL_LANGUAGE search types"
                .to_string(),
        ))
    }

    /// Delete the entire graph (all nodes and edges).
    ///
    async fn delete_graph(&self) -> GraphDBResult<()>;

    /// Check if a node exists by ID.
    ///
    async fn has_node(&self, node_id: &str) -> GraphDBResult<bool>;

    /// Add a single node (type-erased). Takes a pre-serialized JSON value.
    /// Prefer [`GraphDBTraitExt::add_node`] for typed access.
    async fn add_node_raw(&self, node: Value) -> GraphDBResult<()>;

    /// Add multiple nodes (type-erased). Takes pre-serialized JSON values.
    /// Prefer [`GraphDBTraitExt::add_nodes`] for typed access.
    ///
    /// An adapter may keep a stored node whose incoming copy differs only in
    /// what it treats as non-content (the Postgres adapter keeps an `Entity`'s
    /// first non-empty `description`); [`Self::replace_nodes_raw`] stores
    /// every node as given.
    async fn add_nodes_raw(&self, nodes: Vec<Value>) -> GraphDBResult<()>;

    /// Add multiple nodes, storing every node that already exists exactly as
    /// given (type-erased). Prefer [`GraphDBTraitExt::replace_nodes`] for
    /// typed access.
    ///
    /// The force path of [`Self::add_nodes_raw`], Python's
    /// `add_nodes(replace=True)` / `add_data_points(replace_nodes=True)`. An
    /// adapter may keep a stored node whose incoming copy differs only in what
    /// it treats as non-content: the Postgres adapter keeps an `Entity`'s first
    /// non-empty `description` across runs (SDK-1694 F1). A caller that changes
    /// such a property on purpose (an edited or merged description) writes
    /// through this method instead.
    ///
    /// The default forwards to [`Self::add_nodes_raw`], which is right for an
    /// adapter whose node writes always replace. A wrapper that forwards
    /// `add_nodes_raw` to an inner adapter must forward this one too, or the
    /// force path reaches the inner adapter's comparing write.
    async fn replace_nodes_raw(&self, nodes: Vec<Value>) -> GraphDBResult<()> {
        self.add_nodes_raw(nodes).await
    }

    /// Delete a node by ID.
    ///
    async fn delete_node(&self, node_id: &str) -> GraphDBResult<()>;

    /// Delete multiple nodes by IDs.
    ///
    async fn delete_nodes(&self, node_ids: &[String]) -> GraphDBResult<()>;

    /// Get a single node by ID.
    ///
    /// Returns None if node doesn't exist.
    ///
    async fn get_node(&self, node_id: &str) -> GraphDBResult<Option<NodeData>>;

    /// Get multiple nodes by IDs.
    ///
    /// The result is a *set* lookup, not a positional mapping. Implementations
    /// answer with a single set-based query, so:
    ///
    /// - ids missing from the store are simply absent from the result;
    /// - rows are in unspecified (storage) order, **not** `node_ids` order;
    /// - a repeated id yields one row, not one per occurrence.
    ///
    /// Key results by each row's own `"id"` field. Zipping them against
    /// `node_ids` pairs data with the wrong id as soon as any of the above
    /// applies, and does so silently.
    async fn get_nodes(&self, node_ids: &[String]) -> GraphDBResult<Vec<NodeData>>;

    /// Check if an edge exists between two nodes.
    ///
    /// # Arguments
    /// * `source_id` - Source node ID
    /// * `target_id` - Target node ID
    /// * `relationship_name` - Edge label/relationship type
    ///
    async fn has_edge(
        &self,
        source_id: &str,
        target_id: &str,
        relationship_name: &str,
    ) -> GraphDBResult<bool>;

    /// Check which edges exist from a list.
    ///
    /// Returns only edges that exist in the database.
    ///
    async fn has_edges(&self, edges: &[EdgeData]) -> GraphDBResult<Vec<EdgeData>>;

    /// Delete the edges with these `(source_id, target_id, relationship_name)`
    /// keys, keeping their endpoint nodes. Keys the graph does not hold are
    /// ignored. Port of Python's `delete_edge_triples`.
    ///
    /// Default implementation works through the per-node trait surface, as the
    /// default [`update_node_property`](GraphDBTrait::update_node_property)
    /// does: for each distinct source that has a matching edge it reads the
    /// node and its incident edges, deletes the node (which detaches every
    /// incident edge), re-adds it and restores the incident edges that are not
    /// being deleted. Backends should override it with a direct delete.
    ///
    /// **Deliberate difference from Python** (SDK-1565): Python's interface
    /// default raises `UnsupportedProvenanceCapability`
    /// (`graph_db_interface.py`), because its delete callers have somewhere
    /// else to go — a backend without graph provenance takes the ledger delete
    /// path, which removes nodes only, and the preference store falls back to
    /// a neutral rewrite. Rust has a single delete path: the dataset delete,
    /// the data delete, the run sweep (`delete_unowned_edges`), the preference
    /// store and the code-graph sweep all call this method with no fallback,
    /// so the default works instead of failing and every caller can rely on
    /// it. No production adapter uses it — ladybug, pg (and evokoa through
    /// it), the mock and the dataset router all override it — so it serves
    /// third-party backends, slowly (a node rewrite per distinct source) but
    /// correctly.
    ///
    /// **A backend whose `get_edges` does not report the stored direction MUST
    /// override this method** (the default restores the edges it read, so a
    /// fabricated direction would be written back). Ladybug is such a backend,
    /// and does.
    async fn delete_edge_triples(&self, edges: &[EdgeKey]) -> GraphDBResult<()> {
        if edges.is_empty() {
            return Ok(());
        }
        let remove: HashSet<(&str, &str, &str)> = edges
            .iter()
            .map(|(source, target, relationship)| {
                (source.as_str(), target.as_str(), relationship.as_str())
            })
            .collect();
        let mut seen_sources: HashSet<&str> = HashSet::new();
        for (source, _, _) in edges {
            if !seen_sources.insert(source.as_str()) {
                continue;
            }
            let incident = self.get_edges(source).await?;
            let is_removed =
                |(s, t, r, _): &EdgeData| remove.contains(&(s.as_str(), t.as_str(), r.as_str()));
            if !incident.iter().any(is_removed) {
                continue;
            }
            let Some(node) = self.get_node(source).await? else {
                continue;
            };
            let properties: serde_json::Map<String, Value> = node
                .into_iter()
                .map(|(key, value)| (key.into_owned(), value))
                .collect();
            let keep: Vec<EdgeData> = incident
                .into_iter()
                .filter(|edge| !is_removed(edge))
                .collect();
            self.delete_node(source).await?;
            self.add_node_raw(Value::Object(properties)).await?;
            if !keep.is_empty() {
                self.add_edges(&keep).await?;
            }
        }
        Ok(())
    }

    /// Add a single edge between two nodes.
    ///
    /// # Arguments
    /// * `source_id` - Source node ID
    /// * `target_id` - Target node ID
    /// * `relationship_name` - Edge label/relationship type
    /// * `properties` - Optional edge properties
    ///
    async fn add_edge(
        &self,
        source_id: &str,
        target_id: &str,
        relationship_name: &str,
        properties: Option<HashMap<Cow<'static, str>, serde_json::Value>>,
    ) -> GraphDBResult<()>;

    /// Add multiple edges in a batch operation.
    ///
    /// # Arguments
    /// * `edges` - Vector of EdgeData tuples
    ///
    async fn add_edges(&self, edges: &[EdgeData]) -> GraphDBResult<()>;

    /// Get all edges connected to a node.
    ///
    /// Returns edges in format: (source_id, target_id, relationship_name, properties)
    ///
    async fn get_edges(&self, node_id: &str) -> GraphDBResult<Vec<EdgeData>>;

    /// Every stored edge with at least one endpoint among `node_ids`: the
    /// edges a [`Self::delete_nodes`] of those ids takes with it.
    ///
    /// A delete reads them first to weigh the `EdgeType` points of the edges
    /// that cascade with the deleted nodes (SDK-709). An edge between two of
    /// the ids is returned once by the overrides; an unknown id adds nothing.
    ///
    /// The default asks [`Self::get_edges`] once per distinct id and drops
    /// repeats of an `(source, target, relationship)` key, so on a backend
    /// whose `get_edges` reports the queried node as the source an edge
    /// between two of the ids can come back once per direction. pgGraph
    /// overrides it with one batched query per chunk of ids and Ladybug with
    /// two (one per endpoint), in the stored direction.
    async fn get_incident_edges(&self, node_ids: &[String]) -> GraphDBResult<Vec<EdgeData>> {
        let mut seen_ids: HashSet<&str> = HashSet::new();
        let mut seen_edges: HashSet<EdgeKey> = HashSet::new();
        let mut out = Vec::new();
        for id in node_ids {
            if !seen_ids.insert(id.as_str()) {
                continue;
            }
            for edge in self.get_edges(id).await? {
                let key = (edge.0.clone(), edge.1.clone(), edge.2.clone());
                if seen_edges.insert(key) {
                    out.push(edge);
                }
            }
        }
        Ok(out)
    }

    /// The distinct non-blank `EdgeType` retrieval texts
    /// ([`crate::stored_edge_retrieval_text`]) of the edges
    /// [`Self::get_incident_edges`] returns for `node_ids`, sorted: all a
    /// delete needs from those edges to weigh their points (SDK-2041).
    ///
    /// The default folds [`Self::get_incident_edges`]. pgGraph overrides it
    /// with a query that returns each distinct `(relationship_name,
    /// edge_text)` pair instead of every edge's properties, and Ladybug folds
    /// the texts per chunk of ids instead of holding every edge, so a dataset
    /// delete no longer keeps all its edges' properties in memory.
    async fn get_incident_edge_retrieval_texts(
        &self,
        node_ids: &[String],
    ) -> GraphDBResult<Vec<String>> {
        let texts: std::collections::BTreeSet<String> = self
            .get_incident_edges(node_ids)
            .await?
            .iter()
            .map(|(_, _, relationship_name, properties)| {
                crate::stored_edge_retrieval_text(relationship_name, properties)
            })
            .filter(|text| !text.is_empty())
            .collect();
        Ok(texts.into_iter().collect())
    }

    /// Get all neighboring nodes (directly connected).
    ///
    async fn get_neighbors(&self, node_id: &str) -> GraphDBResult<Vec<NodeData>>;

    /// Get all connections (nodes + edges) for a node.
    ///
    /// Returns: Vec<(source_node, edge_properties, target_node)>
    ///
    async fn get_connections(
        &self,
        node_id: &str,
    ) -> GraphDBResult<
        Vec<(
            NodeData,
            HashMap<Cow<'static, str>, serde_json::Value>,
            NodeData,
        )>,
    >;

    /// Get all nodes and edges in the graph.
    ///
    /// Returns: (nodes, edges) where:
    /// - nodes: Vec<(node_id, properties)>
    /// - edges: Vec<(source_id, target_id, relationship_name, properties)>
    ///
    async fn get_graph_data(&self) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)>;

    /// Get graph metrics and statistics.
    ///
    /// Returns metrics like node count, edge count, density, etc.
    ///
    async fn get_graph_metrics(
        &self,
        include_optional: bool,
    ) -> GraphDBResult<HashMap<Cow<'static, str>, serde_json::Value>>;

    /// Get a filtered subgraph based on attribute filters.
    ///
    /// # Arguments
    /// * `attribute_filters` - Filters as key-value pairs
    ///
    async fn get_filtered_graph_data(
        &self,
        attribute_filters: &HashMap<Cow<'static, str>, Vec<serde_json::Value>>,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)>;

    /// Get subgraph for a specific set of nodes.
    ///
    /// # Arguments
    /// * `node_type` - Type name of nodes to retrieve
    /// * `node_names` - Names of specific nodes
    /// * `node_name_filter_operator` - "OR" to include neighbors of ANY named node,
    ///   "AND" to include only neighbors connected to ALL named nodes
    ///
    /// Returns nodes and edges connecting them.
    ///
    async fn get_nodeset_subgraph(
        &self,
        node_type: &str,
        node_names: &[String],
        node_name_filter_operator: &str,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)>;

    /// Find nodes of the given type that have exactly one edge (any direction).
    ///
    /// Used by hard-delete mode to locate orphaned Entity/EntityType nodes that
    /// are no longer meaningfully connected after a soft deletion.
    ///
    /// A self-loop counts twice, so a node whose only edge is a self-loop is
    /// not returned.
    ///
    /// The default ([`crate::default_degree_one_nodes`]) reads the whole graph
    /// through [`Self::get_graph_data`] and computes degrees in memory
    /// (O(N+E)). Ladybug and pgGraph override it with a query that reads only
    /// the nodes of `node_type` and their edges (SDK-2018).
    async fn get_degree_one_nodes(&self, node_type: &str) -> GraphDBResult<Vec<crate::GraphNode>> {
        crate::degree_one::default_degree_one_nodes(self, node_type).await
    }

    /// Which of the `EdgeType_relationship_name` points of `edge_texts` some
    /// stored edge still maps to (SDK-709).
    ///
    /// Port of Python's `GraphDBInterface.find_edge_texts_in_use`, keyed on
    /// point ids instead of raw text. Each of `edge_texts` is a retrieval text
    /// (blank ones have no point and are ignored); its point is
    /// [`cognee_models::EdgeType::deterministic_id`] of the trimmed text. A
    /// stored edge maps to [`cognee_models::EdgeType::point_id_for`] of its
    /// `edge_text` (when a JSON string) and its relationship name, the
    /// derivation cognify keys the points on. The result is the set of asked
    /// point ids that at least one stored edge maps to.
    ///
    /// Matching is on the point id, so it follows the id's normalisation:
    /// "Alice uses SQLite." keeps the point of "alice uses sqlite." in use,
    /// and a `works at` edge keeps the point of `works_at`. Python matches
    /// raw text and can free a point a surviving edge still needs (SDK-2001).
    /// A caller frees the point id of each asked text that is **not** in the
    /// result (and that no surviving ledger row claims); it must not compare
    /// the texts themselves.
    ///
    /// The default ([`crate::default_edge_type_points_in_use`]) reads the
    /// whole graph through [`Self::get_graph_data`], nodes included. Ladybug
    /// overrides it with a read of the two edge columns only (no node payload),
    /// and pgGraph with a query that returns only the edges that can match.
    async fn find_edge_type_points_in_use(
        &self,
        edge_texts: &[String],
    ) -> GraphDBResult<HashSet<uuid::Uuid>> {
        crate::edge_type_points::default_edge_type_points_in_use(self, edge_texts).await
    }

    /// Update a single property on a node.
    ///
    /// # Arguments
    /// * `node_id` - The node identifier
    /// * `key` - Property name
    /// * `value` - New property value
    ///
    /// Default implementation fetches the node and its edges, modifies the
    /// property, removes the old node (which may cascade-delete edges), re-adds
    /// the node, and restores the edges. Backends should override with an
    /// in-place `SET` operation for better performance and atomicity.
    async fn update_node_property(
        &self,
        node_id: &str,
        key: &str,
        value: serde_json::Value,
    ) -> GraphDBResult<()> {
        let node = self
            .get_node(node_id)
            .await?
            .ok_or_else(|| crate::GraphDBError::NodeError(format!("Node not found: {node_id}")))?;

        // Save edges before deleting the node, since delete_node may cascade.
        let edges = self.get_edges(node_id).await.unwrap_or_default();

        let mut props = serde_json::Map::new();
        for (k, v) in node {
            props.insert(k.into_owned(), v);
        }
        props.insert(key.to_string(), value);

        self.delete_node(node_id).await?;
        self.add_node_raw(Value::Object(props)).await?;

        // Restore edges that were removed by the cascade delete.
        if !edges.is_empty() {
            self.add_edges(&edges).await?;
        }

        Ok(())
    }

    /// Update a single property on an edge.
    ///
    /// # Arguments
    /// * `source_id` - Source node ID
    /// * `target_id` - Target node ID
    /// * `relationship_name` - Edge label/relationship type
    /// * `key` - Property name
    /// * `value` - New property value
    ///
    /// Default implementation is a no-op that logs a warning. Backends that
    /// support in-place edge property updates should override this method.
    async fn update_edge_property(
        &self,
        source_id: &str,
        target_id: &str,
        relationship_name: &str,
        key: &str,
        value: serde_json::Value,
    ) -> GraphDBResult<()> {
        let _ = (source_id, target_id, relationship_name, key, value);
        tracing::warn!(
            "update_edge_property not implemented for this backend; \
             edge {source_id} -> {target_id} ({relationship_name}) property {key} not updated"
        );
        Ok(())
    }

    /// Batch-fetch `feedback_weight` values for the given node IDs.
    ///
    /// Returns only IDs that exist and have a numeric `feedback_weight`
    /// property. IDs missing from the graph or missing the property are
    /// omitted from the result map.
    ///
    /// Default implementation calls [`get_node`] per id; backends should
    /// override with a single batch query for efficiency.
    async fn get_node_feedback_weights(
        &self,
        node_ids: &[String],
    ) -> GraphDBResult<HashMap<String, f64>> {
        let mut out = HashMap::with_capacity(node_ids.len());
        for id in node_ids {
            if let Some(node) = self.get_node(id).await?
                && let Some(v) = node.get("feedback_weight").and_then(|v| v.as_f64())
            {
                out.insert(id.clone(), v);
            }
        }
        Ok(out)
    }

    /// Batch-write `feedback_weight` values on the given nodes.
    ///
    /// Returns a map `node_id -> success` indicating whether each update
    /// succeeded. Default implementation delegates to `update_node_property`
    /// for each id; backends should override with a single batch query.
    async fn set_node_feedback_weights(
        &self,
        updates: &HashMap<String, f64>,
    ) -> GraphDBResult<HashMap<String, bool>> {
        let mut out = HashMap::with_capacity(updates.len());
        for (id, w) in updates {
            let ok = self
                .update_node_property(id, "feedback_weight", serde_json::json!(w))
                .await
                .is_ok();
            out.insert(id.clone(), ok);
        }
        Ok(out)
    }

    /// Whether this backend stores per-node truth-subspace state natively.
    ///
    /// The Rust counterpart of Python's `GraphCapabilities.supports_truth_state`
    /// (`cognee/modules/improve/capabilities.py`): `build_truth_subspace` probes
    /// it before any embedding call and skips with `backend_unsupported` when it
    /// is `false`. Defaults to `false` because a backend must opt in, exactly as
    /// a Python adapter must override the interface stubs. A backend returns
    /// `true` once it overrides [`get_node_truth_state`] and
    /// [`set_node_truth_state`] with a real batch implementation; a wrapper that
    /// delegates to an inner engine must forward this probe too, or the truth
    /// build silently skips on it.
    ///
    /// Async and fallible because a routing wrapper ([`DatasetRoutedGraphDB`])
    /// only knows its answer once it has resolved the scoped dataset's engine.
    /// An `Err` means that engine could not be reached at all — not that it
    /// lacks support — and the build reports it as `errored`, as Python does
    /// when `get_graph_engine()` raises.
    ///
    /// [`get_node_truth_state`]: GraphDBTrait::get_node_truth_state
    /// [`set_node_truth_state`]: GraphDBTrait::set_node_truth_state
    /// [`DatasetRoutedGraphDB`]: crate::DatasetRoutedGraphDB
    async fn supports_truth_state(&self) -> GraphDBResult<bool> {
        Ok(false)
    }

    /// Whether this backend stores feedback weights natively — the improve
    /// orchestrator's `feedback_weights` stage gate (Python's
    /// `GraphCapabilities.supports_feedback_weights`,
    /// `cognee/modules/improve/capabilities.py`).
    ///
    /// Every backend inherits [`set_node_feedback_weights`] and
    /// [`set_edge_feedback_weights`], so support cannot be inferred from them;
    /// a backend opts in here once it overrides both with a real
    /// implementation. Defaults to `false`. A wrapper that delegates to an
    /// inner engine must forward this probe, as for
    /// [`supports_truth_state`](GraphDBTrait::supports_truth_state), whose
    /// error semantics it shares.
    ///
    /// [`set_node_feedback_weights`]: GraphDBTrait::set_node_feedback_weights
    /// [`set_edge_feedback_weights`]: GraphDBTrait::set_edge_feedback_weights
    async fn supports_feedback_weights(&self) -> GraphDBResult<bool> {
        Ok(false)
    }

    /// Batch-fetch per-node truth-subspace state for the given node IDs.
    ///
    /// Unlike [`get_node_feedback_weights`], which omits nodes lacking the
    /// property, this method returns an entry for **every node that exists** in
    /// the graph, defaulting `truth_alignment` to `vec![]` and `truth_epoch` to
    /// the `-1` "never scored" sentinel when the properties are absent or
    /// malformed. Nodes not present in the graph are omitted.
    ///
    /// `truth_epoch` is read from either a JSON number or a numeric JSON string
    /// (e.g. `"3"`); anything else falls back to `-1`. `truth_alignment` is
    /// read from a JSON array (non-numeric elements dropped), else `vec![]`.
    ///
    /// Default implementation calls [`get_node`] per id; backends should
    /// override with a single batch query for efficiency.
    ///
    /// [`get_node`]: GraphDBTrait::get_node
    /// [`get_node_feedback_weights`]: GraphDBTrait::get_node_feedback_weights
    async fn get_node_truth_state(
        &self,
        node_ids: &[String],
    ) -> GraphDBResult<HashMap<String, NodeTruthState>> {
        let mut out = HashMap::with_capacity(node_ids.len());
        for id in node_ids {
            if let Some(node) = self.get_node(id).await? {
                out.insert(
                    id.clone(),
                    NodeTruthState {
                        truth_alignment: extract_truth_alignment(node.get("truth_alignment")),
                        truth_epoch: extract_truth_epoch(node.get("truth_epoch")),
                    },
                );
            }
        }
        Ok(out)
    }

    /// Batch-write per-node truth-subspace state on the given nodes.
    ///
    /// Stores `truth_alignment` as a JSON array of numbers and `truth_epoch` as
    /// a JSON number. Returns a map `node_id -> success`; an entry is `true`
    /// only if **both** the `truth_alignment` and `truth_epoch` writes succeed.
    ///
    /// The base-trait default issues two [`update_node_property`] round-trips
    /// per id (each of which may itself be a full delete+re-add on backends
    /// that do not override `update_node_property`), so backends should
    /// override with a single batch query for efficiency.
    ///
    /// [`update_node_property`]: GraphDBTrait::update_node_property
    async fn set_node_truth_state(
        &self,
        updates: &HashMap<String, NodeTruthState>,
    ) -> GraphDBResult<HashMap<String, bool>> {
        let mut out = HashMap::with_capacity(updates.len());
        for (id, state) in updates {
            let align_ok = self
                .update_node_property(
                    id,
                    "truth_alignment",
                    serde_json::json!(state.truth_alignment),
                )
                .await
                .is_ok();
            let epoch_ok = self
                .update_node_property(id, "truth_epoch", serde_json::json!(state.truth_epoch))
                .await
                .is_ok();
            out.insert(id.clone(), align_ok && epoch_ok);
        }
        Ok(out)
    }

    /// The edges the given `edge_object_id`s address, by id: an edge that
    /// stores the id, or one that stores no `edge_object_id` and whose triple
    /// generates it (an edge written before cognify stamped the id). See
    /// [`crate::edge_feedback`] for the rule; ids no edge has are omitted.
    ///
    /// The default reads the whole graph ([`get_graph_data`]) and matches in
    /// memory. Backends should override it with a query that reads only the
    /// edges carrying a wanted id and, when some id is still unmatched, the
    /// edges without a stored id.
    ///
    /// [`get_graph_data`]: GraphDBTrait::get_graph_data
    async fn find_edges_by_object_id(
        &self,
        edge_object_ids: &[String],
    ) -> GraphDBResult<HashMap<String, crate::EdgeObjectMatch>> {
        let mut matcher = crate::EdgeObjectIdMatcher::new(edge_object_ids);
        if matcher.is_empty() {
            return Ok(HashMap::new());
        }
        let (_nodes, edges) = self.get_graph_data().await?;
        // Stored ids first, so an edge that stores an id wins over another
        // whose triple merely generates it.
        for (source, target, relationship, properties) in &edges {
            if let Some(id) = crate::edge_feedback::stored_edge_object_id_value(
                properties.get(crate::edge_properties::EDGE_OBJECT_ID_KEY),
            ) {
                matcher.offer(
                    source,
                    target,
                    relationship,
                    Some(id),
                    properties.get(crate::edge_properties::FEEDBACK_WEIGHT_KEY),
                );
            }
        }
        if !matcher.unmatched().is_empty() {
            for (source, target, relationship, properties) in &edges {
                if crate::edge_feedback::stored_edge_object_id_value(
                    properties.get(crate::edge_properties::EDGE_OBJECT_ID_KEY),
                )
                .is_none()
                {
                    matcher.offer(
                        source,
                        target,
                        relationship,
                        None,
                        properties.get(crate::edge_properties::FEEDBACK_WEIGHT_KEY),
                    );
                }
            }
        }
        Ok(matcher.finish())
    }

    /// Batch-fetch the `feedback_weight` of the edges with the given
    /// `edge_object_id`s (Python's `get_edge_feedback_weights`).
    ///
    /// Every edge found by [`find_edges_by_object_id`] has an entry; an edge
    /// without a numeric `feedback_weight` reads as `0.5`, as in Python's
    /// adapters. Ids no edge has are omitted.
    ///
    /// [`find_edges_by_object_id`]: GraphDBTrait::find_edges_by_object_id
    async fn get_edge_feedback_weights(
        &self,
        edge_object_ids: &[String],
    ) -> GraphDBResult<HashMap<String, f64>> {
        Ok(self
            .find_edges_by_object_id(edge_object_ids)
            .await?
            .into_iter()
            .map(|(id, found)| (id, found.feedback_weight))
            .collect())
    }

    /// Batch-fetch the `feedback_weight` of the edges with the given
    /// `(source_id, target_id, relationship_name)` keys: the read a caller
    /// that resolved its `edge_object_id`s once with
    /// [`find_edges_by_object_id`] makes instead of resolving them again (see
    /// [`crate::edge_feedback`]). An edge without a numeric `feedback_weight`
    /// reads as `0.5`, as in [`get_edge_feedback_weights`]; keys no edge has
    /// are omitted.
    ///
    /// The default reads the edges of each distinct source ([`get_edges`])
    /// and keeps the ones whose stored triple is a wanted key, so a backend
    /// whose `get_edges` does not report the stored direction must override
    /// it. Backends should override it with one batched read anyway.
    ///
    /// [`find_edges_by_object_id`]: GraphDBTrait::find_edges_by_object_id
    /// [`get_edge_feedback_weights`]: GraphDBTrait::get_edge_feedback_weights
    /// [`get_edges`]: GraphDBTrait::get_edges
    async fn get_edge_feedback_weights_by_key(
        &self,
        keys: &[EdgeKey],
    ) -> GraphDBResult<HashMap<EdgeKey, f64>> {
        let wanted: HashSet<&EdgeKey> = keys.iter().collect();
        let mut out: HashMap<EdgeKey, f64> = HashMap::with_capacity(wanted.len());
        let mut sources: HashSet<&str> = HashSet::new();
        for (source, _, _) in keys {
            if !sources.insert(source.as_str()) {
                continue;
            }
            for (s, t, r, properties) in self.get_edges(source).await? {
                let key = (s, t, r);
                if wanted.contains(&key) && !out.contains_key(&key) {
                    let weight = crate::feedback_weight_or_default(
                        properties.get(crate::edge_properties::FEEDBACK_WEIGHT_KEY),
                    );
                    out.insert(key, weight);
                }
            }
        }
        Ok(out)
    }

    /// Batch-write `feedback_weight` on the edges with the given
    /// `edge_object_id`s (Python's `set_edge_feedback_weights`).
    ///
    /// Returns `edge_object_id -> success` for every requested id: `false`
    /// when no edge has it or the write failed. An edge found by the id its
    /// triple generates (it stores none) also gets that id stored, so the
    /// next lookup finds it directly; a failure of that second write is only
    /// logged, since the weight is what was asked for.
    ///
    /// The default resolves the ids with [`find_edges_by_object_id`] and
    /// writes through [`set_edge_feedback_weights_resolved`].
    ///
    /// [`find_edges_by_object_id`]: GraphDBTrait::find_edges_by_object_id
    /// [`set_edge_feedback_weights_resolved`]: GraphDBTrait::set_edge_feedback_weights_resolved
    async fn set_edge_feedback_weights(
        &self,
        updates: &HashMap<String, f64>,
    ) -> GraphDBResult<HashMap<String, bool>> {
        if updates.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Vec<String> = updates.keys().cloned().collect();
        let found = self.find_edges_by_object_id(&ids).await?;
        self.set_edge_feedback_weights_resolved(updates, &found)
            .await
    }

    /// [`set_edge_feedback_weights`] for ids a caller already resolved with
    /// [`find_edges_by_object_id`]: `found` maps ids to their edges (it may
    /// hold more ids than `updates`), so nothing is looked up again. Writes
    /// the weights through [`set_edge_feedback_weights_by_key`] and stores
    /// the id on an edge `found` matched by its generated id
    /// (`stored_object_id == false`).
    ///
    /// Returns `edge_object_id -> success` for every id of `updates`: `false`
    /// when `found` lacks it or the write failed.
    ///
    /// [`set_edge_feedback_weights`]: GraphDBTrait::set_edge_feedback_weights
    /// [`find_edges_by_object_id`]: GraphDBTrait::find_edges_by_object_id
    /// [`set_edge_feedback_weights_by_key`]: GraphDBTrait::set_edge_feedback_weights_by_key
    async fn set_edge_feedback_weights_resolved(
        &self,
        updates: &HashMap<String, f64>,
        found: &HashMap<String, crate::EdgeObjectMatch>,
    ) -> GraphDBResult<HashMap<String, bool>> {
        let mut out: HashMap<String, bool> = updates.keys().map(|id| (id.clone(), false)).collect();
        let targets: Vec<(&String, &crate::EdgeObjectMatch, f64)> = updates
            .iter()
            .filter_map(|(id, weight)| found.get(id).map(|edge| (id, edge, *weight)))
            .collect();
        if targets.is_empty() {
            return Ok(out);
        }
        let by_key: HashMap<EdgeKey, f64> = targets
            .iter()
            .map(|(_, edge, weight)| (edge.key.clone(), *weight))
            .collect();
        let written = self.set_edge_feedback_weights_by_key(&by_key).await?;
        for (id, edge, _) in targets {
            if written.get(&edge.key).copied().unwrap_or(false) {
                out.insert(id.clone(), true);
                if !edge.stored_object_id
                    && let Err(error) = self
                        .update_edge_property(
                            &edge.key.0,
                            &edge.key.1,
                            &edge.key.2,
                            crate::edge_properties::EDGE_OBJECT_ID_KEY,
                            serde_json::json!(id),
                        )
                        .await
                {
                    tracing::warn!(
                        edge_object_id = %id,
                        "could not store the edge_object_id of an edge written before it was \
                         stamped; it stays found by its generated id: {error}"
                    );
                }
            }
        }
        Ok(out)
    }

    /// Batch-write `feedback_weight` values on the edges with the given
    /// `(source_id, target_id, relationship_name)` keys — the write
    /// [`set_edge_feedback_weights`] resolves its ids to.
    ///
    /// Default implementation delegates to [`update_edge_property`] per
    /// edge. Backends with no edge-update support will silently succeed
    /// (because the default `update_edge_property` returns `Ok(())` with
    /// a warning).
    ///
    /// [`set_edge_feedback_weights`]: GraphDBTrait::set_edge_feedback_weights
    async fn set_edge_feedback_weights_by_key(
        &self,
        updates: &HashMap<EdgeKey, f64>,
    ) -> GraphDBResult<HashMap<EdgeKey, bool>> {
        let mut out = HashMap::with_capacity(updates.len());
        for (key, w) in updates {
            let ok = self
                .update_edge_property(
                    &key.0,
                    &key.1,
                    &key.2,
                    "feedback_weight",
                    serde_json::json!(w),
                )
                .await
                .is_ok();
            out.insert(key.clone(), ok);
        }
        Ok(out)
    }

    /// Retrieve a subgraph containing only the specified nodes and edges between them.
    ///
    /// Default implementation fetches the full graph and filters in memory.
    /// Backends may override this with a more efficient query.
    ///
    /// **This method has no production caller in this workspace** — only tests,
    /// and comments explaining why callers avoid it. Do not read the in-memory
    /// default as a live scaling hazard; triage passes have repeatedly
    /// rediscovered it as one. The scoped read the search path actually uses is
    /// [`GraphDBTrait::get_neighborhood`], which every real backend implements
    /// as a single bounded query — see the rationale in
    /// `cognee-search`'s `brute_force_triplet_search`, and commit `0d4fad7`
    /// (#148), which moved the corpus path off the full graph load.
    ///
    /// Note the semantics differ from Python's same-named method: this one keeps
    /// an edge only when **both** endpoints are in the id set (an induced
    /// subgraph), whereas Python's Ladybug adapter matches on `n.id IN $ids OR
    /// m.id IN $ids` (a 1-hop neighbourhood). Python's behavioural equivalent is
    /// `get_neighborhood`, not this method — so "make it match Python" is not a
    /// reason to override it here.
    async fn get_id_filtered_graph_data(
        &self,
        node_ids: &[String],
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        if node_ids.is_empty() {
            return Ok((vec![], vec![]));
        }
        let (all_nodes, all_edges) = self.get_graph_data().await?;
        let id_set: std::collections::HashSet<&str> = node_ids.iter().map(String::as_str).collect();

        let filtered_nodes: Vec<GraphNode> = all_nodes
            .into_iter()
            .filter(|(id, _)| id_set.contains(id.as_str()))
            .collect();

        let filtered_edges: Vec<EdgeData> = all_edges
            .into_iter()
            .filter(|(src, tgt, _, _)| {
                id_set.contains(src.as_str()) && id_set.contains(tgt.as_str())
            })
            .collect();

        Ok((filtered_nodes, filtered_edges))
    }

    /// Fetch **candidate** nodes whose type-ish label contains `needle`,
    /// without materialising the edge half of the graph.
    ///
    /// The predicate callers actually want is [`node_label_contains`]: any of
    /// [`NODE_LABEL_KEYS`] containing `needle` ASCII-case-insensitively, over
    /// both string and string-array values. That is a substring test across
    /// five keys, four of which live inside the JSON `properties` blob, so it
    /// is **not** expressible through
    /// [`get_filtered_graph_data`](GraphDBTrait::get_filtered_graph_data), whose
    /// contract is an exact `IN (…)` match on the `id`/`name`/`type` columns
    /// (`PgGraphAdapter` even rejects any other attribute name outright).
    ///
    /// So this method is deliberately specified as a *narrowing* read:
    /// implementations may return a **superset** of the exact predicate, and
    /// callers MUST re-apply [`node_label_contains`] to the rows that come
    /// back. The one guarantee every implementation owes is that no node
    /// matching the exact predicate is missing from the result.
    ///
    /// Avoiding the edge half is the *point* of the method, but it is a property
    /// of the overrides, not of the trait: the default below falls back to
    /// [`get_graph_data`](GraphDBTrait::get_graph_data) and takes its node half,
    /// so a backend that does not override this still reads every edge row —
    /// no worse than what the callers did by hand before, and it keeps
    /// out-of-tree backends compiling. `PgGraphAdapter` and `LadybugAdapter`
    /// override it and read nodes only.
    async fn get_candidate_nodes_by_label(&self, needle: &str) -> GraphDBResult<Vec<GraphNode>> {
        let _ = needle;
        Ok(self.get_graph_data().await?.0)
    }

    /// Fetch the raw k-hop neighborhood subgraph around a set of seed node ids.
    ///
    /// Returns every node reachable within `depth` hops of any seed, together
    /// with every edge whose endpoints are both in that resolved set, in the
    /// same `(nodes, edges)` shape as
    /// [`get_graph_data`](GraphDBTrait::get_graph_data). Edges preserve their
    /// **true stored** `(source_id, target_id)` direction; the caller is
    /// responsible for any partitioning (e.g. keeping only edges incident to a
    /// seed).
    ///
    /// Default implementation runs the same two phases as the real adapters
    /// (`PgGraphAdapter`'s recursive CTE, `LadybugAdapter`'s traversal), only
    /// through the per-node trait surface: an undirected BFS over
    /// [`get_edges`](GraphDBTrait::get_edges) resolves the id set out to
    /// `depth`, then a second pass re-reads the edges incident to every
    /// resolved node and keeps the ones whose **both** endpoints are resolved —
    /// the induced subgraph the contract above promises. Collecting edges
    /// during the walk instead (only the ones incident to the current frontier)
    /// silently omits edges between two nodes discovered at the same depth,
    /// which is exactly the outermost layer of every result.
    ///
    /// Backends should still override this with a single batched query: the
    /// default costs one `get_edges` round trip per resolved node plus one
    /// batched [`get_nodes`](GraphDBTrait::get_nodes).
    ///
    /// **A backend whose `get_edges` reports the queried node as the source
    /// regardless of the stored direction MUST override this method.** Ladybug
    /// is such a backend, and does. Phase 2 reads the incident edges of *both*
    /// endpoints of every internal edge, so on such a backend one stored edge
    /// arrives twice with opposite directions — `(a, b, rel)` from `a` and
    /// `(b, a, rel)` from `b` — and the `EdgeKey` dedup cannot collapse them,
    /// because for a well-behaved backend those two tuples are two genuinely
    /// different edges that both have to survive. The frontier-only walk this
    /// replaced emitted such an edge once, with one arbitrary direction; the
    /// failure is now a duplicate *and* a fabricated reverse, which a consumer
    /// like graph search would double-count. That is a louder version of the
    /// same underlying defect, not a new one, and it is not repairable here:
    /// direction is information only the backend has.
    ///
    /// What the default guarantees, given a `get_edges` that reports edges
    /// verbatim: the node set, the edge set, `relationship_name` and edge
    /// properties all match the overrides, including seed-to-seed edges at
    /// `depth == 0` (the previous frontier-only version returned no edges at
    /// all for that case). Edge tuples are passed through untouched, which is
    /// both why that holds and why the direction caveat above does.
    async fn get_neighborhood(
        &self,
        node_ids: &[String],
        depth: usize,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        if node_ids.is_empty() {
            return Ok((vec![], vec![]));
        }

        // Phase 1: resolve the id set by undirected BFS out to `depth`. The
        // edges read here only serve to find the next layer; keeping *them* as
        // the result is what dropped the same-depth edges.
        let mut resolved: HashSet<String> = HashSet::new();
        let mut frontier: Vec<String> = Vec::new();
        for id in node_ids {
            if resolved.insert(id.clone()) {
                frontier.push(id.clone());
            }
        }

        // Edges already fetched, keyed by the node they were fetched for, so
        // phase 2 only pays for the layer the BFS never expanded.
        let mut fetched: HashMap<String, Vec<EdgeData>> = HashMap::new();

        for _ in 0..depth {
            let mut next_frontier: Vec<String> = Vec::new();
            for id in &frontier {
                let incident = self.get_edges(id).await?;
                for (src, tgt, _, _) in &incident {
                    // Undirected step: whichever endpoint is not the queried
                    // node is a candidate for the next layer. A self-loop
                    // yields `id` itself, which is already resolved.
                    let neighbor = if src == id { tgt } else { src };
                    if resolved.insert(neighbor.clone()) {
                        next_frontier.push(neighbor.clone());
                    }
                }
                fetched.insert(id.clone(), incident);
            }
            if next_frontier.is_empty() {
                break;
            }
            frontier = next_frontier;
        }

        // Phase 2: the induced subgraph over `resolved`. Every edge of that set
        // is incident to at least one of its nodes, so reading the incident
        // edges of all of them and dropping the ones with an unresolved
        // endpoint yields exactly the induced edge set. Each surviving edge is
        // seen twice (once per endpoint), hence the `EdgeKey` dedup.
        //
        // Sorted ids keep the output order deterministic across runs, which a
        // `HashSet` iteration would not.
        let mut resolved_ids: Vec<String> = resolved.iter().cloned().collect();
        resolved_ids.sort();

        let mut edges: Vec<EdgeData> = Vec::new();
        let mut edge_keys: HashSet<EdgeKey> = HashSet::new();

        for id in &resolved_ids {
            let incident = match fetched.remove(id) {
                Some(incident) => incident,
                None => self.get_edges(id).await?,
            };
            for edge in incident {
                let (src, tgt, rel, _) = &edge;
                if !resolved.contains(src.as_str()) || !resolved.contains(tgt.as_str()) {
                    continue;
                }
                if edge_keys.insert((src.clone(), tgt.clone(), rel.clone())) {
                    edges.push(edge);
                }
            }
        }

        // One batched read for the node half. A resolved id with no row in the
        // node store is dropped, matching the overrides — their node halves
        // select from `graph_node`/`(n:Node)` and cannot invent a row either.
        let nodes: Vec<GraphNode> = self
            .get_nodes(&resolved_ids)
            .await?
            .into_iter()
            .filter_map(|data| {
                let id = data.get("id").and_then(|v| v.as_str())?.to_string();
                Some((id, data))
            })
            .collect();

        Ok((nodes, edges))
    }

    /// [`get_neighborhood`](GraphDBTrait::get_neighborhood) narrowed by
    /// `scope`: optionally fewer node / edge property keys per row, and
    /// optionally at most `max_neighbors_per_seed` non-seed neighbours per
    /// seed (depth 1 only). With [`NeighborhoodScope::default`] the result
    /// equals `get_neighborhood` exactly.
    ///
    /// The default implementation runs `get_neighborhood` and narrows the
    /// result client-side with [`apply_neighborhood_scope`], so every backend
    /// honours the same semantics; a backend may override it to narrow in
    /// the query instead (less IO), and must then return the same node set,
    /// edge set and kept properties as the default.
    async fn get_neighborhood_scoped(
        &self,
        node_ids: &[String],
        depth: usize,
        scope: &NeighborhoodScope,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        let (nodes, edges) = self.get_neighborhood(node_ids, depth).await?;
        Ok(apply_neighborhood_scope(
            node_ids, depth, nodes, edges, scope,
        ))
    }

    /// The `Timestamp` nodes whose period overlaps the half-open window
    /// `[start_ms, end_ms)`, in ms since the epoch (UTC); `None` leaves that
    /// side open. A timestamp's period is `[time_at, time_until)` (see
    /// `cognee_models::Timestamp`), so the test is `time_at < end` and
    /// `time_until > start`; a node without `time_until` spans one second.
    /// Ordered by `(time_at, id)`.
    ///
    /// Port of Python's `GraphDBInterface.get_timestamps_in_range`. The
    /// default scans [`get_graph_data`](GraphDBTrait::get_graph_data)
    /// ([`default_timestamps_in_range`](crate::default_timestamps_in_range));
    /// `LadybugAdapter`, `PgGraphAdapter` and `MockGraphDB` override it with a
    /// read of the `Timestamp` nodes alone, and must return the same set.
    async fn get_timestamps_in_range(
        &self,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
    ) -> GraphDBResult<Vec<WindowTimestamp>> {
        crate::temporal::default_timestamps_in_range(self, start_ms, end_ms).await
    }

    /// Which of the given candidates are attached to a `Timestamp` inside the
    /// half-open window `[start_ms, end_ms)` (ms since the epoch, UTC; `None`
    /// leaves a side open).
    ///
    /// A chunk is anchored when it has an edge into a matching timestamp, or
    /// `contains` an `Entity` that has any edge into one — an entity anchored
    /// to a time carries it into every chunk that mentions it. An entity is
    /// anchored when any of its edges points at a matching timestamp; the
    /// relationship name is not inspected. See [`TemporalAnchors`] for the
    /// result.
    ///
    /// Reading from the candidate side keeps the cost proportional to the
    /// candidate count whatever the window matches. Port of Python's
    /// `GraphDBInterface.get_temporal_anchors`. The default walks
    /// [`get_neighborhood`](GraphDBTrait::get_neighborhood)
    /// ([`default_temporal_anchors`](crate::default_temporal_anchors));
    /// `LadybugAdapter`, `PgGraphAdapter` and `MockGraphDB` override it with
    /// a native query, and must return the same anchors.
    async fn get_temporal_anchors(
        &self,
        chunk_ids: &[String],
        entity_ids: &[String],
        start_ms: Option<i64>,
        end_ms: Option<i64>,
    ) -> GraphDBResult<TemporalAnchors> {
        crate::temporal::default_temporal_anchors(self, chunk_ids, entity_ids, start_ms, end_ms)
            .await
    }

    /// Ids of up to `top_k` well-connected nodes, to seed a graph view when
    /// the caller names no seed. Port of Python's
    /// `GraphDBInterface.get_top_degree_node_ids` (SDK-610).
    ///
    /// Ranked by degree (edges in either direction; a self-loop counts
    /// twice), highest first, ties by id in byte order; when fewer than
    /// `top_k` nodes have an edge, nodes without one fill the rest in id
    /// order, so an edgeless graph with nodes still yields seeds.
    ///
    /// **Approximate by contract**, as in Python: a native override ranks a
    /// bounded sample of [`DEGREE_SEED_EDGE_SAMPLE_ROWS`] stored edges rather
    /// than the whole edge table, because an exact aggregate does not scale
    /// (57 s and 8.5 GB of temp on a 35.6M-edge graph). Below that many edges
    /// the sample is the whole table and every implementation returns the
    /// same ids. Callers must treat the result as "some nodes worth starting
    /// from", not as a ranking.
    ///
    /// `top_k` must be positive ([`GraphDBError::InvalidArgument`]
    /// otherwise). The default reads the whole graph
    /// ([`default_top_degree_node_ids`]); `LadybugAdapter` and
    /// `PgGraphAdapter` override it with the sampled aggregate.
    ///
    /// [`DEGREE_SEED_EDGE_SAMPLE_ROWS`]: crate::DEGREE_SEED_EDGE_SAMPLE_ROWS
    /// [`GraphDBError::InvalidArgument`]: crate::GraphDBError::InvalidArgument
    /// [`default_top_degree_node_ids`]: crate::default_top_degree_node_ids
    async fn get_top_degree_node_ids(&self, top_k: usize) -> GraphDBResult<Vec<String>> {
        crate::bounded::default_top_degree_node_ids(self, top_k).await
    }

    /// The neighbourhood of `node_ids` within `depth` hops, capped at
    /// `max_nodes` nodes: what a graph view reads instead of the unbounded
    /// [`get_neighborhood`](GraphDBTrait::get_neighborhood). Port of Python's
    /// `GraphDBInterface.iter_bounded_neighborhood` (SDK-786), returned whole;
    /// [`BoundedNeighborhood::into_chunks`] gives Python's chunks.
    ///
    /// Membership is the seeds that exist, in the given order, then nodes hop
    /// by hop with the budget shared round robin over the frontier — the
    /// exact rule is documented on [`BoundedNeighborhood`], and every
    /// implementation must follow it, so a native override
    /// returns the same nodes, hops and edges as the default. Edges are every
    /// stored edge between two members, once, in stored direction.
    ///
    /// `property_keys = None` returns every property; a list keeps only those
    /// keys plus `id`, `name` and `type`. `depth` and `max_nodes` must be
    /// positive ([`GraphDBError::InvalidArgument`] otherwise), checked before
    /// anything is read; no seeds yields an empty result.
    ///
    /// The default ([`default_bounded_neighborhood`]) reads the whole
    /// `depth`-hop neighbourhood and caps it in memory. `LadybugAdapter` and
    /// `PgGraphAdapter` override it to walk ids only, stop at `max_nodes`, and
    /// read node content for the members alone.
    ///
    /// [`BoundedNeighborhood`]: crate::BoundedNeighborhood
    /// [`BoundedNeighborhood::into_chunks`]: crate::BoundedNeighborhood::into_chunks
    /// [`GraphDBError::InvalidArgument`]: crate::GraphDBError::InvalidArgument
    /// [`default_bounded_neighborhood`]: crate::default_bounded_neighborhood
    async fn get_bounded_neighborhood(
        &self,
        node_ids: &[String],
        depth: usize,
        max_nodes: usize,
        property_keys: Option<&[String]>,
    ) -> GraphDBResult<crate::BoundedNeighborhood> {
        crate::bounded::default_bounded_neighborhood(
            self,
            node_ids,
            depth,
            max_nodes,
            property_keys,
        )
        .await
    }

    /// The EntityType name each of `entity_ids` points to through an
    /// outgoing `is_a` edge, keyed by entity id. Port of Python's
    /// `GraphDBInterface.get_entity_type_names` (SDK-794): a bounded view uses
    /// it to label entities whose EntityType node was not admitted.
    ///
    /// Only targets whose `type` is `EntityType` and whose name is non-empty
    /// count; an entity without one is absent. An entity with several such
    /// targets maps to the smallest name (Python leaves this to row order).
    /// Reads one hop, never outward from a type node.
    ///
    /// The default ([`default_entity_type_names`]) reads the entities' whole
    /// one-hop neighbourhood; `LadybugAdapter` and `PgGraphAdapter` read just the `is_a` edges and
    /// the target names in one query per batch.
    ///
    /// [`default_entity_type_names`]: crate::default_entity_type_names
    async fn get_entity_type_names(
        &self,
        entity_ids: &[String],
    ) -> GraphDBResult<HashMap<String, String>> {
        crate::bounded::default_entity_type_names(self, entity_ids).await
    }

    /// How many edges touch each of `node_ids`, counted up to `at_most`.
    /// Port of Python's `GraphDBInterface.count_relations` (SDK-1819): hybrid
    /// search finds the hubs it does not read whole with it.
    ///
    /// Keyed by every distinct id asked; a node with more edges than
    /// `at_most` reports `at_most`, and a node that is not in the graph
    /// reports 0. Each edge counts once, in either direction; a self-loop
    /// counts once.
    ///
    /// The default ([`default_count_relations`]) reads each node's incident
    /// edges. `LadybugAdapter` and `PgGraphAdapter` stop counting at
    /// `at_most` in the query, so a node with many edges costs no more to
    /// probe than one with `at_most`.
    ///
    /// [`default_count_relations`]: crate::default_count_relations
    async fn count_relations(
        &self,
        node_ids: &[String],
        at_most: usize,
    ) -> GraphDBResult<HashMap<String, usize>> {
        crate::hub_reads::default_count_relations(self, node_ids, at_most).await
    }

    /// The edges with one end in `node_ids` and the other in `other_ids`,
    /// either way round, in stored direction and once each, and the nodes at
    /// their ends, in the form [`get_neighborhood`](Self::get_neighborhood)
    /// returns. Port of Python's `GraphDBInterface.get_edges_between`
    /// (SDK-1819): hybrid search reads a hub's relations to the nodes nearest
    /// a question with it. Either set empty gives nothing.
    ///
    /// The default ([`default_edges_between`]) filters the one-hop
    /// neighbourhood of `node_ids`. `LadybugAdapter` reads the edges of
    /// `other_ids` and `PgGraphAdapter` looks the edges up from both sets
    /// through the edge primary key, so the read does not grow with the other
    /// edges of a node in `node_ids`.
    ///
    /// [`default_edges_between`]: crate::default_edges_between
    async fn get_edges_between(
        &self,
        node_ids: &[String],
        other_ids: &[String],
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        crate::hub_reads::default_edges_between(self, node_ids, other_ids).await
    }

    /// The one-hop neighbourhood of `node_ids` through edges of
    /// `edge_types`: the seeds that exist, the nodes one such edge away from
    /// a seed (either direction), and every stored edge between two of them,
    /// of any type, in the form [`get_neighborhood`](Self::get_neighborhood)
    /// returns. No `edge_types` is no filter, the same as `get_neighborhood`
    /// at depth 1. Python's `get_neighborhood(node_ids, depth=1,
    /// edge_types=...)`; hybrid search reads a hub's `is_a` edges with it
    /// (SDK-1819).
    ///
    /// The default ([`default_neighborhood_by_edge_types`]) reads the seeds'
    /// incident edges. `LadybugAdapter` and `PgGraphAdapter` filter the
    /// relationship in the query, so edges of other types never leave the
    /// store.
    ///
    /// [`default_neighborhood_by_edge_types`]: crate::default_neighborhood_by_edge_types
    async fn get_neighborhood_by_edge_types(
        &self,
        node_ids: &[String],
        edge_types: &[String],
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        crate::hub_reads::default_neighborhood_by_edge_types(self, node_ids, edge_types).await
    }
}

/// Narrowing options for [`GraphDBTrait::get_neighborhood_scoped`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeighborhoodScope {
    /// Keep only these node property keys (plus `id`, `name` and `type`,
    /// which every backend returns). `None` keeps every property. A listed
    /// key whose stored value is JSON `null` may be omitted by an override.
    pub node_properties: Option<Vec<String>>,
    /// Keep only these edge property keys. `None` keeps every property.
    pub edge_properties: Option<Vec<String>>,
    /// Depth 1 only: per seed, keep every neighbour that is itself a seed plus
    /// at most this many other neighbours — the ones with the smallest ids
    /// (byte order) — then return the subgraph induced on the seeds and the
    /// kept neighbours. Changes results (hub fan-out is truncated), so it is
    /// opt-in. Ignored for other depths.
    pub max_neighbors_per_seed: Option<usize>,
}

impl NeighborhoodScope {
    /// Whether this scope narrows nothing.
    pub fn is_noop(&self) -> bool {
        self.node_properties.is_none()
            && self.edge_properties.is_none()
            && self.max_neighbors_per_seed.is_none()
    }
}

/// The reference semantics of [`GraphDBTrait::get_neighborhood_scoped`]:
/// narrow a full `get_neighborhood(seeds, depth)` result by `scope`.
pub fn apply_neighborhood_scope(
    seeds: &[String],
    depth: usize,
    mut nodes: Vec<GraphNode>,
    mut edges: Vec<EdgeData>,
    scope: &NeighborhoodScope,
) -> (Vec<GraphNode>, Vec<EdgeData>) {
    if let (Some(cap), 1) = (scope.max_neighbors_per_seed, depth) {
        let seed_set: HashSet<&str> = seeds.iter().map(String::as_str).collect();
        let mut per_seed: HashMap<&str, std::collections::BTreeSet<&str>> = HashMap::new();
        for (src, tgt, _, _) in &edges {
            for (a, b) in [(src.as_str(), tgt.as_str()), (tgt.as_str(), src.as_str())] {
                if seed_set.contains(a) && !seed_set.contains(b) {
                    per_seed.entry(a).or_default().insert(b);
                }
            }
        }
        let mut keep: HashSet<String> = seeds.iter().cloned().collect();
        for nbrs in per_seed.values() {
            keep.extend(nbrs.iter().take(cap).map(|s| (*s).to_string()));
        }
        nodes.retain(|(id, _)| keep.contains(id));
        edges.retain(|(src, tgt, _, _)| keep.contains(src) && keep.contains(tgt));
    }
    if let Some(keys) = &scope.node_properties {
        for (_, data) in &mut nodes {
            data.retain(|k, _| {
                matches!(k.as_ref(), "id" | "name" | "type") || keys.iter().any(|x| x == k)
            });
        }
    }
    if let Some(keys) = &scope.edge_properties {
        for (_, _, _, props) in &mut edges {
            props.retain(|k, _| keys.iter().any(|x| x == k));
        }
    }
    (nodes, edges)
}

/// Extension trait providing generic convenience methods on top of [`GraphDBTrait`].
/// Auto-implemented for all types that implement `GraphDBTrait`.
#[async_trait]
pub trait GraphDBTraitExt: GraphDBTrait {
    /// Add a single node to the graph.
    async fn add_node<T: Serialize + Sync>(&self, node: &T) -> GraphDBResult<()> {
        let value = serde_json::to_value(node).map_err(|e| {
            crate::GraphDBError::QueryError(format!("Failed to serialize node: {e}"))
        })?;
        self.add_node_raw(value).await
    }

    /// Add multiple nodes in a batch operation.
    async fn add_nodes<T: Serialize + Sync>(&self, nodes: &[&T]) -> GraphDBResult<()> {
        let values: Vec<Value> = nodes
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|e| {
                crate::GraphDBError::QueryError(format!("Failed to serialize nodes: {e}"))
            })?;
        self.add_nodes_raw(values).await
    }

    /// Add multiple nodes, storing every node that already exists exactly as
    /// given — see [`GraphDBTrait::replace_nodes_raw`].
    async fn replace_nodes<T: Serialize + Sync>(&self, nodes: &[&T]) -> GraphDBResult<()> {
        let values: Vec<Value> = nodes
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|e| {
                crate::GraphDBError::QueryError(format!("Failed to serialize nodes: {e}"))
            })?;
        self.replace_nodes_raw(values).await
    }
}

impl<T: GraphDBTrait + ?Sized> GraphDBTraitExt for T {}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use crate::mock::MockGraphDB;

    fn node(id: &str, extra: &[(&str, Value)]) -> GraphNode {
        let mut d = NodeData::new();
        d.insert(Cow::Borrowed("id"), Value::from(id));
        d.insert(Cow::Borrowed("name"), Value::from(id));
        d.insert(Cow::Borrowed("type"), Value::from("T"));
        for (k, v) in extra {
            d.insert(Cow::Owned((*k).to_string()), v.clone());
        }
        (id.to_string(), d)
    }

    fn edge(a: &str, b: &str) -> EdgeData {
        let mut p = HashMap::new();
        p.insert(Cow::Borrowed("edge_text"), Value::from(format!("{a}-{b}")));
        p.insert(Cow::Borrowed("weight"), Value::from(1));
        (a.to_string(), b.to_string(), "r".to_string(), p)
    }

    #[test]
    fn neighborhood_scope_default_is_identity_and_cap_keeps_seed_edges() {
        let seeds = vec!["s1".to_string(), "s2".to_string()];
        let nodes: Vec<GraphNode> = ["s1", "s2", "a", "b", "c"]
            .iter()
            .map(|i| node(i, &[("text", Value::from("t")), ("big", Value::from(1))]))
            .collect();
        let edges = vec![
            edge("s1", "s2"),
            edge("s1", "c"),
            edge("b", "s1"),
            edge("s1", "a"),
            edge("a", "b"),
        ];
        let (n0, e0) = apply_neighborhood_scope(
            &seeds,
            1,
            nodes.clone(),
            edges.clone(),
            &NeighborhoodScope::default(),
        );
        assert_eq!((n0.len(), e0.len()), (nodes.len(), edges.len()));

        // Cap 2: s1 keeps its seed neighbour s2 plus the two smallest
        // non-seed neighbours (a, b); c is dropped, a-b stays (induced).
        let scope = NeighborhoodScope {
            max_neighbors_per_seed: Some(2),
            node_properties: Some(vec!["text".to_string()]),
            edge_properties: Some(vec!["edge_text".to_string()]),
        };
        let (n, e) = apply_neighborhood_scope(&seeds, 1, nodes, edges, &scope);
        let mut ids: Vec<&str> = n.iter().map(|(i, _)| i.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["a", "b", "s1", "s2"]);
        assert_eq!(e.len(), 4);
        assert!(
            n.iter()
                .all(|(_, d)| d.len() == 4 && d.contains_key("text"))
        );
        assert!(e.iter().all(|(_, _, _, p)| p.len() == 1));
    }

    /// Delegating wrapper that forwards every *required* trait method to an
    /// inner [`MockGraphDB`] but deliberately does NOT override
    /// `get_node_truth_state`, `set_node_truth_state`, or
    /// `update_node_property` — so exercising those on this type runs the
    /// base-trait DEFAULT implementations (the mock overrides them, so it
    /// cannot cover the default path itself).
    #[derive(Default)]
    struct DefaultImplDb(MockGraphDB);

    #[async_trait]
    impl GraphDBTrait for DefaultImplDb {
        async fn initialize(&self) -> GraphDBResult<()> {
            self.0.initialize().await
        }
        async fn is_empty(&self) -> GraphDBResult<bool> {
            self.0.is_empty().await
        }
        async fn query(
            &self,
            query: &str,
            params: Option<HashMap<Cow<'static, str>, Value>>,
        ) -> GraphDBResult<Vec<Vec<Value>>> {
            self.0.query(query, params).await
        }
        async fn delete_graph(&self) -> GraphDBResult<()> {
            self.0.delete_graph().await
        }
        async fn has_node(&self, node_id: &str) -> GraphDBResult<bool> {
            self.0.has_node(node_id).await
        }
        async fn add_node_raw(&self, node: Value) -> GraphDBResult<()> {
            self.0.add_node_raw(node).await
        }
        async fn add_nodes_raw(&self, nodes: Vec<Value>) -> GraphDBResult<()> {
            self.0.add_nodes_raw(nodes).await
        }
        async fn delete_node(&self, node_id: &str) -> GraphDBResult<()> {
            self.0.delete_node(node_id).await
        }
        async fn delete_nodes(&self, node_ids: &[String]) -> GraphDBResult<()> {
            self.0.delete_nodes(node_ids).await
        }
        async fn get_node(&self, node_id: &str) -> GraphDBResult<Option<NodeData>> {
            self.0.get_node(node_id).await
        }
        async fn get_nodes(&self, node_ids: &[String]) -> GraphDBResult<Vec<NodeData>> {
            self.0.get_nodes(node_ids).await
        }
        async fn has_edge(
            &self,
            source_id: &str,
            target_id: &str,
            relationship_name: &str,
        ) -> GraphDBResult<bool> {
            self.0
                .has_edge(source_id, target_id, relationship_name)
                .await
        }
        async fn has_edges(&self, edges: &[EdgeData]) -> GraphDBResult<Vec<EdgeData>> {
            self.0.has_edges(edges).await
        }
        async fn add_edge(
            &self,
            source_id: &str,
            target_id: &str,
            relationship_name: &str,
            properties: Option<HashMap<Cow<'static, str>, Value>>,
        ) -> GraphDBResult<()> {
            self.0
                .add_edge(source_id, target_id, relationship_name, properties)
                .await
        }
        async fn add_edges(&self, edges: &[EdgeData]) -> GraphDBResult<()> {
            self.0.add_edges(edges).await
        }
        async fn get_edges(&self, node_id: &str) -> GraphDBResult<Vec<EdgeData>> {
            self.0.get_edges(node_id).await
        }
        async fn get_neighbors(&self, node_id: &str) -> GraphDBResult<Vec<NodeData>> {
            self.0.get_neighbors(node_id).await
        }
        async fn get_connections(
            &self,
            node_id: &str,
        ) -> GraphDBResult<Vec<(NodeData, HashMap<Cow<'static, str>, Value>, NodeData)>> {
            self.0.get_connections(node_id).await
        }
        async fn get_graph_data(&self) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
            self.0.get_graph_data().await
        }
        async fn get_graph_metrics(
            &self,
            include_optional: bool,
        ) -> GraphDBResult<HashMap<Cow<'static, str>, Value>> {
            self.0.get_graph_metrics(include_optional).await
        }
        async fn get_filtered_graph_data(
            &self,
            attribute_filters: &HashMap<Cow<'static, str>, Vec<Value>>,
        ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
            self.0.get_filtered_graph_data(attribute_filters).await
        }
        async fn get_nodeset_subgraph(
            &self,
            node_type: &str,
            node_names: &[String],
            node_name_filter_operator: &str,
        ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
            self.0
                .get_nodeset_subgraph(node_type, node_names, node_name_filter_operator)
                .await
        }
    }

    /// Seed a small graph on `db`: nodes `ids`, edges `edges`.
    async fn seed(db: &DefaultImplDb, ids: &[&str], edges: &[(&str, &str, &str)]) {
        for id in ids {
            db.add_node_raw(serde_json::json!({"id": *id, "name": *id, "type": "T"}))
                .await
                .unwrap();
        }
        for (src, tgt, rel) in edges {
            db.add_edge(src, tgt, rel, None).await.unwrap();
        }
    }

    fn edge_keys(edges: &[EdgeData]) -> Vec<EdgeKey> {
        let mut keys: Vec<EdgeKey> = edges
            .iter()
            .map(|(s, t, r, _)| (s.clone(), t.clone(), r.clone()))
            .collect();
        keys.sort();
        keys
    }

    fn node_ids(nodes: &[GraphNode]) -> Vec<String> {
        let mut ids: Vec<String> = nodes.iter().map(|(id, _)| id.clone()).collect();
        ids.sort();
        ids
    }

    /// A backend that does not override `query_read_only` refuses every raw
    /// query there, a plain read included: an external provider is never
    /// handed caller or LLM query text until it opts in (SDK-2000).
    #[tokio::test]
    async fn default_query_read_only_fails_closed() {
        let db = DefaultImplDb::default();
        let err = db
            .query_read_only("MATCH (n) RETURN n", None)
            .await
            .expect_err("the default refuses");
        assert!(err.to_string().contains("query_read_only"), "{err}");
    }

    /// The contract says "every edge whose endpoints are both in that resolved
    /// set". The frontier-only walk this replaced never queried the outermost
    /// layer, so `b -> c` — both ends at depth 1 — went missing.
    #[tokio::test]
    async fn default_neighborhood_returns_the_induced_subgraph() {
        let db = DefaultImplDb::default();
        seed(
            &db,
            &["a", "b", "c"],
            &[("a", "b", "r1"), ("a", "c", "r2"), ("b", "c", "r3")],
        )
        .await;

        let (nodes, edges) = db
            .get_neighborhood(&["a".to_string()], 1)
            .await
            .expect("neighborhood");

        assert_eq!(node_ids(&nodes), vec!["a", "b", "c"]);
        assert_eq!(
            edge_keys(&edges),
            vec![
                ("a".to_string(), "b".to_string(), "r1".to_string()),
                ("a".to_string(), "c".to_string(), "r2".to_string()),
                ("b".to_string(), "c".to_string(), "r3".to_string()),
            ],
            "the edge between the two depth-1 nodes must be included"
        );
    }

    /// `depth == 0` used to return the seeds with no edges at all, which is not
    /// what `PgGraphAdapter`/`LadybugAdapter`/`MockGraphDB` do — they return the
    /// seed-to-seed edges. The default now agrees with them.
    #[tokio::test]
    async fn default_neighborhood_includes_seed_to_seed_edges_at_depth_zero() {
        let db = DefaultImplDb::default();
        seed(&db, &["a", "b", "c"], &[("a", "b", "r1"), ("b", "c", "r2")]).await;

        let (nodes, edges) = db
            .get_neighborhood(&["a".to_string(), "b".to_string()], 0)
            .await
            .expect("neighborhood");

        assert_eq!(node_ids(&nodes), vec!["a", "b"]);
        assert_eq!(
            edge_keys(&edges),
            vec![("a".to_string(), "b".to_string(), "r1".to_string())],
        );
    }

    /// Edges are read through `get_edges`, which carries the relationship name;
    /// the previous walk read them through `get_connections`, which does not, so
    /// every edge came back with an empty `relationship_name` and two parallel
    /// edges collapsed into one.
    #[tokio::test]
    async fn default_neighborhood_preserves_relationship_names_and_direction() {
        let db = DefaultImplDb::default();
        seed(
            &db,
            &["a", "b"],
            &[("b", "a", "authored"), ("b", "a", "reviewed")],
        )
        .await;

        let (_, edges) = db
            .get_neighborhood(&["a".to_string()], 1)
            .await
            .expect("neighborhood");

        assert_eq!(
            edge_keys(&edges),
            vec![
                ("b".to_string(), "a".to_string(), "authored".to_string()),
                ("b".to_string(), "a".to_string(), "reviewed".to_string()),
            ],
            "both parallel edges survive, with the stored b -> a direction"
        );
    }

    /// The depth boundary itself is an equivalence pin — the frontier-only walk
    /// stopped at `depth` too, and dropped the edge leaving the set rather than
    /// dragging its far endpoint in. The `relationship_name` in the expectation
    /// is not: that half fails before the fix.
    #[tokio::test]
    async fn default_neighborhood_stops_at_depth_and_drops_dangling_edges() {
        let db = DefaultImplDb::default();
        seed(&db, &["a", "b", "c"], &[("a", "b", "r1"), ("b", "c", "r2")]).await;

        let (nodes, edges) = db
            .get_neighborhood(&["a".to_string()], 1)
            .await
            .expect("neighborhood");

        assert_eq!(node_ids(&nodes), vec!["a", "b"]);
        assert_eq!(
            edge_keys(&edges),
            vec![("a".to_string(), "b".to_string(), "r1".to_string())],
        );
    }

    /// Equivalence pin (passes before and after the fix): an isolated seed still
    /// appears as a node, and a seed with no row in the store is still dropped,
    /// matching every override. The seed half moved from a per-seed `get_node`
    /// to one batched `get_nodes`, so it is worth holding in place.
    #[tokio::test]
    async fn default_neighborhood_keeps_isolated_seeds_and_drops_unknown_ids() {
        let db = DefaultImplDb::default();
        seed(&db, &["lonely"], &[]).await;

        let (nodes, edges) = db
            .get_neighborhood(&["lonely".to_string(), "ghost".to_string()], 1)
            .await
            .expect("neighborhood");

        assert_eq!(node_ids(&nodes), vec!["lonely"]);
        assert!(edges.is_empty());
    }

    #[test]
    fn node_label_contains_scans_every_label_key_case_insensitively() {
        use serde_json::json;

        let mut data = NodeData::new();
        data.insert(Cow::Borrowed("type"), json!("DocumentChunk"));
        assert!(!node_label_contains(&data, "interaction"));

        // A key that only exists inside the JSON properties blob still counts.
        data.insert(Cow::Borrowed("kind"), json!("UserINTERACTION"));
        assert!(node_label_contains(&data, "interaction"));

        // Array-valued labels (Neo4j-style multi-label) match element-wise.
        let mut arr = NodeData::new();
        arr.insert(Cow::Borrowed("labels"), json!(["Node", "CodingRule"]));
        assert!(node_label_contains(&arr, "rule"));
        assert!(!node_label_contains(&arr, "interaction"));

        // Non-string values are ignored rather than stringified.
        let mut num = NodeData::new();
        num.insert(Cow::Borrowed("kind"), json!(42));
        assert!(!node_label_contains(&num, "4"));

        // Keys outside NODE_LABEL_KEYS are not consulted.
        let mut other = NodeData::new();
        other.insert(Cow::Borrowed("text"), json!("a rule about rules"));
        assert!(!node_label_contains(&other, "rule"));
    }

    /// The needle's case is normalised by the function, not demanded of the
    /// caller. When it was a precondition, `PgGraphAdapter` (which lowercases
    /// the needle for its own SQL) returned candidate rows that this post-filter
    /// then discarded every one of — a silently empty result on a public method.
    #[test]
    fn node_label_contains_normalises_the_needles_own_case() {
        use serde_json::json;

        let mut data = NodeData::new();
        data.insert(Cow::Borrowed("kind"), json!("UserInteraction"));
        for needle in ["interaction", "Interaction", "INTERACTION", "InterAction"] {
            assert!(
                node_label_contains(&data, needle),
                "needle {needle:?} must match regardless of case"
            );
        }

        let mut arr = NodeData::new();
        arr.insert(Cow::Borrowed("labels"), json!(["Node", "CodingRule"]));
        assert!(node_label_contains(&arr, "RULE"));

        // Normalising the needle must not start matching things that do not
        // contain it at all.
        assert!(!node_label_contains(&arr, "INTERACTION"));
    }

    /// The default `get_candidate_nodes_by_label` is a documented fallback to
    /// the full graph load, so it must return the node half *unfiltered* — the
    /// caller's own predicate is what narrows it.
    #[tokio::test]
    async fn default_candidate_nodes_by_label_returns_the_whole_node_half() {
        let db = DefaultImplDb::default();
        seed(&db, &["a", "b"], &[("a", "b", "r1")]).await;

        let nodes = db
            .get_candidate_nodes_by_label("interaction")
            .await
            .expect("candidates");
        assert_eq!(node_ids(&nodes), vec!["a", "b"]);
    }

    /// The default `get_incident_edges` reads `get_edges` once per distinct
    /// id and returns each edge key once, whichever endpoint found it.
    #[tokio::test]
    async fn default_incident_edges_reads_each_edge_once() {
        let db = DefaultImplDb::default();
        seed(
            &db,
            &["a", "b", "c", "d"],
            &[("a", "b", "calls"), ("b", "c", "uses"), ("c", "d", "far")],
        )
        .await;

        let got = db
            .get_incident_edges(&["a".into(), "b".into(), "a".into(), "ghost".into()])
            .await
            .unwrap();
        assert_eq!(
            edge_keys(&got),
            [
                ("a".to_string(), "b".to_string(), "calls".to_string()),
                ("b".to_string(), "c".to_string(), "uses".to_string()),
            ]
        );
        assert!(db.get_incident_edges(&[]).await.unwrap().is_empty());
    }

    /// The default edge delete removes exactly the named triples: the
    /// endpoints, their properties and every other incident edge (in either
    /// direction, of the same pair under another name) survive, and an
    /// unknown key is ignored.
    #[tokio::test]
    async fn default_delete_edge_triples_keeps_nodes_and_other_edges() {
        let db = DefaultImplDb::default();
        seed(
            &db,
            &["a", "b", "c"],
            &[
                ("a", "b", "calls"),
                ("a", "b", "imports"),
                ("b", "a", "calls"),
                ("c", "a", "calls"),
                ("a", "c", "uses"),
            ],
        )
        .await;
        db.update_node_property("a", "extra", serde_json::json!(7))
            .await
            .unwrap();

        db.delete_edge_triples(&[
            ("a".into(), "b".into(), "calls".into()),
            ("a".into(), "c".into(), "uses".into()),
            ("x".into(), "y".into(), "calls".into()),
        ])
        .await
        .unwrap();

        let (nodes, edges) = db.get_graph_data().await.unwrap();
        assert_eq!(node_ids(&nodes), ["a", "b", "c"]);
        let a = nodes.iter().find(|(id, _)| id == "a").unwrap();
        assert_eq!(a.1["extra"], serde_json::json!(7));
        assert_eq!(
            edge_keys(&edges),
            [
                ("a".into(), "b".into(), "imports".into()),
                ("b".into(), "a".into(), "calls".into()),
                ("c".into(), "a".into(), "calls".into()),
            ]
        );
        db.delete_edge_triples(&[]).await.unwrap();
    }

    /// The defaulted `close()` must be a no-op *and* idempotent for a backend
    /// that owns nothing closable — that is what lets all in-tree impls (and
    /// out-of-tree adapters) keep compiling untouched after the hook is added.
    #[tokio::test]
    async fn default_close_is_a_noop_and_idempotent() {
        let db = DefaultImplDb::default();
        assert!(db.close().await.is_ok());
        assert!(db.close().await.is_ok());
        // A no-op close must not disturb the store.
        db.add_node_raw(serde_json::json!({"id": "c1", "name": "C1", "type": "T"}))
            .await
            .unwrap();
        assert!(db.has_node("c1").await.unwrap());
    }

    /// A backend must opt in to both improve capabilities.
    #[tokio::test]
    async fn default_capability_probes_report_unsupported() {
        let db = DefaultImplDb::default();
        assert!(!db.supports_truth_state().await.unwrap());
        assert!(!db.supports_feedback_weights().await.unwrap());
    }

    #[tokio::test]
    async fn default_truth_state_round_trip_and_sentinel() {
        let db = DefaultImplDb::default();
        db.add_node_raw(serde_json::json!({"id": "d1", "name": "D1", "type": "T"}))
            .await
            .unwrap();
        db.add_node_raw(serde_json::json!({"id": "d2", "name": "D2", "type": "T"}))
            .await
            .unwrap();

        // Missing epoch/alignment default to the -1 sentinel and [] via the
        // default get_node_truth_state.
        let before = db.get_node_truth_state(&["d1".to_string()]).await.unwrap();
        let d1 = before.get("d1").expect("d1 present with defaults");
        assert_eq!(d1.truth_alignment, Vec::<f64>::new());
        assert_eq!(d1.truth_epoch, -1);

        // Default set writes both properties via the default update_node_property.
        let mut updates = HashMap::new();
        updates.insert(
            "d1".to_string(),
            NodeTruthState {
                truth_alignment: vec![0.5, 0.25],
                truth_epoch: 0,
            },
        );
        updates.insert(
            "d2".to_string(),
            NodeTruthState {
                truth_alignment: vec![1.0],
                truth_epoch: 9,
            },
        );
        let set_res = db.set_node_truth_state(&updates).await.unwrap();
        assert_eq!(set_res.get("d1"), Some(&true));
        assert_eq!(set_res.get("d2"), Some(&true));

        let got = db
            .get_node_truth_state(&["d1".to_string(), "d2".to_string()])
            .await
            .unwrap();
        let d1 = got.get("d1").expect("d1 present");
        assert_eq!(d1.truth_alignment, vec![0.5, 0.25]);
        // Real epoch 0 must survive as 0, not the -1 sentinel.
        assert_eq!(d1.truth_epoch, 0);
        let d2 = got.get("d2").expect("d2 present");
        assert_eq!(d2.truth_alignment, vec![1.0]);
        assert_eq!(d2.truth_epoch, 9);

        // Absent node omitted from the result map.
        let missing = db
            .get_node_truth_state(&["ghost".to_string()])
            .await
            .unwrap();
        assert!(!missing.contains_key("ghost"));
    }

    #[test]
    fn extract_truth_epoch_accepts_int_float_and_sentinels() {
        use serde_json::json;

        // Plain JSON integer is unchanged.
        assert_eq!(extract_truth_epoch(Some(&json!(3))), 3);
        // Numeric JSON string parses.
        assert_eq!(extract_truth_epoch(Some(&json!("3"))), 3);
        // Float-encoded epoch is accepted (matches Python `int(3.0)`).
        assert_eq!(extract_truth_epoch(Some(&json!(3.0))), 3);
        // Fractional float truncates toward zero (matches Python `int(3.9)`).
        assert_eq!(extract_truth_epoch(Some(&json!(3.9))), 3);
        assert_eq!(extract_truth_epoch(Some(&json!(-2.9))), -2);

        // Non-numeric / missing values fall back to the -1 sentinel.
        assert_eq!(extract_truth_epoch(Some(&json!("bad"))), -1);
        assert_eq!(extract_truth_epoch(Some(&json!(null))), -1);
        assert_eq!(extract_truth_epoch(None), -1);

        // NaN/inf cannot be represented as a serde_json number
        // (`Number::from_f64` returns None for them), so the `is_finite`
        // guard is defensive: any `Value` that reaches `as_f64()` is finite.
        assert!(serde_json::Number::from_f64(f64::NAN).is_none());
        assert!(serde_json::Number::from_f64(f64::INFINITY).is_none());
    }
}
