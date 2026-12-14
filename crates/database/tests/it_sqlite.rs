//! The crate's aggregated integration-test binary for the suites gated on
//! `sqlite` (`required-features` in Cargo.toml).
//!
//! Each file here keeps its own file-level `#![cfg(feature = ...)]`; this target's
//! `required-features` makes cargo omit it — rather than build it empty — in a lane
//! without the feature. Only add a file whose gate is exactly that feature set.
//! Run one file with `cargo test -p <crate> --features sqlite --test it_sqlite <file>::`.

mod audit_query_consolidation;
mod connection_pool;
mod data_system_metadata;
mod data_unused_listing;
mod data_update_last_accessed;
mod data_update_node_set;
mod dataset_tenant_lookup;
mod edge_evidence;
mod graph_build_evidence;
mod pipeline_status_key_compat;
mod provenance_run_scope;
mod provenance_transaction;
mod resolve_data_id;
mod session_schema;
