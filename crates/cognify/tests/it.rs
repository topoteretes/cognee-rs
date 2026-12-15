//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod cascade_extraction;
mod code_repo_route;
mod completion_markers;
mod cross_run_edge_ownership;
mod custom_graph_cognify;
mod custom_graph_ownership;
mod custom_graph_schema_validation;
mod default_cognify_timestamps;
mod default_rollback_scope;
mod dlt_row_collections;
mod e2e_delete_preview_accuracy;
mod e2e_lifecycle_loop;
mod e2e_ontology_pipeline;
mod e2e_recognify_after_update;
mod e2e_shared_entity_graph_delete;
mod e2e_triplet_vector_cleanup;
mod early_chunk_indexing;
mod edge_dedup_identity;
mod edge_evidence_e2e;
mod edge_evidence_run_id_override;
mod entity_id_determinism;
mod failure_at_default_batch;
mod failures_are_data;
mod fanout_correlation;
mod graph_backend_seam;
mod graph_per_unit_parity;
mod i1_interruption;
mod integration_default_backend;
mod integration_embeddings;
mod integration_fact_extraction;
mod integration_incremental_loading;
mod integration_repeat_cognify;
mod integration_summarization;
mod integration_text_summary_payload;
mod item_outcomes;
mod learned_weights_survive_recognify;
mod no_triplet_embedding;
mod nodes_before_edges;
mod nodes_before_edges_ladybug;
mod ontology_round_trip;
mod oversized_identifier_retry;
mod ownership_precedes_artifacts;
mod ownership_terminal_write;
mod per_dataset_storage;
mod per_document_completion;
mod persist_equivalence;
mod provenance_e2e;
mod rollback_axes;
mod rollback_harness;
mod shared_store_edge_delete;
mod strict_ontology_mode;
mod structural_edge_type_delete;
mod test_data;
mod test_utils;
mod token_graph_llm;
mod topological_rank_parity;
mod type_delete;
mod url_provenance;
