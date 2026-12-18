# cognee-ort-env

The one process-wide ONNX Runtime `Environment` that every `ort` consumer in a
cognee binary builds its sessions from.

Since `ort` 2.0.0-rc.14 each `Session::builder` takes an explicit
`ort::environment::Environment`, and `ort` allows one per process for the life
of the process: after the first one is dropped, every later
`ort::init().build()` fails with "only one environment is allowed per process".
When two crates that run ONNX models end up in one binary (cognee's ONNX
embedding engine and a GLiNER entity extractor, for example), they must share a
single environment. This crate owns it:

```rust,ignore
let environment = cognee_ort_env::ort_environment()?;
let session = ort::session::Session::builder(&environment)?
    .commit_from_file("model.onnx")?;
```

It depends only on `ort`, so a crate can use the shared environment without
pulling in the embedding engine.

Part of [cognee-rs](https://github.com/topoteretes/cognee-rs). See the
[project README](../../README.md) for an architecture overview and how the
pieces fit together.

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
