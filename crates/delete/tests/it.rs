//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod authorized_delete_integration;
mod code_graph_rollback;
mod code_graph_shared_store;
mod code_repo_cleanup;
mod code_repo_rebuild;
mod delete_dataset_locks;
mod delete_error_paths;
mod delete_parity_matrix;
mod document_node_hard_delete;
mod hard_mode_orphan_sweep;
mod run_sweep;
mod tenant_lookup_failure;
