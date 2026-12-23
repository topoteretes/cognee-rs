//! Graph database abstraction layer for Cognee.
//!
//! This crate provides a trait-based interface for graph database operations,
//! enabling pluggable graph database backends for knowledge graph storage.
//!
//! # Architecture
//!
//! - `GraphDBTrait` - Async trait defining graph database operations
//! - `LadybugAdapter` - Implementation using Ladybug (lbug) embedded graph database
//! - `GraphNode` / `GraphEdge` - Type aliases for node and edge data
//!
//! # Example
//!
//! ```ignore
//! use cognee_graph::{GraphDBTrait, LadybugAdapter};
//! use cognee_models::Entity;
//!
//! let db = LadybugAdapter::new("./graph_data").await?;
//! db.initialize().await?;
//!
//! let entity = Entity::new("Alice", EntityType::new("Person", None), Some("user-1"));
//! db.add_node(&entity).await?;
//! ```

mod bounded;
mod dataset_routed;
#[cfg(any(feature = "ladybug", feature = "postgres"))]
mod dedup;
mod degree_one;
pub mod edge_feedback;
pub mod edge_properties;
mod edge_type_points;
mod error;
mod formatted;
mod hub_reads;
pub mod learned_properties;
mod temporal;
mod traits;
mod types;

#[cfg(feature = "ladybug")]
mod ladybug;
mod ladybug_sidecars;

#[cfg(feature = "postgres")]
mod pg_graph_adapter;

#[cfg(any(test, feature = "testing"))]
pub mod mock;

pub use bounded::{
    BoundedNeighborhood, BoundedNode, DEFAULT_NEIGHBORHOOD_CHUNK_SIZE,
    DEGREE_SEED_EDGE_SAMPLE_ROWS, ENTITY_TYPE_NODE_TYPE, IS_A_RELATIONSHIP,
    default_bounded_neighborhood, default_entity_type_names, default_top_degree_node_ids,
    hop_distances, project_node_properties, unique_node_ids, validate_bounded_neighborhood_args,
    validate_top_k,
};
pub use dataset_routed::{DatasetGraphResolver, DatasetRoutedGraphDB, NO_DATASET_SCOPE};
pub use degree_one::default_degree_one_nodes;
pub use edge_feedback::{EdgeObjectIdMatcher, EdgeObjectMatch, feedback_weight_or_default};
pub use edge_properties::{
    edge_updated_at_now, ensure_default_edge_properties, ensure_default_edge_property_map,
};
pub use edge_type_points::{
    default_edge_type_points_in_use, edge_type_point_ids, stored_edge_retrieval_text,
    stored_edge_type_point,
};
pub use error::{GraphDBError, GraphDBResult};
pub use formatted::get_formatted_graph_data;
pub use hub_reads::{
    default_count_relations, default_edges_between, default_neighborhood_by_edge_types,
};
pub use ladybug_sidecars::LADYBUG_SIDECAR_SUFFIXES;
pub use learned_properties::{LEARNED_EDGE_PROPERTIES, LEARNED_NODE_PROPERTIES};
pub use temporal::{
    LEGACY_TIMESTAMP_SPAN_MS, TemporalAnchors, WindowTimestamp, default_temporal_anchors,
    default_timestamps_in_range, timestamp_period,
};
pub use traits::{
    EdgeKey, GraphDBTrait, GraphDBTraitExt, NODE_LABEL_KEYS, NeighborhoodScope, NodeTruthState,
    apply_neighborhood_scope, extract_truth_alignment, extract_truth_epoch, node_label_contains,
};
pub use types::{EdgeData, GraphEdge, GraphNode, NodeData, parse_audit_timestamp};

#[cfg(feature = "ladybug")]
pub use ladybug::{
    DEFAULT_MAX_DB_SIZE, LBUG_STORAGE_VERSION, LadybugAdapter, LadybugConfig, LadybugOpenOptions,
    is_lbug_014_store, read_store_header_format, read_store_storage_version, remove_legacy_store,
    resolve_store_path,
};

#[cfg(feature = "postgres")]
pub use pg_graph_adapter::PgGraphAdapter;

#[cfg(any(test, feature = "testing"))]
pub use mock::{DeleteNodesPause, MockGraphDB};
