//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod code_search;
mod collection_vector_length;
mod decomposition_graph_report_integration;
mod edge_endpoint_distance;
mod graph_load_scoping;
mod graph_neighborhood_projection;
mod graph_readiness;
mod graph_triplet_search_batch;
mod hybrid_retriever_integration;
mod include_references_orchestration;
mod integration_search_matrix;
mod last_accessed_update;
mod only_context_prompt;
mod recall_code_lane;
mod search_after_partial_delete;
mod session_integration;
mod temporal_on_default_cognify;
mod temporal_orchestrator_integration;
mod temporal_retriever_integration;
mod temporal_session;
mod test_utils;
mod triplet_completion_removed;
mod triplet_importance_feedback;
mod truth_subspace_rerank_integration;
mod vector_ranking_snapshots;
