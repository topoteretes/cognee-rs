//! The crate's aggregated integration-test binary for the suites gated on
//! `bedrock` (`required-features` in Cargo.toml).
//!
//! Each file here keeps its own file-level `#![cfg(feature = ...)]`; this target's
//! `required-features` makes cargo omit it — rather than build it empty — in a lane
//! without the feature. Only add a file whose gate is exactly that feature set.
//! Run one file with `cargo test -p <crate> --features bedrock --test it_bedrock <file>::`.

mod bedrock_converse_transform;
mod bedrock_integration;
mod bedrock_model_id_normalisation;
mod bedrock_pacing;
mod bedrock_region_endpoint;
mod bedrock_request_deadline;
mod bedrock_sigv4_golden;
mod bedrock_structured_output;
mod bedrock_truncation_retry;
