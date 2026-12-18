//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod brute_force_integration;
mod common;
mod cross_dataset_dedup;
mod nan_ranks_last;
mod provenance_payload;
mod query_width_contract;
mod raw_batch_width;
mod score_by_ids_batch_contract;
