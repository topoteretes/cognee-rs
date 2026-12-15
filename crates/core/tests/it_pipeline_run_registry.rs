//! The crate's aggregated integration-test binary for the suites gated on
//! `pipeline-run-registry` (`required-features` in Cargo.toml).
//!
//! Each file here keeps its own file-level `#![cfg(feature = ...)]`; this target's
//! `required-features` makes cargo omit it — rather than build it empty — in a lane
//! without the feature. Only add a file whose gate is exactly that feature set.
//! Run one file with `cargo test -p <crate> --features pipeline-run-registry --test it_pipeline_run_registry <file>::`.

mod pipeline_run_lifecycle;
mod pipeline_run_registry;
mod scoped_run_watcher;
mod scoped_watcher_payload_persistence;
