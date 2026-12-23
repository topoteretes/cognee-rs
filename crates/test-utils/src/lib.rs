//! Test utilities for cognee-rust crates.
//!
//! Re-exports mock implementations and provides helpers for constructing
//! [`TaskContext`] in tests without requiring real database backends.
//!
//! Also exposes [`pg_test_url`] for building a PostgreSQL connection URL from
//! the `DB_*` environment variables (mirroring the Python `DB_PROVIDER` /
//! `DB_HOST` / … convention).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test infrastructure — panics are acceptable"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test infrastructure: drives configuration through the process env for the tests that use it"
)]

pub mod child_process;
pub mod failing_delete_db;
pub mod mock_acl_db;
pub mod mock_llm;
pub mod mock_transcriber;
pub mod per_dataset;
pub mod span_capture;

use std::{path::PathBuf, sync::Arc};

use cognee_core::{CancellationHandle, RayonThreadPool, TaskContext, TaskContextBuilder};
use cognee_database::DatabaseConnection;
use cognee_embedding::{EmbeddingEngine, config::EmbeddingConfig};
use cognee_llm::OpenAIAdapter;

pub use cognee_graph::MockGraphDB;
pub use cognee_storage::MockStorage;
pub use cognee_vector::MockVectorDB;
pub use failing_delete_db::FailingDeleteDb;
pub use mock_acl_db::{GrantGate, MockAclDb};
pub use mock_llm::MockLlm;
pub use mock_transcriber::MockTranscriber;
pub use per_dataset::PerDatasetMocks;
pub use span_capture::{CapturedSpan, SpanCapture, SpanCaptureGuard};

/// Resolve the directory used for local ONNX embedding artifacts in E2E tests.
///
/// Precedence:
/// 1. Parent directory of `COGNEE_E2E_EMBED_MODEL_PATH`
/// 2. Parent directory of `EMBEDDING_MODEL_PATH`
/// 3. `COGNEE_TEST_MODEL_DIR`
/// 4. Workspace-local `target/models`
pub fn e2e_embedding_model_dir() -> PathBuf {
    if let Ok(model_path) = std::env::var("COGNEE_E2E_EMBED_MODEL_PATH")
        && let Some(parent) = std::path::Path::new(&model_path).parent()
    {
        return parent.to_path_buf();
    }
    if let Ok(model_path) = std::env::var("EMBEDDING_MODEL_PATH")
        && let Some(parent) = std::path::Path::new(&model_path).parent()
    {
        return parent.to_path_buf();
    }
    if let Ok(model_dir) = std::env::var("COGNEE_TEST_MODEL_DIR") {
        return model_dir.into();
    }

    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|path| path.parent())
        .expect("crate should live under workspace/crates")
        .join("target/models")
}

/// Build an embedding engine from environment configuration for use in integration tests.
///
/// Calls [`EmbeddingConfig::from_env`] which defaults to OpenAI `text-embedding-3-small`
/// (reading `EMBEDDING_API_KEY`, falling back to `LLM_API_KEY`) on non-Android platforms.
/// Returns `(engine, dimensions)` on success, or `None` with a printed skip message on
/// failure so tests can gracefully skip:
///
/// ```rust,ignore
/// let Some((embedding_engine, embedding_dims)) =
///     cognee_test_utils::create_test_embedding_engine().await
/// else { return };
/// ```
pub async fn create_test_embedding_engine() -> Option<(Arc<dyn EmbeddingEngine>, usize)> {
    let _ = dotenv::dotenv();
    let config = EmbeddingConfig::from_env();
    let dimensions = config.dimensions;
    match config.create_engine().await {
        Ok(engine) => Some((engine, dimensions)),
        Err(e) => {
            eprintln!("⚠️  Skipping: could not create embedding engine: {e}");
            None
        }
    }
}

