//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod code_repo_keyless;
mod cognify_opts;
mod graph_backend_registry;
mod handle_close;
mod improve_stage_run;
mod recall_session_owner;
mod remember_code_keyless;
mod token_count_nullable;
