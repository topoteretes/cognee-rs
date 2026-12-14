//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod adapter_end_to_end_test;
mod colors_test;
mod compact_payload_test;
mod end_to_end_test;
mod graph_stream_test;
mod html_test;
mod memory_map_test;
mod offline_test;
mod preprocessor_test;
mod schema_graph_test;
mod subgraph_test;
mod test_render_multi_user;
mod visualization_payload_test;