/// Read a required LLM environment variable, loading `.env` first (idempotent).
///
/// Accepts the Python-compatible canonical names (`LLM_API_KEY`, `LLM_ENDPOINT`,
/// `LLM_MODEL`) as fallbacks for the legacy Rust test aliases (`OPENAI_TOKEN`,
/// `OPENAI_URL`, `OPENAI_MODEL`), so a single `.env` with the canonical names
/// works for both the CLI and the integration tests. This is the single source
/// of truth the per-crate `tests/test_utils.rs` shims re-export — keeping the
/// alias fallback consistent everywhere is what makes [`llm_env_available`] a
/// reliable guard (a guard that passes on `LLM_*`-only creds must not then panic
/// in here).
///
/// Panics if neither the requested variable nor its canonical fallback is set.
pub fn require_env(var_name: &str) -> String {
    let _ = dotenv::dotenv();

    let canonical_fallback = match var_name {
        "OPENAI_TOKEN" => Some("LLM_API_KEY"),
        "OPENAI_URL" => Some("LLM_ENDPOINT"),
        "OPENAI_MODEL" => Some("LLM_MODEL"),
        _ => None,
    };

    if let Ok(v) = std::env::var(var_name)
        && !v.is_empty()
    {
        return v;
    }
    if let Some(canonical) = canonical_fallback
        && let Ok(v) = std::env::var(canonical)
        && !v.is_empty()
    {
        return v;
    }
    panic!("❌ Required environment variable '{var_name}' is not set")
}

/// Fail loudly when a pipeline error occurs in either cassette mode, so the
/// `Err(e) => { eprintln!("Skipping…"); return }` skip blocks the e2e tests use
/// to tolerate a missing real LLM don't swallow it and pass with zero assertions.
///
/// - Replay mode (`COGNEE_TEST_REPLAY`): the error is a cassette miss — a
///   stale/edited prompt or schema whose input hash no longer matches a recorded
///   entry (`ReplayLlm` returns `LlmError::InvalidResponse`). Re-record.
/// - Record mode (`COGNEE_RECORD_LLM`): the live LLM call failed, so the cassette
///   would be silently left empty/partial (`RecordingLlm` only records successful
///   calls) and pass recording but fail the next replay. Fail now instead. A
///   501 is not one thing here: on a constrained (schema-bound) request it is a
///   terminal "feature not supported" refusal, which re-running cannot fix; any
///   other 501 is already retried like a 5xx before it reaches this point. A
///   repeated 501 on the same chunk (Baseten's "Error making prediction") can
///   persist for minutes, so if a re-run fails the same way, record locally.
///
/// Outside both modes (a legacy live run with no cassette) it is a no-op and the
/// legitimate "no LLM configured" skip proceeds. Single source of truth: the
/// per-crate `tests/test_utils.rs` shims re-export this so the skip-swallowing
/// gap it closes cannot silently reopen in one copy.
pub fn fail_loudly_in_cassette_mode(what: &str, err: &impl std::fmt::Display) {
    if std::env::var("COGNEE_TEST_REPLAY").is_ok_and(|v| !v.is_empty()) {
        panic!(
            "{what} failed in replay mode — likely a stale/missing cassette entry; re-record cassettes. Error: {err}"
        );
    }
    if std::env::var("COGNEE_RECORD_LLM").is_ok_and(|v| !v.is_empty()) {
        panic!(
            "{what} failed while recording — the cassette would be left empty/partial; fix the LLM error and re-record. A 501 on a constrained request means the backend does not support it (switch backends); any other 501 was already retried, and one that persists on the same chunk can last for minutes, so re-record locally if a re-run fails the same way. Error: {err}"
        );
    }
}

/// Returns `true` when live LLM credentials are configured — `OPENAI_URL`/
/// `OPENAI_TOKEN` or the canonical `LLM_ENDPOINT`/`LLM_API_KEY`. Integration/E2E
/// tests call this to skip gracefully (per the repo convention) instead of
/// panicking in [`require_env`] when run without secrets, e.g. on the
/// secret-free community CI lane.
///
/// It intentionally does **not** check the model: the model is optional (see
/// [`llm_model_from_env`]), so requiring it here would wrongly skip a runnable
/// test. Every adapter builder must therefore default the model rather than
/// `require_env` it, so that "guard passed" always implies "adapter builds".
pub fn llm_env_available() -> bool {
    let _ = dotenv::dotenv();
    let present = |names: &[&str]| {
        names
            .iter()
            .any(|n| std::env::var(n).map(|v| !v.is_empty()).unwrap_or(false))
    };
    present(&["OPENAI_URL", "LLM_ENDPOINT"]) && present(&["OPENAI_TOKEN", "LLM_API_KEY"])
}

