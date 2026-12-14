//! The crate's aggregated integration-test binary.
//!
//! Every ungated file under `tests/` is a module of this one target instead of
//! its own executable, so the stack is linked once rather than once per file.
//! Feature-gated suites and the suites CI names with `--test` stay separate
//! `[[test]]` targets in Cargo.toml. A new test file must be added here (or
//! declared as its own `[[test]]`) — `scripts/check_test_modules.sh` fails
//! otherwise. Run one file with `cargo test -p <crate> --test it <file>::`.

mod anthropic_request_deadline;
mod anthropic_span_instrumentation;
mod anthropic_truncation_retry;
mod integration_anthropic;
mod integration_openai;
mod integration_providers;
mod openai_json_schema_mode;
mod openai_max_completion_tokens;
mod openai_request_deadline;
mod openai_span_instrumentation;
mod openai_structured_output;
mod openai_structured_output_mode;
mod openai_truncation_retry;
mod retry_parity;
mod token_streaming;
mod transcribe_image_live;
mod transcriber_test;
