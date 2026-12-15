//! The crate's aggregated integration-test binary for the suites gated on
//! `testing` (`required-features` in Cargo.toml).
//!
//! Each file here keeps its own file-level `#![cfg(feature = ...)]`; this target's
//! `required-features` makes cargo omit it — rather than build it empty — in a lane
//! without the feature. Only add a file whose gate is exactly that feature set.
//! Run one file with `cargo test -p <crate> --features testing --test it_testing <file>::`.

#[allow(dead_code, reason = "only the bounded-read cases run against the mock")]
mod common;
mod formatted_graph_data;
mod mock_contract;