/// The LLM model name to use in tests: `LLM_MODEL`, then `OPENAI_MODEL`, then
/// the `gpt-4o-mini` default. The model always has a sensible default, so it is
/// never a hard requirement — see [`llm_env_available`].
pub fn llm_model_from_env() -> String {
    std::env::var("LLM_MODEL")
        .or_else(|_| std::env::var("OPENAI_MODEL"))
        .unwrap_or_else(|_| "gpt-4o-mini".to_string())
}

/// Build a real [`OpenAIAdapter`] from the environment (endpoint + key via
/// [`require_env`], model via [`llm_model_from_env`]). Guard the caller with
/// [`llm_env_available`] so this never panics on the keyless lane. Returned as
/// `Arc` so it coerces directly to `Arc<dyn Llm>`.
pub fn create_openai_adapter_from_env() -> Arc<OpenAIAdapter> {
    let base_url = require_env("OPENAI_URL");
    let api_token = require_env("OPENAI_TOKEN");
    let model = llm_model_from_env();
    // Route through the production factory so litellm-style provider prefixes
    // (`openai/`, `baseten/`, …) are stripped exactly as in a real run — e.g.
    // `baseten/openai/gpt-oss-120b` → `openai/gpt-oss-120b`. Building the adapter
    // directly would send the prefixed slug verbatim and 404.
    //
    // NOTE: the default provider here is `openai`, which strips a leading
    // `openai/` segment. A custom endpoint whose *real* model slug legitimately
    // begins with `openai/` (org "openai") must therefore set `LLM_PROVIDER=custom`
    // (or `openai_compatible`) so the slug is passed through verbatim.
    let provider = std::env::var("LLM_PROVIDER").unwrap_or_else(|_| "openai".to_string());
    Arc::new(
        cognee_llm::build_openai_compatible_adapter(&provider, &model, &api_token, &base_url, 3)
            .unwrap_or_else(|e| panic!("❌ Failed to create OpenAI adapter: {e}")),
    )
}

/// [`create_openai_adapter_from_env`], gated: `None` when live credentials are
/// absent instead of panicking.
///
/// Prefer this over remembering to call [`llm_env_available`] first. The
/// `Option` is the point — a caller cannot forget the guard, because it has to
/// destructure the result. Fifteen integration tests across three crates were
/// hard-panicking with `❌ Required environment variable 'OPENAI_URL' is not
/// set` precisely because the guard was a separate call that each of them
/// omitted, which made `cargo test -p cognee-cognify` red for anyone without
/// credentials. CI never saw it: it sets `COGNEE_TEST_REPLAY=1`, which takes the
/// cassette path and never reaches this function.
/// # Record mode is the one case that must NOT skip
///
/// `COGNEE_RECORD_LLM` is an explicit request for a live call, and
/// `.github/workflows/record-cassettes.yml` runs it destructively: it `rm -f`s
/// each cassette, runs the tests, then `git add`s the fixture glob and commits
/// whatever the staged diff holds. A skip there would exit 0 with the files
/// still deleted, so the workflow would commit the deletions as a "successful"
/// recording and every later replay run would fail on a cassette miss. Its
/// credentials come from `OPENAI_TOKEN: ${{ secrets.BASETEN_KEY }}`, which is
/// empty whenever that secret is absent — so this is reachable, not theoretical.
///
/// Before the keyless skip existed, `require_env`'s panic happened to protect
/// that workflow by failing the step. Panicking here deliberately preserves it.
pub fn create_openai_adapter_if_available() -> Option<Arc<OpenAIAdapter>> {
    if llm_env_available() {
        return Some(create_openai_adapter_from_env());
    }
    assert!(
        !std::env::var("COGNEE_RECORD_LLM").is_ok_and(|v| !v.is_empty()),
        "❌ COGNEE_RECORD_LLM is set but no live LLM credentials are available \
         (OPENAI_URL/LLM_ENDPOINT and OPENAI_TOKEN/LLM_API_KEY). Refusing to skip: \
         the recording workflow deletes cassettes before running and commits the \
         result, so skipping would commit the deletions as a successful recording."
    );
    None
}

