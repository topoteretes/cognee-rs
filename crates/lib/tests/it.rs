//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod cleanup_unused_data;
mod component_manager_close;
mod dataset_deletion;
mod default_ledger_user;
mod delete_parity_matrix;
mod improve_e2e;
mod improve_sync_only;
mod ingest_pipeline_tests;
mod llm_temperature_wiring;
mod recall_routing;
mod recall_warmup;
mod remember_code;
mod remember_sync_only;
mod remember_tests;
mod test_recall_scope;
mod test_remember_entry;
