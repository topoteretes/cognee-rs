//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod dataset_scoped_data_migration;
mod dataset_tenant_lookup;
mod improve_stamps_migration;
mod migration_compat;
mod pipeline_run_payload_fields;
mod pipeline_run_repository;
mod provenance_run_scope_oracle;
mod provenance_run_scope_scale;
mod resolve_data_id;
mod run_info_data_migration;
mod schema_compat;
mod sync_operations_migration;
mod test_session_lifecycle_repo;
mod test_session_lifecycle_schema;