/// Returns a PostgreSQL connection URL built from environment variables, or `None`
/// if `DB_PROVIDER` is not set to `"postgres"`.
///
/// Reads the following env vars (matching Python's `DB_*` convention):
/// - `DB_PROVIDER` — must equal `"postgres"` to activate
/// - `DB_HOST` — defaults to `"localhost"`
/// - `DB_PORT` — defaults to `"5432"`
/// - `DB_NAME` — defaults to `"cognee_db"`
/// - `DB_USERNAME` — defaults to `"postgres"`
/// - `DB_PASSWORD` — defaults to `""` (empty)
///
/// Tests that call this should skip gracefully when `None` is returned:
/// ```rust,ignore
/// let Some(url) = cognee_test_utils::pg_test_url() else { return };
/// ```
pub fn pg_test_url() -> Option<String> {
    let provider = std::env::var("DB_PROVIDER").unwrap_or_default();
    if provider != "postgres" {
        return None;
    }
    let host = std::env::var("DB_HOST").unwrap_or_else(|_| "localhost".to_string());
    let port = std::env::var("DB_PORT").unwrap_or_else(|_| "5432".to_string());
    let name = std::env::var("DB_NAME").unwrap_or_else(|_| "cognee_db".to_string());
    let user = std::env::var("DB_USERNAME").unwrap_or_else(|_| "postgres".to_string());
    let pass = std::env::var("DB_PASSWORD").unwrap_or_default();
    Some(format!("postgres://{user}:{pass}@{host}:{port}/{name}"))
}

/// The pgvector test server URL from `PGVECTOR_TEST_URL`, or `None` to skip:
/// a live Postgres with the `vector` extension, on which a test creates its
/// own throwaway database ([`create_temp_postgres_db`]).
pub fn pgvector_test_url() -> Option<String> {
    std::env::var("PGVECTOR_TEST_URL")
        .ok()
        .filter(|v| !v.is_empty())
}

/// The shared-Postgres integration-test URL from `TEST_POSTGRES_URL`, or `None`
/// to skip. Distinct from [`pg_test_url`] (which builds a URL from the `DB_*`
/// vars): several suites read this single explicit variable to target one
/// Postgres server for the single-database (relational + pgvector +
/// Postgres-graph) scenario.
pub fn test_postgres_url() -> Option<String> {
    std::env::var("TEST_POSTGRES_URL")
        .ok()
        .filter(|v| !v.is_empty())
}

/// A throwaway PostgreSQL database created for a single test, dropped by
/// [`cleanup`](TempPostgresDb::cleanup).
///
/// See [`create_temp_postgres_db`] for why per-test databases are used instead
/// of sharing (and resetting) one.
pub struct TempPostgresDb {
    name: String,
    url: String,
    maintenance_url: String,
}

impl TempPostgresDb {
    /// Connection URL for the freshly-created database.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Drop the database. Best-effort — a failure here (e.g. the server went
    /// away) only leaks a uniquely-named throwaway database (harmless, and
    /// trivially reclaimed), never the test result. `WITH (FORCE)` (Postgres 13+)
    /// terminates any lingering connections first.
    pub async fn cleanup(self) {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        if let Ok(admin) = cognee_database::connect(&self.maintenance_url).await {
            let _ = admin
                .execute_raw(Statement::from_string(
                    DatabaseBackend::Postgres,
                    format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.name),
                ))
                .await;
        }
    }
}

