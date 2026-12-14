//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod dataset_create_locking;
mod dedup_cross_dataset;
mod image_audio_add;
mod integration_deduplication;
mod loader_routing_by_content;
mod parent_user_grant;
mod python_compat_ids;
mod resolve_repo;
mod tenant_isolation;
