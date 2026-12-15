//! The crate's aggregated integration-test binary for the suites gated on
//! `testing` (`required-features` in Cargo.toml).
//!
//! Each file here keeps its own file-level `#![cfg(feature = ...)]`; this target's
//! `required-features` makes cargo omit it — rather than build it empty — in a lane
//! without the feature. Only add a file whose gate is exactly that feature set.
//! Run one file with `cargo test -p <crate> --features testing --test it_testing <file>::`.

mod global_context_index;
mod memify_distill_sessions;
mod memify_feedback;
mod memify_persist_sessions;