/// Create a uniquely-named throwaway PostgreSQL database for a single test,
/// derived from `base_url`.
///
/// # Why per-test databases
///
/// Several PG suites target one Postgres server when a developer points
/// `TEST_POSTGRES_URL` / `PGGRAPH_TEST_URL` / `PGVECTOR_TEST_URL` at the same
/// instance to validate the single-database deployment. Sharing (and wiping) one
/// database is unsafe here for two reasons: `cargo nextest` runs every test in
/// its **own process**, so an in-process `#[serial]` guard cannot serialize them
/// and their schema mutations would race; and unconditionally dropping tables
/// would destroy any unrelated data the developer keeps in that database. Giving
/// each test its own database avoids both — tests run in parallel with no shared
/// state, and cleanup only ever drops the database this call created.
///
/// The new database's host/port/credentials come from `base_url`; a maintenance
/// connection to the server's `postgres` database is used to `CREATE`/`DROP` it
/// (neither can run while connected to the target database). The `vector`
/// extension is not installed here — suites that need it get it from
/// `PgVectorAdapter::new`, whose migrator runs `CREATE EXTENSION IF NOT EXISTS
/// vector`.
///
/// Requires the caller's build to enable a Postgres driver (e.g.
/// `cognee-database/postgres`) and the connecting role to have `CREATEDB`.
pub async fn create_temp_postgres_db(base_url: &str) -> Result<TempPostgresDb, sea_orm::DbErr> {
    use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, Statement};

    // Never interpolate the URL into the error — it may carry credentials.
    let parse = |u: &str| {
        url::Url::parse(u)
            .map_err(|e| DbErr::Custom(format!("could not parse the Postgres base URL: {e}")))
    };

    // Unique db name; `_`-separated so it is a bare identifier — quoting is
    // trivially safe (the value is ours, never user input).
    // `COGNEE_TEST_DB_PREFIX` lets a shared server keep scratch databases under
    // a caller-chosen, identifier-safe prefix (default `cognee_test_`).
    let prefix = std::env::var("COGNEE_TEST_DB_PREFIX")
        .ok()
        .filter(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
        .unwrap_or_else(|| "cognee_test_".to_string());
    let name = format!("{prefix}{}", uuid::Uuid::new_v4().simple());

    // Maintenance URL: same server, the always-present `postgres` database.
    let mut maintenance = parse(base_url)?;
    maintenance.set_path("/postgres");
    let maintenance_url = maintenance.to_string();

    // Target URL: same server, the new database.
    let mut target = parse(base_url)?;
    target.set_path(&format!("/{name}"));
    let url = target.to_string();

    let admin = cognee_database::connect(&maintenance_url)
        .await
        .map_err(|e| DbErr::Custom(format!("connect to maintenance database failed: {e}")))?;
    admin
        .execute_raw(Statement::from_string(
            DatabaseBackend::Postgres,
            format!("CREATE DATABASE \"{name}\""),
        ))
        .await?;

    Ok(TempPostgresDb {
        name,
        url,
        maintenance_url,
    })
}

/// Build a [`TaskContext`] with all-mock backends and an in-memory SQLite database.
///
/// Returns `(CancellationHandle, Arc<TaskContext>, Arc<DatabaseConnection>)`.
/// The `DatabaseConnection` is exposed so callers can perform direct DB queries
/// in assertions.
pub async fn test_task_context() -> (
    CancellationHandle,
    Arc<TaskContext>,
    Arc<DatabaseConnection>,
) {
    let db = cognee_database::connect("sqlite::memory:").await.unwrap();
    cognee_database::initialize(&db).await.unwrap();
    let db = Arc::new(db);

    let (handle, ctx) = TaskContextBuilder::new()
        .thread_pool(Arc::new(RayonThreadPool::with_default_threads().unwrap()))
        .database(db.clone())
        .graph_db(Arc::new(MockGraphDB::new()))
        .vector_db(Arc::new(MockVectorDB::new()))
        .build()
        .unwrap();

    (handle, Arc::new(ctx), db)
}
