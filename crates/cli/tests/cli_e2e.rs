#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "tests drive configuration through the process env"
)]
use assert_cmd::Command;
use predicates::prelude::*;
use rusqlite::Connection;
use std::path::Path;
use tempfile::TempDir;
// Only used by the `ladybug`-gated case below, so the import carries the same
// gate — otherwise a slim build (`--no-default-features`) trips `unused_imports`.
#[cfg(feature = "ladybug")]
use uuid::Uuid;

fn make_cmd(config_home: &TempDir) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("cognee-cli"));
    command.env("COGNEE_CONFIG_HOME", config_home.path());
    command.env("HOME", config_home.path());
    command
}

fn make_cmd_in(config_home: &TempDir, workdir: &Path) -> Command {
    let mut command = make_cmd(config_home);
    command.current_dir(workdir);
    command
}

fn config_set(config_home: &TempDir, workdir: &Path, key: &str, json_value: &str) {
    make_cmd_in(config_home, workdir)
        .args(["config", "set", key, json_value])
        .assert()
        .success();
}

fn count_data_rows(db_path: &Path) -> i64 {
    let conn = Connection::open(db_path).expect("open sqlite database");
    conn.query_row("SELECT COUNT(*) FROM data", [], |row| row.get(0))
        .expect("count data rows")
}

fn config_value(config_home: &TempDir, key: &str) -> serde_json::Value {
    let path = [
        config_home.path().join("cognee-rust").join("config.json"),
        config_home
            .path()
            .join("Library")
            .join("Application Support")
            .join("cognee-rust")
            .join("config.json"),
    ]
    .into_iter()
    .find(|path| path.exists())
    .expect("config file should exist under temp config home");

    let document: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
    )
    .expect("config json");

    document
        .get("settings")
        .and_then(|settings| settings.get(key))
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

/// Live-CLI environment for the LLM-backed smoke tests.
///
/// Only `api_key`, `api_url` and `llm_model` are required; the two embedding
/// paths are optional. A named struct rather than a tuple both for
/// `clippy::type_complexity`.
struct LiveCliEnv {
    api_key: String,
    api_url: String,
    llm_model: String,
    /// Local BGE-Small ONNX model, when one has been fetched.
    embedding_model_path: Option<String>,
    /// Local BGE-Small tokenizer.json, when one has been fetched.
    embedding_tokenizer_path: Option<String>,
}

/// Resolve the live-CLI environment, or `None` (with a skip line) if the
/// required variables are absent.
///
/// The two ONNX paths are **optional**, mirroring `pg_full_stack_e2e`: no CI job
/// downloads BGE-Small, and requiring them is exactly what kept these tests
/// unrunnable in CI. When they are absent the embedding endpoint and key fall
/// back to `llm_*` via `Settings::resolve_embedding_inputs`, so embeddings come
/// from the same OpenAI-compatible account as the LLM. Nothing here depends on
/// which embedding backend produced the vectors.
///
/// The skip line deliberately reads `<VAR> not set — skipping <test>` so that
/// `scripts/ci/assert_pg_suite_ran.sh` (whose marker pattern is
/// `[A-Z_]+ not set .* skipping`) fails a lane where these silently no-op. A
/// skipped test still prints `ok`, so the exit status alone proves nothing.
fn live_cli_env(test_name: &str) -> Option<LiveCliEnv> {
    let required = [
        ("OPENAI_TOKEN", std::env::var("OPENAI_TOKEN").ok()),
        ("OPENAI_URL", std::env::var("OPENAI_URL").ok()),
        ("OPENAI_MODEL", std::env::var("OPENAI_MODEL").ok()),
    ];
    if let Some((name, _)) = required
        .iter()
        .find(|(_, v)| v.as_deref().unwrap_or("").is_empty())
    {
        eprintln!("[{test_name}] {name} not set — skipping {test_name}");
        return None;
    }
    let mut vals = required
        .into_iter()
        .map(|(_, v)| v.expect("the is_empty scan above returns early on any absent required var"));
    let api_key = vals.next().expect("three required vars were collected");
    let api_url = vals.next().expect("three required vars were collected");
    let llm_model = vals.next().expect("three required vars were collected");

    // Optional: present only when a local BGE-Small model has been fetched.
    let non_empty = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    Some(LiveCliEnv {
        api_key,
        api_url,
        llm_model,
        embedding_model_path: non_empty("COGNEE_E2E_EMBED_MODEL_PATH"),
        embedding_tokenizer_path: non_empty("COGNEE_E2E_TOKENIZER_PATH"),
    })
}

#[test]
fn config_set_get_roundtrip_chunk_size() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .args(["config", "set", "chunk_size", "2048"])
        .assert()
        .success();

    assert_eq!(config_value(&config_home, "chunk_size"), 2048);
}

#[test]
fn config_list_contains_expected_keys() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .args(["config", "list"])
        .assert()
        .success();
}

#[test]
fn config_unset_restores_default_llm_provider() {
    let config_home = TempDir::new().expect("temp dir should be created");

    // `llm_provider` is the Python alias of the `llm.provider` section key;
    // the file stores the canonical key.
    make_cmd(&config_home)
        .args(["config", "set", "llm_provider", "\"custom\""])
        .assert()
        .success();
    assert_eq!(config_value(&config_home, "llm.provider"), "custom");

    make_cmd(&config_home)
        .args(["config", "unset", "llm_provider", "--force"])
        .assert()
        .success();

    // Unset removes the explicit value, so the default applies again.
    assert_eq!(
        config_value(&config_home, "llm.provider"),
        serde_json::Value::Null
    );
    make_cmd(&config_home)
        .args(["config", "get", "llm.provider"])
        .assert()
        .success()
        .stdout(predicates::str::contains("openai"));
}

/// `config set` of an unknown key fails under strict mode, including strict
/// mode turned on only through the environment.
#[test]
fn config_set_unknown_key_fails_with_env_strict_mode() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .env("COGNEE_STRICT_CONFIG", "true")
        .args(["config", "set", "llm_modle", "gpt-4o"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Unknown config key"));

    make_cmd(&config_home)
        .env("COGNEE_STRICT_CONFIG", "true")
        .args(["config", "unset", "llm_modle", "--force"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Unknown config key"));
}

/// Without strict mode, `config set` of an unknown key warns, does not claim
/// success, and writes nothing.
#[test]
fn config_set_unknown_key_changes_nothing_when_lenient() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .env_remove("COGNEE_STRICT_CONFIG")
        .args(["config", "set", "llm_modle", "gpt-4o"])
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing was changed"))
        .stdout(predicate::str::contains("Success").not());

    assert!(
        !config_home
            .path()
            .join("cognee-rust")
            .join("config.json")
            .exists()
            && !config_home
                .path()
                .join("Library")
                .join("Application Support")
                .join("cognee-rust")
                .join("config.json")
                .exists(),
        "no config file is written for an unknown key"
    );
}

/// `config get` resolves the same aliases `config set` accepts.
#[test]
fn config_get_accepts_an_alias() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .args(["config", "set", "embedding_model", "\"my-embedder\""])
        .assert()
        .success();

    make_cmd(&config_home)
        .args(["config", "get", "embedding_model"])
        .assert()
        .success()
        .stdout(predicate::str::contains("my-embedder"));
}

#[test]
fn search_rejects_invalid_top_k() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .args(["search", "test", "--top-k", "0"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains(
            "--top-k must be between 1 and 100",
        ));
}

/// Regression for `docs/bug-search-dataset-name-filter-ignored.md`:
/// `cognee-cli search "..." -d <unknown-name>` used to silently return
/// every indexed record because `SearchRequest.datasets` was never
/// resolved to UUIDs. After the fix, the orchestrator must surface
/// `SearchError::DatasetNotFound`, which the CLI bubbles up as a
/// non-zero exit with `dataset not found` in the logged error.
///
/// The test wires `MOCK_EMBEDDING=true` and a dummy `llm_api_key` so the
/// LLM/embedding component init succeeds — neither is actually invoked
/// because resolution fails before the retriever runs. A real dataset is
/// added first to make the bogus-name lookup the only possible failure.
#[test]
#[cfg(feature = "ladybug")]
fn search_errors_when_dataset_name_does_not_exist() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    let owner_id = Uuid::from_u128(0);
    let db_file_path = workdir.path().join("cognee.db");
    let db_url = format!("sqlite://{}", db_file_path.display());
    let graph_path = workdir.path().join("graph");
    let vector_path = workdir.path().join("vectors");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        &format!("\"{owner_id}\""),
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"{db_url}\""),
    );
    config_set(
        &config_home,
        workdir.path(),
        "graph_file_path",
        &format!("\"{}\"", graph_path.display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "vector_db_url",
        &format!("\"{}\"", vector_path.display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "graph_database_provider",
        "\"ladybug\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "vector_db_provider",
        "\"brute-force\"",
    );
    config_set(&config_home, workdir.path(), "embedding_dimensions", "2");
    // Dummy key so init_llm() succeeds — the search will never call the
    // LLM because the dataset name resolution fails first.
    config_set(&config_home, workdir.path(), "llm_api_key", "\"dummy-key\"");

    // Seed a real dataset so the only thing different about the search
    // call is the bogus dataset name.
    make_cmd_in(&config_home, workdir.path())
        .args(["add", "real content", "--dataset-name", "real_dataset"])
        .assert()
        .success();

    make_cmd_in(&config_home, workdir.path())
        .env("MOCK_EMBEDDING", "true")
        .args([
            "search",
            "anything",
            "--query-type",
            "CHUNKS",
            "-d",
            "this_dataset_does_not_exist",
            "--output-format",
            "simple",
        ])
        .assert()
        .failure()
        // `simple` is a machine format — `search`'s Simple arm prints
        // `item.payload`, i.e. NDJSON — so diagnostics go to stderr and stdout
        // carries only rows. Asserting this on stdout previously passed because
        // the console layer wrote there, which is the bug this pins the fix for.
        .stderr(predicate::str::contains("dataset not found"));
}

/// Regression: `cognee-cli recall "..." -d <name>` used to fail with
/// `dataset name filter requires SearchRequest.user_id to identify the owner`
/// because `run_graph` built its `SearchRequest` with `user_id: None`, even
/// though the CLI hands `recall()` the configured owner. `search -d` never had
/// the problem, so the two convenience paths disagreed on the same flag.
///
/// Keyless on purpose (`MOCK_EMBEDDING=true`, dummy `llm_api_key`) so it runs
/// in every CI lane. Nothing is cognified, so a recall against the *real*
/// dataset still fails downstream in the retriever -- the assertion there is
/// only that the owner-threading error is gone. The bogus-name recall is the
/// positive proof: reaching `dataset not found` means resolution actually ran
/// with an owner.
#[test]
#[cfg(feature = "ladybug")]
fn recall_dataset_name_filter_threads_the_owner() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    let owner_id = Uuid::from_u128(0);
    let db_file_path = workdir.path().join("cognee.db");
    let db_url = format!("sqlite://{}", db_file_path.display());
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");

    for (key, value) in [
        ("default_user_id", format!("\"{owner_id}\"")),
        (
            "data_root_directory",
            format!("\"{}\"", workdir.path().join("cognee_data").display()),
        ),
        ("relational_db_url", format!("\"{db_url}\"")),
        (
            "graph_file_path",
            format!("\"{}\"", workdir.path().join("graph").display()),
        ),
        (
            "vector_db_url",
            format!("\"{}\"", workdir.path().join("vectors").display()),
        ),
        ("graph_database_provider", "\"ladybug\"".to_string()),
        ("vector_db_provider", "\"brute-force\"".to_string()),
        ("embedding_dimensions", "2".to_string()),
        ("llm_api_key", "\"dummy-key\"".to_string()),
    ] {
        config_set(&config_home, workdir.path(), key, &value);
    }

    make_cmd_in(&config_home, workdir.path())
        .args(["add", "real content", "--dataset-name", "real_dataset"])
        .assert()
        .success();

    let owner_error = "requires SearchRequest.user_id";

    // Unknown name: resolution must run as the owner and report the miss.
    make_cmd_in(&config_home, workdir.path())
        .env("MOCK_EMBEDDING", "true")
        .args([
            "recall",
            "anything",
            "--query-type",
            "CHUNKS",
            "-d",
            "this_dataset_does_not_exist",
            "--output-format",
            "simple",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("dataset not found"))
        .stderr(predicate::str::contains(owner_error).not());

    // Known name: whatever happens downstream, the owner-threading error is
    // no longer the reason `-d` fails.
    make_cmd_in(&config_home, workdir.path())
        .env("MOCK_EMBEDDING", "true")
        .args([
            "recall",
            "anything",
            "--query-type",
            "CHUNKS",
            "-d",
            "real_dataset",
            "--output-format",
            "simple",
        ])
        .assert()
        .stderr(predicate::str::contains(owner_error).not());
}

#[test]
fn delete_rejects_missing_scope() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .args(["delete"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains("Specify exactly one delete scope"));
}

#[test]
fn ontology_mode_flag_is_offered_and_validated() {
    // `--ontology-mode` (SDK-1064 O6) on every command that cognifies.
    let config_home = TempDir::new().expect("temp dir should be created");
    for command in ["cognify", "add-and-cognify", "remember", "update"] {
        make_cmd(&config_home)
            .args([command, "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("--ontology-mode"));
    }
    make_cmd(&config_home)
        .args(["cognify", "--ontology-mode", "strickt"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("annotate").and(predicate::str::contains("strict")));
}

#[test]
fn cognify_refuses_a_missing_ontology_file() {
    // Python's `cognee-cli cognify --ontology-file a,b` checks every entry
    // before any work and names the missing ones; exit code 1.
    let config_home = TempDir::new().expect("temp dir should be created");
    let present = config_home.path().join("present.ttl");
    std::fs::write(&present, "@prefix ex: <http://e/> . ex:a a ex:B .").expect("write");
    let list = format!("{} , {}", present.display(), "missing-onto.owl");

    make_cmd(&config_home)
        .args(["cognify", "--ontology-file", &list])
        .assert()
        .code(1)
        .stdout(predicate::str::contains(
            "Ontology file not found: missing-onto.owl",
        ));
}

/// A workdir whose SQLite database and data root live under it, for the
/// offline ontology tests below.
fn offline_ontology_workdir(config_home: &TempDir) -> TempDir {
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");
    config_set(
        config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"sqlite://{}\"", db_file_path.display()),
    );
    config_set(
        config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    workdir
}

/// A command that cannot reach an LLM: the key is a dummy aimed at a closed
/// local port, and embeddings are mocked. `ontology.mode` is left at its
/// default (`annotate`) and `ontology.file_path` is `ontology_file_path`.
fn offline_ontology_cmd(
    config_home: &TempDir,
    workdir: &Path,
    ontology_file_path: &Path,
) -> Command {
    let mut cmd = make_cmd_in(config_home, workdir);
    for var in [
        "OPENAI_TOKEN",
        "OPENAI_URL",
        "EMBEDDING_API_KEY",
        "LLM_PROVIDER",
        "MOCK_LLM",
        "COGNEE_SKIP_PREFLIGHT",
        "COGNEE_SKIP_CONNECTION_TEST",
        "ONTOLOGY_RESOLVER",
        "ONTOLOGY_MODE",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("GRAPH_EXTRACTOR", "llm")
        .env("LLM_API_KEY", "sk-test")
        .env("LLM_ENDPOINT", "http://127.0.0.1:9/v1")
        .env("LLM_MAX_RETRIES", "1")
        .env("LLM_NETWORK_RETRIES", "1")
        .env("LLM_MIN_RETRY_SECONDS", "0")
        .env("MOCK_EMBEDDING", "true")
        .env("ONTOLOGY_FILE_PATH", ontology_file_path);
    cmd
}

/// `cognee-cli remember` grounds in the configured ontology
/// (`ontology.file_path`), as Python's `remember()` does (SDK-1064 O6). An
/// existing file that does not parse fails the run when the resolver is
/// built; a remember that built no resolver would not read the file at all.
/// The resolver is built before any LLM or embedding call, and a regression
/// fails on the unreachable LLM without leaving the machine.
#[test]
fn remember_builds_the_configured_ontology() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = offline_ontology_workdir(&config_home);
    let broken = workdir.path().join("broken.ttl");
    std::fs::write(&broken, "not rdf {").expect("write");

    offline_ontology_cmd(&config_home, workdir.path(), &broken)
        .args(["remember", "Alice knows Bob.", "--dataset-name", "onto_ds"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Ontology initialization failed"));
}

/// `--ontology-mode strict` reaches the run of every command that cognifies
/// (SDK-1064 O6). The configured mode is `annotate` and `ONTOLOGY_FILE_PATH`
/// names a missing file, which loading only warns about, so the ontology is
/// empty: only the flag can make the run refuse it, with Python's
/// `EmptyOntologyInStrictModeError` message, before chunking or any LLM call.
/// A command that dropped the flag would run in annotate mode and fail on the
/// unreachable LLM instead.
#[test]
fn ontology_mode_flag_reaches_every_cognifying_command() {
    let strict_refusal = cognee::ontology::EMPTY_ONTOLOGY_IN_STRICT_MODE_MESSAGE;
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = offline_ontology_workdir(&config_home);
    let missing = workdir.path().join("missing-ontology.owl");
    let cmd = || offline_ontology_cmd(&config_home, workdir.path(), &missing);
    let refused_in_strict_mode = |command: &str, mut cmd: Command| {
        let output = cmd.output().expect("cognee-cli should run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stdout.contains(strict_refusal),
            "`{command} --ontology-mode strict` should refuse the empty ontology\n\
             stdout: {stdout}\nstderr: {stderr}"
        );
    };

    // Data for cognify and update to work on; adding needs no LLM.
    cmd()
        .args(["add", "Alice knows Bob.", "--dataset-name", "onto_ds"])
        .assert()
        .success();
    let data_id: String = Connection::open(workdir.path().join("cognee.db"))
        .expect("open sqlite database")
        .query_row("SELECT id FROM data", [], |row| row.get(0))
        .expect("the added data row");

    let mut cognify = cmd();
    cognify.args(["cognify", "-d", "onto_ds", "--ontology-mode", "strict"]);
    refused_in_strict_mode("cognify", cognify);

    let mut add_and_cognify = cmd();
    add_and_cognify.args([
        "add-and-cognify",
        "Carol knows Dave.",
        "-d",
        "onto_ds",
        "--ontology-mode",
        "strict",
    ]);
    refused_in_strict_mode("add-and-cognify", add_and_cognify);

    let mut update = cmd();
    update.args([
        "update",
        "Alice knows Eve.",
        "--data-id",
        &data_id,
        "-d",
        "onto_ds",
        "--ontology-mode",
        "strict",
    ]);
    refused_in_strict_mode("update", update);

    let mut remember = cmd();
    remember.args([
        "remember",
        "Alice knows Bob.",
        "--dataset-name",
        "onto_ds",
        "--ontology-mode",
        "strict",
    ]);
    refused_in_strict_mode("remember", remember);
}

#[test]
fn add_fails_fast_on_invalid_configured_default_user_id() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .args(["config", "set", "default_user_id", "\"not-a-uuid\""])
        .assert()
        .success();

    make_cmd(&config_home)
        .args(["add", "hello"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains("Invalid default_user_id"));
}

#[test]
fn add_succeeds_with_local_temp_paths() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        "\"./cognee_data\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        "\"sqlite::memory:\"",
    );

    make_cmd_in(&config_home, workdir.path())
        .args(["add", "hello from test", "--dataset-name", "e2e_dataset"])
        .assert()
        .success();
}

/// Runs `cognee-cli add` without `--dataset-name` and with
/// `COGNEE_DEFAULT_DATASET_NAME=<default_dataset_name>`, returning the names of
/// the datasets it created.
fn datasets_after_add_with_default_name(default_dataset_name: &str) -> Vec<String> {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");

    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"sqlite://{}\"", db_file_path.display()),
    );

    make_cmd_in(&config_home, workdir.path())
        .env("COGNEE_DEFAULT_DATASET_NAME", default_dataset_name)
        .args(["add", "hello from the default dataset"])
        .assert()
        .success();

    let conn = Connection::open(&db_file_path).expect("open sqlite database");
    conn.prepare("SELECT name FROM datasets")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query datasets")
        .collect::<Result<_, _>>()
        .expect("read dataset names")
}

/// Without `--dataset-name`, `add` writes into the `default_dataset_name`
/// setting (`COGNEE_DEFAULT_DATASET_NAME`), not a hard-coded `main_dataset`.
#[test]
fn add_defaults_to_the_configured_dataset_name() {
    assert_eq!(
        datasets_after_add_with_default_name("configured_default"),
        vec!["configured_default".to_string()]
    );
}

/// A blank `default_dataset_name` falls back to `main_dataset` — as the
/// Python compat layer does — instead of creating a dataset named "  ".
#[test]
fn add_with_a_blank_default_dataset_name_uses_main_dataset() {
    assert_eq!(
        datasets_after_add_with_default_name("  "),
        vec!["main_dataset".to_string()]
    );
}

/// `cognee-cli add <url>` refuses loopback / private targets (SSRF guard):
/// the command fails before any request reaches the local server and no data
/// row is written. HTML-from-URL extraction itself is covered by the
/// `cognee-ingestion` unit tests, the only build allowed to fetch from a
/// 127.0.0.1 fixture.
#[test]
fn add_url_rejects_loopback_target() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let (url, server, page) = rt.block_on(async {
        let mut server = mockito::Server::new_async().await;
        let page = server
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        (format!("{}/page.html", server.url()), server, page)
    });

    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    let db_url = format!("sqlite://{}", db_file_path.display());
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"{db_url}\""),
    );

    make_cmd_in(&config_home, workdir.path())
        .args(["add", &url, "--dataset-name", "url_e2e_dataset"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("blocked address"));

    // The schema exists only if the CLI got as far as opening the database.
    let conn = rusqlite::Connection::open(&db_file_path).expect("open sqlite database");
    let has_data_table: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'data'",
            [],
            |row| row.get(0),
        )
        .expect("query sqlite_master");
    if has_data_table {
        assert_eq!(count_data_rows(&db_file_path), 0);
    }
    rt.block_on(page.assert_async());
    drop(server);
}

/// `graph_extraction.backend` (`GRAPH_EXTRACTOR`) is honoured by the CLI's
/// cognify paths: a kind nothing is registered under fails the command, naming
/// the kind, instead of silently extracting with the LLM. `add-and-cognify`
/// refuses before ingesting anything.
#[test]
fn cognify_refuses_an_unregistered_graph_extractor() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    let db_url = format!("sqlite://{}", db_file_path.display());
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"{db_url}\""),
    );

    make_cmd_in(&config_home, workdir.path())
        .env("GRAPH_EXTRACTOR", "no-such-extractor-cli")
        .env("MOCK_EMBEDDING", "true")
        .env("LLM_API_KEY", "sk-test")
        .args([
            "add-and-cognify",
            "Alice knows Bob.",
            "--dataset-name",
            "gx_ds",
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("no-such-extractor-cli"));
    let conn = Connection::open(&db_file_path).expect("open sqlite database");
    let has_data_table: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'data'",
            [],
            |row| row.get(0),
        )
        .expect("query sqlite_master");
    if has_data_table {
        assert_eq!(
            count_data_rows(&db_file_path),
            0,
            "add-and-cognify must refuse before ingesting"
        );
    }

    make_cmd_in(&config_home, workdir.path())
        .args(["add", "Alice knows Bob.", "--dataset-name", "gx_ds"])
        .assert()
        .success();
    make_cmd_in(&config_home, workdir.path())
        .env("GRAPH_EXTRACTOR", "no-such-extractor-cli")
        .env("MOCK_EMBEDDING", "true")
        .env("LLM_API_KEY", "sk-test")
        .args(["cognify", "--datasets", "gx_ds"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("no-such-extractor-cli"));
}

/// With no usable LLM the default `auto` extractor asks for GLiNER, which this
/// build does not register: `add-and-cognify` of a document refuses with the
/// keyless-setup remedy once the item is known to take the standard route,
/// never extracting with the LLM. `--extractor`
/// overrides `GRAPH_EXTRACTOR`, and is refused together with `--session-id`.
#[test]
fn the_extractor_flag_and_the_keyless_auto_default() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"sqlite://{}\"", db_file_path.display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    let keyless = || {
        let mut cmd = make_cmd_in(&config_home, workdir.path());
        for var in [
            "LLM_API_KEY",
            "OPENAI_TOKEN",
            "EMBEDDING_API_KEY",
            "LLM_PROVIDER",
            "MOCK_LLM",
            "MOCK_EMBEDDING",
            "COGNEE_SKIP_PREFLIGHT",
            "COGNEE_SKIP_CONNECTION_TEST",
            "GRAPH_EXTRACTOR",
        ] {
            cmd.env_remove(var);
        }
        cmd
    };

    keyless()
        .args([
            "add-and-cognify",
            "Alice knows Bob.",
            "--dataset-name",
            "kl_ds",
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("no usable LLM is configured"));

    // The flag beats the setting: with a usable LLM, an unregistered kind
    // named by `--extractor` is refused even though `GRAPH_EXTRACTOR=llm`.
    make_cmd_in(&config_home, workdir.path())
        .env("GRAPH_EXTRACTOR", "llm")
        .env("LLM_API_KEY", "sk-test")
        .env("MOCK_EMBEDDING", "true")
        .args([
            "add-and-cognify",
            "Alice knows Bob.",
            "--dataset-name",
            "kl_ds",
            "--extractor",
            "no-such-extractor-flag",
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("no-such-extractor-flag"));

    // A session-scoped remember does not cognify, so the keyless `auto`
    // default does not fail it over the missing GLiNER extractor.
    keyless()
        .args(["remember", "Alice knows Bob.", "--session-id", "s1"])
        .assert()
        .stdout(predicate::str::contains("Graph extractor").not());

    keyless()
        .args([
            "remember",
            "Alice knows Bob.",
            "--session-id",
            "s1",
            "--extractor",
            "llm",
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "--extractor is not supported with --session-id",
        ));
}

/// `add` resolves the LLM to decide whether a code project's documents are
/// kept. A provider nothing is registered under fails the add, as in the
/// bindings, instead of silently dropping the documents; nothing is stored.
#[test]
fn add_fails_on_an_unresolvable_llm_provider() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"sqlite://{}\"", db_file_path.display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );

    make_cmd_in(&config_home, workdir.path())
        .env("LLM_PROVIDER", "no-such-llm-provider")
        .env("LLM_API_KEY", "sk-test")
        .env_remove("MOCK_LLM")
        .args(["add", "Alice knows Bob.", "--dataset-name", "llm_ds"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("no-such-llm-provider"));
    assert_eq!(count_data_rows(&db_file_path), 0);
}

#[test]
fn delete_all_preview_and_force_execution() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        "\"./cognee_data\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        "\"sqlite::memory:\"",
    );

    make_cmd_in(&config_home, workdir.path())
        .args(["delete", "--all", "--dry-run"])
        .assert()
        .success();

    make_cmd_in(&config_home, workdir.path())
        .args(["delete", "--all", "--force"])
        .assert()
        .success();
}

/// A CLI dataset delete records its `forget` change row in `pipeline_runs`
/// (Python's forget operation row), which improve's stage watermarks count as
/// a change; no `INITIATED` reset row is written.
#[test]
fn delete_records_a_forget_row() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"sqlite://{}\"", db_file_path.display()),
    );

    make_cmd_in(&config_home, workdir.path())
        .args(["add", "forget me", "--dataset-name", "forget_ds"])
        .assert()
        .success();
    make_cmd_in(&config_home, workdir.path())
        .args(["delete", "--dataset-name", "forget_ds", "--force"])
        .assert()
        .success();

    let conn = Connection::open(&db_file_path).expect("open sqlite database");
    let count = |sql: &str| -> i64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("count pipeline_runs rows")
    };
    assert_eq!(
        count("SELECT COUNT(*) FROM pipeline_runs WHERE pipeline_name = 'forget'"),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM pipeline_runs WHERE status = 'DATASET_PROCESSING_INITIATED'"),
        0
    );
}

#[test]
fn cognify_without_datasets_fails_with_explicit_message() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        "\"./cognee_data\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        "\"sqlite::memory:\"",
    );

    make_cmd_in(&config_home, workdir.path())
        .args(["cognify"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains("No datasets found for owner"));
}

#[test]
fn cognify_live_smoke() {
    let Some(LiveCliEnv {
        api_key,
        api_url,
        llm_model,
        embedding_model_path,
        embedding_tokenizer_path,
    }) = live_cli_env("cognify_live_smoke")
    else {
        return;
    };

    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    let db_url = format!("sqlite://{}", db_file_path.display());
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        "\"./cognee_data\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"{db_url}\""),
    );
    config_set(
        &config_home,
        workdir.path(),
        "vector_db_url",
        "\"./vectors\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "graph_file_path",
        "\"./graph\"",
    );
    config_set(&config_home, workdir.path(), "llm_provider", "\"openai\"");
    config_set(
        &config_home,
        workdir.path(),
        "llm_model",
        &format!("\"{llm_model}\""),
    );
    config_set(
        &config_home,
        workdir.path(),
        "llm_endpoint",
        &format!("\"{api_url}\""),
    );
    config_set(
        &config_home,
        workdir.path(),
        "llm_api_key",
        &format!("\"{api_key}\""),
    );
    // Only pin a local ONNX embedding model when one was provided; otherwise
    // embeddings fall back to the same account as the LLM (see `live_cli_env`).
    if let Some(path) = embedding_model_path.as_deref() {
        config_set(
            &config_home,
            workdir.path(),
            "embedding_model_path",
            &format!("\"{path}\""),
        );
    }
    if let Some(path) = embedding_tokenizer_path.as_deref() {
        config_set(
            &config_home,
            workdir.path(),
            "embedding_tokenizer_path",
            &format!("\"{path}\""),
        );
    }

    make_cmd_in(&config_home, workdir.path())
        .args([
            "add",
            "Cognee test content for live cognify smoke test.",
            "--dataset-name",
            "live_dataset",
        ])
        .assert()
        .success();

    make_cmd_in(&config_home, workdir.path())
        .args(["cognify", "--datasets", "live_dataset"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Cognify completed."));
}

#[test]
fn search_live_smoke() {
    let Some(LiveCliEnv {
        api_key,
        api_url,
        llm_model,
        embedding_model_path,
        embedding_tokenizer_path,
    }) = live_cli_env("search_live_smoke")
    else {
        return;
    };

    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    let db_url = format!("sqlite://{}", db_file_path.display());
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        "\"./cognee_data\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"{db_url}\""),
    );
    config_set(
        &config_home,
        workdir.path(),
        "vector_db_url",
        "\"./vectors\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "graph_file_path",
        "\"./graph\"",
    );
    config_set(&config_home, workdir.path(), "llm_provider", "\"openai\"");
    config_set(
        &config_home,
        workdir.path(),
        "llm_model",
        &format!("\"{llm_model}\""),
    );
    config_set(
        &config_home,
        workdir.path(),
        "llm_endpoint",
        &format!("\"{api_url}\""),
    );
    config_set(
        &config_home,
        workdir.path(),
        "llm_api_key",
        &format!("\"{api_key}\""),
    );
    // Only pin a local ONNX embedding model when one was provided; otherwise
    // embeddings fall back to the same account as the LLM (see `live_cli_env`).
    if let Some(path) = embedding_model_path.as_deref() {
        config_set(
            &config_home,
            workdir.path(),
            "embedding_model_path",
            &format!("\"{path}\""),
        );
    }
    if let Some(path) = embedding_tokenizer_path.as_deref() {
        config_set(
            &config_home,
            workdir.path(),
            "embedding_tokenizer_path",
            &format!("\"{path}\""),
        );
    }

    make_cmd_in(&config_home, workdir.path())
        .args([
            "add",
            "Cognee search smoke test content.",
            "--dataset-name",
            "live_dataset",
        ])
        .assert()
        .success();

    make_cmd_in(&config_home, workdir.path())
        .args(["cognify", "--datasets", "live_dataset"])
        .assert()
        .success();

    // The point of this test. `.success()` alone passed for the whole life of
    // this file while retrieval returned nothing: an empty result set is a
    // successful exit, so the only assertion that means anything here is a row
    // count. Zero rows is what a broken embedding or vector path looks like —
    // see `cognee_vector::zero_norm` for the case where it is silent.
    let out = make_cmd_in(&config_home, workdir.path())
        .args([
            "search",
            "What is this dataset about?",
            "--query-type",
            "CHUNKS",
            "--datasets",
            "live_dataset",
            "--output-format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(out).expect("search --output-format json emits UTF-8");

    // Parsed straight off stdout, with no slicing. That is the contract
    // `--output-format json` owes a consumer, and asserting it here makes this
    // test a canary: if the console log layer ever moves back to stdout, this
    // fails with the same "trailing characters at line 1 column 5" a piping
    // user would see. See `logging_e2e::machine_readable_stdout_is_exactly_the_payload`.
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("search stdout must be pure JSON: {e}\n{stdout}"));

    // Shape is `{"search_type": .., "result": {"kind": "Items", "data": [..]}}`.
    // Read it defensively so a shape change fails with the payload in hand
    // rather than a bare unwrap panic.
    let rows = parsed
        .pointer("/result/data")
        .and_then(|d| d.as_array())
        .unwrap_or_else(|| panic!("no /result/data array in search output:\n{stdout}"));
    assert!(
        !rows.is_empty(),
        "CHUNKS search returned 0 rows after add + cognify — retrieval is broken, \
         not merely unpopulated:\n{stdout}"
    );
    // Positive marker: proves the test did real work rather than skipping.
    eprintln!(
        "[search_live_smoke] CHUNKS returned {} row(s) after add + cognify",
        rows.len()
    );
}

// ---------------------------------------------------------------------------
// Gap 1 — Top-level --help and --version flags
// ---------------------------------------------------------------------------

#[test]
fn top_level_help_flag_prints_usage() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("cognee"));
}

#[test]
fn top_level_version_flag_prints_version() {
    // clap 4's derive only synthesises --version/-V when `version` is set on the
    // root command, so this is a regression guard for that attribute: without it
    // both spellings are rejected as unknown arguments (exit 2).
    let config_home = TempDir::new().expect("temp dir should be created");
    for flag in ["--version", "-V"] {
        make_cmd(&config_home)
            .args([flag])
            .assert()
            .success()
            .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
    }
}

#[test]
fn top_level_version_and_help_survive_an_unreadable_config() {
    // --version is the canonical probe of an installed binary, so it must not
    // depend on config state: argv is answered before `load_settings()` runs.
    // Guards against a regression where both flags parsed only after the config
    // was read, making a corrupt file exit 1 with no version printed.
    let config_home = TempDir::new().expect("temp dir should be created");
    let config_dir = config_home.path().join("cognee-rust");
    std::fs::create_dir_all(&config_dir).expect("config dir should be created");
    std::fs::write(config_dir.join("config.json"), "{ this is not json")
        .expect("corrupt config should be written");

    make_cmd(&config_home)
        .args(["--version"])
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));

    make_cmd(&config_home)
        .args(["--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("cognee"));
}

#[test]
fn top_level_version_output_is_machine_readable() {
    // Logging init used to run first and put `Logging initialized ...` on stdout
    // ahead of the version, so a naive `cognee-cli --version` comparison failed.
    //
    // Both halves of "no logging I/O" are asserted: the stdout shape, and that
    // the subscriber never ran at all. Checking stdout alone would still pass if
    // logging were reintroduced ahead of version handling in a file-only
    // configuration, so the log directory is isolated and required to stay empty.
    let config_home = TempDir::new().expect("temp dir should be created");
    let logs_dir = TempDir::new().expect("temp dir should be created");

    let output = make_cmd(&config_home)
        .env("COGNEE_LOGS_DIR", logs_dir.path())
        .args(["--version"])
        .output()
        .expect("command should run");

    let stdout = String::from_utf8(output.stdout).expect("stdout should be utf-8");
    assert_eq!(
        stdout.trim(),
        format!("cognee-cli {}", env!("CARGO_PKG_VERSION")),
        "--version must print exactly one line with no log preamble"
    );

    let log_entries: Vec<_> = std::fs::read_dir(logs_dir.path())
        .expect("logs dir should be readable")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    assert!(
        log_entries.is_empty(),
        "--version must not initialise logging; found {log_entries:?}"
    );
}

// ---------------------------------------------------------------------------
// Gap 2 — Per-command --help flags
// ---------------------------------------------------------------------------

#[test]
fn add_subcommand_help_flag_prints_usage() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["add", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage").or(predicate::str::contains("usage")));
}

#[test]
fn search_subcommand_help_flag_prints_usage() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["search", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage").or(predicate::str::contains("usage")));
}

#[test]
fn cognify_subcommand_help_flag_prints_usage() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["cognify", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage").or(predicate::str::contains("usage")));
}

#[test]
fn delete_subcommand_help_flag_prints_usage() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["delete", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage").or(predicate::str::contains("usage")));
}

#[test]
fn export_subcommand_help_flag_prints_usage() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["export", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage").or(predicate::str::contains("usage")));
}

#[test]
fn export_rejects_a_format_python_cannot_reimport() {
    // Only `cogx` round-trips into Python; the other Python export formats
    // have no reader, so accepting them would promise a restore we cannot do.
    let config_home = TempDir::new().expect("temp dir should be created");
    // `export` prints the archive path on stdout for `$(cognee-cli export -o …)`,
    // so its diagnostics go to stderr. This assertion used to read `.stdout`
    // because the console layer wrote there — the bug, not the intent.
    make_cmd(&config_home)
        .args(["export", "--format", "graphml"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("graphml").and(predicate::str::contains("cogx")));
}

#[test]
fn vector_reindex_subcommand_help_flag_prints_usage() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["vector-reindex", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage").or(predicate::str::contains("usage")));
}

/// A backend with no ANN index of its own must still say *why* there is nothing
/// to do — a bare "0 indexes" is indistinguishable from a pgvector store that
/// was already fully indexed — and it must name the backend it actually ran
/// against.
///
/// The command deliberately does **not** gate on the provider string. It
/// dispatches through `VectorDB::create_missing_vector_indexes`, whose default
/// answers `Ok(0)`, so an out-of-tree adapter that overrides the method gets a
/// real backfill instead of being told it has none. That is why the assertions
/// below pin the post-dispatch message rather than a pre-flight refusal.
///
/// The assertions are deliberately specific. Bare `contains("lancedb")` and
/// `contains("pgvector")` both hold *by accident*: the LanceDB store logs its
/// own `cognee.lancedb` path while opening, and the summary line names pgvector
/// itself — so a loose version would pin nothing. Match the summary's own
/// sentence, and assert the run really reached the backend.
#[test]
fn vector_reindex_names_the_backend_when_it_has_no_index_to_build() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    config_set(
        &config_home,
        workdir.path(),
        "vector_db_provider",
        "\"lancedb\"",
    );

    make_cmd_in(&config_home, workdir.path())
        .args(["vector-reindex"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("No vector index needed building")
                .and(predicate::str::contains("'lancedb' backend"))
                .and(predicate::str::contains("only pgvector does"))
                .and(predicate::str::contains(
                    "Building any missing vector indexes",
                )),
        );
}

/// `--limit 0` is rejected by the parser rather than accepted as a no-op. A
/// zero budget breaks out of the write loop before the resume cursor is ever
/// set, so the run would report "stopped at the limit" with no cursor to resume
/// from — a dead end the operator cannot continue from.
#[test]
fn edge_reindex_rejects_a_zero_limit() {
    let config_home = TempDir::new().expect("temp dir should be created");

    make_cmd(&config_home)
        .args(["edge-reindex", "--apply", "--limit", "0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("0").and(predicate::str::contains("not in")));
}

/// `run-sequence` refuses `vector-reindex`: an HNSW build over an existing collection runs for an
/// unbounded time and that time lands on the following step's measurement,
/// which is the one thing a sequence file exists to produce.
///
/// Pinned end to end rather than by reading the match arm, because the arm is
/// reachable only through the step parser — a refusal that compiled but never
/// fired (a step name clap rejects first, say) would look identical in review.
/// The step here is the *first* one, so a run that does not refuse proceeds to
/// open the vector store instead of stopping.
#[test]
fn run_sequence_refuses_vector_reindex_as_a_step() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let sequence = workdir.path().join("reindex_step.json");
    std::fs::write(&sequence, r#"[{"command": ["vector-reindex"]}]"#)
        .expect("sequence file should be written");

    make_cmd_in(&config_home, workdir.path())
        .args([
            "run-sequence",
            sequence.to_str().expect("temp path should be UTF-8"),
        ])
        .assert()
        .failure()
        .stdout(
            predicate::str::contains("vector-reindex is not allowed inside run-sequence")
                .and(predicate::str::contains("Building missing vector indexes").not()),
        );
}

/// `edge-reindex --dataset-id` labels the rows it writes; it does not scope the
/// scan, and cannot. The flag name reads exactly like a filter, so the summary
/// line `-h` prints has to say so on its own — the long `--help` prose does not
/// reach an operator who typed `-h`, which is the habit this guards.
///
/// Asserted against `-h` specifically, and on the *absence* of a bare
/// "stamped on the points this run writes" summary: a doc comment whose first
/// line went back to describing the flag neutrally would still pass a loose
/// `contains("dataset")`, which is what makes that version worthless here.
#[test]
fn edge_reindex_short_help_says_dataset_id_is_not_a_filter() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["edge-reindex", "-h"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("NOT a filter")
                .and(predicate::str::contains("whole graph"))
                .and(predicate::str::contains("--apply")),
        );
}

/// `run-sequence` refuses `edge-reindex`, the same way it refuses
/// `vector-reindex`: store maintenance is not a pipeline step, and here
/// applying also bills an unbounded, data-dependent number of embeddings into
/// the middle of a measured run.
///
/// Pinned end to end for the same reason as its neighbour — the arm is
/// reachable only through the step parser, so a refusal that compiled but never
/// fired would look identical in review. The step is the *first* one, so a run
/// that fails to refuse proceeds to open the graph store instead of stopping,
/// which the second predicate catches.
#[test]
fn run_sequence_refuses_edge_reindex_as_a_step() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let sequence = workdir.path().join("edge_reindex_step.json");
    std::fs::write(&sequence, r#"[{"command": ["edge-reindex"]}]"#)
        .expect("sequence file should be written");

    make_cmd_in(&config_home, workdir.path())
        .args([
            "run-sequence",
            sequence.to_str().expect("temp path should be UTF-8"),
        ])
        .assert()
        .failure()
        .stdout(
            predicate::str::contains("edge-reindex is not allowed inside run-sequence")
                .and(predicate::str::contains("Scanning the whole graph").not()),
        );
}

#[test]
fn config_subcommand_help_flag_prints_usage() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["config", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage").or(predicate::str::contains("usage")));
}

// ---------------------------------------------------------------------------
// Gap 3 — search with missing required query argument
// ---------------------------------------------------------------------------

#[test]
fn search_without_query_argument_fails() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["search"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("required")
                .or(predicate::str::contains("error"))
                .or(predicate::str::contains("Usage")),
        );
}

// ---------------------------------------------------------------------------
// Gap 4 — Invalid search type is rejected with non-zero exit code
// ---------------------------------------------------------------------------

#[test]
fn search_with_invalid_query_type_fails() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        "\"./cognee_data\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        "\"sqlite::memory:\"",
    );

    make_cmd_in(&config_home, workdir.path())
        .args(["search", "some query", "--query-type", "INVALID_TYPE"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("invalid")
                .or(predicate::str::contains("error"))
                .or(predicate::str::contains("INVALID_TYPE")),
        );
}

// ---------------------------------------------------------------------------
// Gap 5 — Full search option parsing (structural, no backend)
// ---------------------------------------------------------------------------

#[test]
fn search_full_option_parsing_does_not_fail_on_argument_errors() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        "\"./cognee_data\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        "\"sqlite::memory:\"",
    );

    // All arguments are structurally valid. The command may fail with a
    // business-logic error ("No datasets found") but must not fail with a
    // clap argument-parsing error (exit code 2, "Usage:" in stderr).
    // Note: --datasets uses append semantics, so multiple datasets require
    // repeated flags (--datasets d1 --datasets d2).
    let output = make_cmd_in(&config_home, workdir.path())
        .args([
            "search",
            "test query",
            "--query-type",
            "CHUNKS",
            "--datasets",
            "d1",
            "--datasets",
            "d2",
            "--top-k",
            "5",
            "--output-format",
            "json",
        ])
        .output()
        .expect("command should run");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Usage:") || output.status.code() != Some(2),
        "command should not fail with an argument-parsing error; stderr: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Gap 6 — cognify full option parsing (structural, no LLM)
// ---------------------------------------------------------------------------

#[test]
fn cognify_with_datasets_option_does_not_fail_on_argument_errors() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    config_set(
        &config_home,
        workdir.path(),
        "default_user_id",
        "\"00000000-0000-0000-0000-000000000000\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        "\"./cognee_data\"",
    );
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        "\"sqlite::memory:\"",
    );

    // Structurally valid; may fail with "No datasets found" (business logic)
    // but must not fail due to clap argument-parsing.
    // Note: --datasets uses append semantics; pass one dataset name per flag.
    let output = make_cmd_in(&config_home, workdir.path())
        .args(["cognify", "--datasets", "d1", "--datasets", "d2"])
        .output()
        .expect("command should run");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stdout.contains("No datasets found")
            || stdout.contains("Cognify completed")
            || !stderr.contains("Usage:"),
        "unexpected output — stdout: {stdout}, stderr: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Gap 7 — Invalid command name returns non-zero exit code
// ---------------------------------------------------------------------------

#[test]
fn invalid_command_name_returns_nonzero_exit_code() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["invalid_command"])
        .assert()
        .failure();
}

/// A report probes ids and embeds nothing, so it must run on a host with no
/// embedding backend configured. The engine is resolved only under `--apply`;
/// resolving it up front made the advertised "a few key probes" report fail
/// before the scan started, on exactly the host an operator triaging a crashed
/// run tends to be on.
#[test]
fn edge_reindex_report_runs_without_an_embedding_backend() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    config_set(
        &config_home,
        workdir.path(),
        "embedding_provider",
        "\"openai\"",
    );

    // No key, no local model: resolving an engine here would fail.
    make_cmd_in(&config_home, workdir.path())
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_KEY")
        .env_remove("LLM_API_KEY")
        .args(["edge-reindex"])
        .assert()
        .success()
        .stdout(predicate::str::contains("report only"));
}

/// A `--resume-after` that skips every edge type must fail rather than print
/// "every edge type already has a vector row" — the counts are all zero either
/// way, and a mistyped cursor would otherwise read as a repaired graph.
#[test]
fn edge_reindex_rejects_a_cursor_that_skips_everything() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");

    make_cmd_in(&config_home, workdir.path())
        .args(["edge-reindex", "--resume-after", "zzzzzzzz"])
        .assert()
        .failure()
        // `console_stream_for` routes this command's tracing output to stdout,
        // and `main` reports a `CliError` through `error!`, so the message
        // lands there rather than on stderr.
        .stdout(predicate::str::contains("skipped every edge type"));
}

// ---------------------------------------------------------------------------
// SDK-501 follow-on — the cognify failure summary an operator can act on
//
// `cognify()` already records exactly which documents failed: the
// `FailureReport` on the `Ok` result. Until this summary existed the CLI
// did not read it, so a tolerantly-completed run over a large corpus reported only
// "Cognify completed." and the operator had no way to learn what was missing.
//
// These cases drive `format_failure_summary` directly rather than a live run:
// producing a *tolerated* failure end-to-end needs an LLM that fails for some
// documents and not others, which no offline fixture can arrange. The function
// is the whole of the decision — `run()` prints its `Some` and prints nothing
// for its `None` — so pinning it pins the behaviour.
// ---------------------------------------------------------------------------

use cognee::cognify::{FailureReport, FailureStage, StageFailure};
use cognee_cli::commands::cognify::format_failure_summary;

/// One item-failing failure of chunk `chunk_id` of document `data_id`.
///
/// The chunk id is a parameter, not a constant: `FailureReport` counts the
/// ratio numerator as *distinct* chunk ids (a set since #229, so a chunk that
/// fails twice is charged once). A shared constant id collapses every failure
/// onto one chunk and silently turns "3 failed chunks" into 1.
fn chunk_failure(data_id: uuid::Uuid, chunk_id: u128) -> StageFailure {
    StageFailure {
        stage: FailureStage::GraphExtraction,
        data_id,
        chunk_id: Some(uuid::Uuid::from_u128(0x00C0_FFEE_0000 + chunk_id)),
        error: "llm refused".to_string(),
        fails_item: true,
    }
}

#[test]
fn cognify_failure_summary_reports_counts_ratio_and_failed_ids() {
    let failed_a = uuid::Uuid::from_u128(1);
    let failed_b = uuid::Uuid::from_u128(2);
    let unreached = uuid::Uuid::from_u128(3);

    let mut report = FailureReport::default();
    report.record(chunk_failure(failed_a, 1));
    // A second chunk of the *same* document fails. This is what makes the
    // three counts mutually distinguishable — 3 failures over 2 documents —
    // so an assertion cannot pass by reading the wrong number: with all three
    // equal, swapping `failed_items().len()` for `total()` in the summary went
    // undetected.
    report.record(chunk_failure(failed_a, 2));
    report.record(chunk_failure(failed_b, 3));
    report.mark_unreached(unreached);
    // 3 distinct item-failing chunks out of 12 chunks -> ratio 0.25.
    report.note_totals(3, 12);

    let summary = format_failure_summary("papers", &report)
        .expect("a report with failures must produce a summary");

    // Specific values, not substrings that could appear incidentally.
    assert!(
        summary.contains("Dataset 'papers': cognify completed with failures"),
        "summary must name the dataset and the condition: {summary}"
    );
    assert!(
        summary.contains("2 document(s) failed"),
        "failed-document count wrong: {summary}"
    );
    assert!(
        summary.contains("1 never attempted"),
        "unreached count wrong: {summary}"
    );
    assert!(
        summary.contains("3 failure(s) recorded"),
        "total failure count wrong: {summary}"
    );
    assert!(
        summary.contains("chunk failure ratio 0.2500"),
        "chunk failure ratio wrong: {summary}"
    );
    // Both failed ids, and not the unreached one (it is counted, not listed).
    assert!(
        summary.contains(&failed_a.to_string()) && summary.contains(&failed_b.to_string()),
        "both failed data ids must be listed: {summary}"
    );
    assert!(
        !summary.contains(&unreached.to_string()),
        "unreached ids are counted, not listed under `Failed data ids`: {summary}"
    );
}

#[test]
fn cognify_failure_summary_is_absent_for_a_clean_run() {
    // Exactly what a clean run hands `run()`: the pipeline's default report.
    let report = FailureReport::default();

    let summary = format_failure_summary("papers", &report);

    assert!(
        summary.is_none(),
        "a clean run must print nothing extra, got: {summary:?}"
    );
    // The negative assertion an incidental substring cannot satisfy: the
    // distinctive marker must appear nowhere in what a clean run would print.
    let printed = summary.unwrap_or_default();
    assert!(
        !printed.contains("cognify completed with failures"),
        "clean run leaked the failure marker: {printed}"
    );
}

#[test]
fn cognify_failure_summary_truncates_a_large_failed_id_list() {
    let mut report = FailureReport::default();
    for i in 1..=12u128 {
        report.record(chunk_failure(uuid::Uuid::from_u128(i), i));
    }
    report.note_totals(12, 12);

    let summary = format_failure_summary("papers", &report).expect("12 failures produce a summary");

    assert!(
        summary.contains("12 document(s) failed"),
        "the count must be the true total, not the preview length: {summary}"
    );
    assert!(
        summary.contains("(first 10 of 12)"),
        "a long id list must say how many it is showing: {summary}"
    );
    // The 11th and 12th ids are past the preview window.
    assert!(
        !summary.contains(&uuid::Uuid::from_u128(11).to_string()),
        "id 11 must be truncated away: {summary}"
    );
}

/// Build a report whose only content is `n` item-failing chunk failures, one
/// per document, with ids `from_u128(1..=n)` — which `BTreeSet` keeps in that
/// order, so "the first ten" is `1..=10`.
fn report_with_failed_documents(n: u128) -> FailureReport {
    let mut report = FailureReport::default();
    for i in 1..=n {
        report.record(chunk_failure(uuid::Uuid::from_u128(i), i));
    }
    let n_usize = usize::try_from(n).expect("test counts are small");
    report.note_totals(n_usize, n_usize);
    report
}

#[test]
fn cognify_failure_summary_lists_exactly_ten_ids_without_a_truncation_note() {
    // The boundary the truncation branch turns on. At exactly the preview
    // width nothing is hidden, so claiming "(first 10 of 10)" would be a
    // misleading operator report — and a `>` that should have been `>=`
    // produces exactly that.
    let summary = format_failure_summary("papers", &report_with_failed_documents(10))
        .expect("10 failures produce a summary");

    assert!(
        !summary.contains("(first "),
        "nothing was truncated at exactly the preview width: {summary}"
    );
    for i in 1..=10u128 {
        assert!(
            summary.contains(&uuid::Uuid::from_u128(i).to_string()),
            "id {i} must be listed in full at the boundary: {summary}"
        );
    }
    assert!(
        summary.contains("10 document(s) failed"),
        "failed-document count wrong: {summary}"
    );
}

#[test]
fn cognify_failure_summary_truncates_at_the_first_id_past_the_preview() {
    // One past the boundary: the note appears, and names the true total.
    let summary = format_failure_summary("papers", &report_with_failed_documents(11))
        .expect("11 failures produce a summary");

    assert!(
        summary.contains("(first 10 of 11)"),
        "the 11th id must trigger the truncation note: {summary}"
    );
    assert!(
        !summary.contains(&uuid::Uuid::from_u128(11).to_string()),
        "the 11th id itself must not be listed: {summary}"
    );
    assert!(
        summary.contains(&uuid::Uuid::from_u128(10).to_string()),
        "the 10th id is still inside the preview window: {summary}"
    );
}

#[test]
fn cognify_failure_summary_says_none_when_every_document_went_unreached() {
    // A `FailFast` stop before any document was attempted: nothing *failed*,
    // but work was left outstanding, so the run is still not clean.
    let mut report = FailureReport::default();
    report.mark_unreached(uuid::Uuid::from_u128(7));
    report.mark_unreached(uuid::Uuid::from_u128(8));
    report.note_totals(2, 0);

    let summary = format_failure_summary("papers", &report)
        .expect("outstanding work must still produce a summary");

    assert!(
        summary.contains("0 document(s) failed"),
        "no document failed here: {summary}"
    );
    assert!(
        summary.contains("2 never attempted"),
        "unreached count wrong: {summary}"
    );
    assert!(
        summary.contains("Failed data ids: none."),
        "an empty failed set must read as `none`, not as an empty list: {summary}"
    );
    // A run with no chunks divides by zero unless the ratio guards it.
    assert!(
        summary.contains("chunk failure ratio 0.0000"),
        "a chunkless run's ratio must be 0: {summary}"
    );
    // Unreached documents really are outstanding — they were excluded from the
    // completion markers, so a re-run does pick them up.
    assert!(
        summary.contains("Re-run cognify for this dataset to retry them."),
        "outstanding work must carry the retry advice: {summary}"
    );
}

#[test]
fn cognify_failure_summary_does_not_advise_a_pointless_re_run() {
    // `tolerate_summarization_failures` records a failure that fails no item
    // (`tasks.rs`: `fails_item: !config.tolerate_summarization_failures`), so
    // the report is non-empty while every document still ends the run marked
    // complete. `rollback` persists nothing for such a run — nothing is
    // outstanding — and the console line must not contradict that by telling
    // the operator to re-run a dataset the markers would make a no-op.
    let mut report = FailureReport::default();
    report.record(StageFailure {
        stage: FailureStage::Summarization,
        data_id: uuid::Uuid::from_u128(42),
        chunk_id: Some(uuid::Uuid::from_u128(0xC0FFEE)),
        error: "summary llm refused".to_string(),
        fails_item: false,
    });
    report.note_totals(1, 4);

    let summary = format_failure_summary("papers", &report)
        .expect("a recorded failure is still worth reporting");

    assert!(
        summary.contains("1 failure(s) recorded"),
        "the tolerated failure must still be counted: {summary}"
    );
    assert!(
        summary.contains("0 document(s) failed") && summary.contains("0 never attempted"),
        "a tolerated failure leaves no document behind: {summary}"
    );
    assert!(
        !summary.contains("Re-run cognify"),
        "a re-run would skip the dataset; advising one is false: {summary}"
    );
    assert!(
        summary.contains("No documents are outstanding"),
        "the line must say why there is nothing to do: {summary}"
    );
}

/// `--graph-schema` / `--chunk-attachment` are parsed and validated before any
/// component is built: each bad value fails with exit code 2 and says why,
/// rather than being ignored.
#[test]
fn cognify_rejects_invalid_graph_schema_flags() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let valid = workdir.path().join("graph.json");
    std::fs::write(
        &valid,
        r#"{"title": "Graph", "type": "object", "properties": {"name": {"type": "string"}}}"#,
    )
    .expect("write schema");
    let bad_title = workdir.path().join("bad_title.json");
    std::fs::write(&bad_title, r#"{"title": "graph", "properties": {}}"#).expect("write schema");
    let not_json = workdir.path().join("not_json.json");
    std::fs::write(&not_json, "{ not json").expect("write schema");
    let valid = valid.to_str().expect("utf-8 path");
    let bad_title = bad_title.to_str().expect("utf-8 path");
    let not_json = not_json.to_str().expect("utf-8 path");
    let missing = workdir.path().join("missing.json");
    let missing = missing.to_str().expect("utf-8 path");
    let spec_with_unknown_target = workdir.path().join("bad_spec.json");
    std::fs::write(
        &spec_with_unknown_target,
        r#"{"entities": [{"name": "Person", "fields": [
            {"kind": "relation", "name": "r", "relation": {"target_entity_name": "Nowhere"}}
        ]}]}"#,
    )
    .expect("write spec");
    let spec_with_unknown_target = spec_with_unknown_target.to_str().expect("utf-8 path");
    // Compiles, but a lowercase root is not a class name Python can build.
    let lowercase_root_spec = workdir.path().join("lowercase_root.json");
    std::fs::write(
        &lowercase_root_spec,
        r#"{"entities": [{"name": "person"}]}"#,
    )
    .expect("write spec");
    let lowercase_root_spec = lowercase_root_spec.to_str().expect("utf-8 path");

    for (command, args, expected) in [
        (
            "cognify",
            vec!["--chunk-attachment", "all"],
            "chunk_attachment requires graph_schema",
        ),
        (
            "cognify",
            vec!["--graph-schema", bad_title],
            "Invalid graph schema",
        ),
        (
            "cognify",
            vec!["--graph-schema", not_json],
            "not valid JSON",
        ),
        (
            "cognify",
            vec!["--graph-schema", missing],
            "Cannot read --graph-schema",
        ),
        (
            "add-and-cognify",
            vec!["some text", "--chunk-attachment", "direct"],
            "chunk_attachment requires graph_schema",
        ),
        (
            "cognify",
            vec!["--graph-spec", spec_with_unknown_target],
            "targets undeclared entity 'Nowhere'",
        ),
        (
            "cognify",
            vec!["--graph-spec", not_json],
            "Invalid --graph-spec",
        ),
        (
            "cognify",
            vec!["--graph-spec", missing],
            "Cannot read --graph-spec",
        ),
        (
            "add-and-cognify",
            vec!["some text", "--graph-spec", lowercase_root_spec],
            "Invalid graph schema",
        ),
    ] {
        make_cmd_in(&config_home, workdir.path())
            .arg(command)
            .args(&args)
            .assert()
            .code(2)
            .stdout(predicate::str::contains(expected));
    }

    // A schema and a spec are two spellings of one model: clap refuses both.
    make_cmd_in(&config_home, workdir.path())
        .args(["cognify", "--graph-schema", valid, "--graph-spec", valid])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("cannot be used with"));

    // Clap owns the value set: anything but `direct` / `all` is a usage error.
    make_cmd_in(&config_home, workdir.path())
        .args(["cognify", "--chunk-attachment", "everything"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("invalid value 'everything'"));
}

/// The event-graph pipeline and its flag are gone (SDK-1039): Python ignores
/// `temporal_cognify` since 1.6.3, and Rust removed it outright, so the flag
/// is an unknown argument rather than a silent no-op.
#[test]
fn cognify_rejects_the_removed_temporal_cognify_flag() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    for command in ["cognify", "add-and-cognify"] {
        let mut cmd = make_cmd_in(&config_home, workdir.path());
        cmd.arg(command);
        if command == "add-and-cognify" {
            cmd.arg("some text");
        }
        cmd.arg("--temporal-cognify")
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "unexpected argument '--temporal-cognify'",
            ));
    }
}

/// A valid `--graph-schema` / `--chunk-attachment` reaches the run: the
/// extraction request carries the custom schema (its unique title), not the
/// default `KnowledgeGraph` shape. The local LLM endpoint refuses every
/// request, so the command fails after the request — what matters is that the
/// flag-validated config, not a fresh one from the settings, drove it.
/// Gated like the search cases: the run builds the default graph backend
/// before it extracts.
#[cfg(feature = "ladybug")]
#[test]
fn a_valid_graph_schema_flag_reaches_the_extraction_request() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    // One schema title per command, so each command's request is seen. The
    // last is a `--graph-spec` whose root entity compiles to that title.
    let titles = ["CliProbeCognify", "CliProbeAddAndCognify", "CliProbeSpec"];
    let (endpoint, server, probes) = rt.block_on(async {
        let mut server = mockito::Server::new_async().await;
        let mut probes = Vec::new();
        for title in titles {
            probes.push(
                server
                    .mock("POST", mockito::Matcher::Any)
                    .match_body(mockito::Matcher::Regex(title.to_string()))
                    .with_status(400)
                    .with_body(r#"{"error": {"message": "refused by the test endpoint"}}"#)
                    .expect_at_least(1)
                    .create_async()
                    .await,
            );
        }
        (server.url(), server, probes)
    });

    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");
    for (key, value) in [
        (
            "default_user_id",
            "\"00000000-0000-0000-0000-000000000000\"".to_string(),
        ),
        (
            "data_root_directory",
            format!("\"{}\"", workdir.path().join("cognee_data").display()),
        ),
        (
            "relational_db_url",
            format!("\"sqlite://{}\"", db_file_path.display()),
        ),
    ] {
        config_set(&config_home, workdir.path(), key, &value);
    }
    let schemas: Vec<String> = titles
        .iter()
        .map(|title| {
            let path = workdir.path().join(format!("{title}.json"));
            std::fs::write(
                &path,
                format!(
                    r#"{{"title": "{title}", "type": "object",
                        "properties": {{"name": {{"type": "string"}}}}, "required": ["name"]}}"#
                ),
            )
            .expect("write schema");
            path.to_str().expect("utf-8 path").to_string()
        })
        .collect();
    let llm_env = |cmd: &mut Command| {
        cmd.env("MOCK_EMBEDDING", "true")
            .env("LLM_PROVIDER", "openai")
            .env("LLM_MODEL", "gpt-4o-mini")
            .env("LLM_API_KEY", "sk-test")
            .env("LLM_ENDPOINT", &endpoint)
            .env("LLM_MAX_RETRIES", "1")
            .env("LLM_NETWORK_RETRIES", "1")
            .env("LLM_MIN_RETRY_SECONDS", "0");
    };

    make_cmd_in(&config_home, workdir.path())
        .args(["add", "Alice works at Acme.", "--dataset-name", "schema_ds"])
        .assert()
        .success();
    let mut cognify = make_cmd_in(&config_home, workdir.path());
    llm_env(&mut cognify);
    cognify
        .args(["cognify", "--datasets", "schema_ds"])
        .args(["--graph-schema", &schemas[0], "--chunk-attachment", "all"])
        .assert()
        .failure();

    let mut add_and_cognify = make_cmd_in(&config_home, workdir.path());
    llm_env(&mut add_and_cognify);
    add_and_cognify
        .args([
            "add-and-cognify",
            "Bob works at Initech.",
            "--dataset-name",
            "schema_ds2",
        ])
        .args([
            "--graph-schema",
            &schemas[1],
            "--chunk-attachment",
            "direct",
        ])
        .assert()
        .failure();

    let spec = workdir.path().join("spec.json");
    std::fs::write(
        &spec,
        format!(r#"{{"entities": [{{"name": "{}"}}]}}"#, titles[2]),
    )
    .expect("write spec");
    let mut spec_cognify = make_cmd_in(&config_home, workdir.path());
    llm_env(&mut spec_cognify);
    spec_cognify
        .args(["cognify", "--datasets", "schema_ds"])
        .args(["--graph-spec", spec.to_str().expect("utf-8 path")])
        .assert()
        .failure();

    // Each command sent its custom schema.
    for probe in probes {
        rt.block_on(probe.assert_async());
    }
    drop(server);
}

#[test]
fn cognify_help_lists_graph_schema_flags() {
    let config_home = TempDir::new().expect("temp dir should be created");
    make_cmd(&config_home)
        .args(["cognify", "--help"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("--graph-schema <FILE>")
                .and(predicate::str::contains("--graph-spec <FILE>"))
                .and(predicate::str::contains("--chunk-attachment")),
        );
}

/// `add-and-cognify` takes the keyless path `cognify` has (SDK-1702): a code
/// project needs neither an LLM nor the graph extractor, so the keyless `auto`
/// default does not fail it. `cognify --extractor` is still checked up front:
/// a kind nothing is registered under fails even on a code-only dataset.
#[cfg(unix)]
#[test]
fn add_and_cognify_of_a_code_project_is_keyless() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"sqlite://{}\"", db_file_path.display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    let enola =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../code-graph/tests/fixtures/bin/enola");
    let repo = workdir.path().join("shop");
    std::fs::create_dir(&repo).expect("repo dir");
    std::fs::write(repo.join("pyproject.toml"), "[project]\nname = \"shop\"\n").expect("write");
    std::fs::write(repo.join("main.py"), "def main():\n    pass\n").expect("write");
    std::fs::write(repo.join(".fake-enola"), "snapshot:basic").expect("write");

    let keyless = || {
        let mut cmd = make_cmd_in(&config_home, workdir.path());
        for var in [
            "LLM_API_KEY",
            "OPENAI_TOKEN",
            "EMBEDDING_API_KEY",
            "LLM_PROVIDER",
            "MOCK_LLM",
            "COGNEE_SKIP_PREFLIGHT",
            "COGNEE_SKIP_CONNECTION_TEST",
            "GRAPH_EXTRACTOR",
        ] {
            cmd.env_remove(var);
        }
        cmd.env("MOCK_EMBEDDING", "true");
        cmd.env("ENOLA_PATH", &enola);
        cmd
    };

    keyless()
        .args([
            "add-and-cognify",
            repo.to_str().expect("utf-8 path"),
            "--dataset-name",
            "code_ds",
        ])
        .assert()
        .success();
    assert_eq!(count_data_rows(&db_file_path), 1, "the repository only");
    assert!(repo.join(".enola").join("facts.jsonl").is_file());

    // `cognify` of the same dataset is keyless too.
    keyless()
        .args(["cognify", "--datasets", "code_ds"])
        .assert()
        .success();

    keyless()
        .args([
            "cognify",
            "--datasets",
            "code_ds",
            "--extractor",
            "no-such-extractor-code",
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("no-such-extractor-code"));

    // Only a document: the keyless `auto` default is refused before the add,
    // so nothing is stored for a call that could not cognify it. Without
    // `MOCK_EMBEDDING`, which keeps the configuration as given (the LLM
    // extractor) and so is not keyless.
    let notes = workdir.path().join("notes.txt");
    std::fs::write(&notes, "Some notes.\n").expect("write");
    let mut document_only = keyless();
    document_only.env_remove("MOCK_EMBEDDING");
    document_only
        .args([
            "add-and-cognify",
            notes.to_str().expect("utf-8 path"),
            "--dataset-name",
            "code_ds",
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "Graph extractor initialization failed",
        ));
    assert_eq!(
        count_data_rows(&db_file_path),
        1,
        "the document was not added"
    );
}

/// `search -t CODE` and `recall -t CODE` over a code graph indexed with
/// `remember --content-type code`, keyless (SDK-1056 P3): the CODE options
/// reach the operation, the pretty printer shows each result and its
/// diagram, `--diagram-out` writes the Mermaid page, and recall runs the
/// query in its `code` source. The options need `-t CODE`.
#[cfg(unix)]
#[test]
fn code_search_and_recall_run_the_code_graph() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"sqlite://{}\"", db_file_path.display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    let enola =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../code-graph/tests/fixtures/bin/enola");
    let repo = workdir.path().join("shop");
    std::fs::create_dir(&repo).expect("repo dir");
    std::fs::write(repo.join("pyproject.toml"), "[project]\nname = \"shop\"\n").expect("write");
    std::fs::write(repo.join("main.py"), "def main():\n    pass\n").expect("write");
    std::fs::write(repo.join(".fake-enola"), "snapshot:basic").expect("write");

    let keyless = || {
        let mut cmd = make_cmd_in(&config_home, workdir.path());
        for var in [
            "LLM_API_KEY",
            "OPENAI_TOKEN",
            "EMBEDDING_API_KEY",
            "LLM_PROVIDER",
            "MOCK_LLM",
            "COGNEE_SKIP_PREFLIGHT",
            "COGNEE_SKIP_CONNECTION_TEST",
            "GRAPH_EXTRACTOR",
        ] {
            cmd.env_remove(var);
        }
        cmd.env("MOCK_EMBEDDING", "true");
        cmd.env("ENOLA_PATH", &enola);
        cmd
    };

    keyless()
        .args([
            "remember",
            repo.to_str().expect("utf-8 path"),
            "--content-type",
            "code",
            "--dataset-name",
            "code_ds",
        ])
        .assert()
        .success();

    let page = workdir.path().join("out").join("arch.html");
    keyless()
        .args([
            "search",
            "",
            "-t",
            "CODE",
            "-d",
            "code_ds",
            "--code-query",
            r#"{"operation": "architecture"}"#,
            "--diagram-out",
            page.to_str().expect("utf-8 path"),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Found 1 result(s) using CODE:"))
        .stdout(predicate::str::contains("Result 1: architecture"))
        .stdout(predicate::str::contains("```mermaid"))
        .stdout(predicate::str::contains(format!(
            "Diagram written to {}",
            page.display()
        )));
    let html = std::fs::read_to_string(&page).expect("the diagram page");
    assert!(html.starts_with("<!doctype html>"), "{html}");
    assert!(html.contains("mermaid.initialize"), "{html}");

    // recall runs the code query in its `code` source; JSON lists the items.
    let output = keyless()
        .args([
            "recall",
            "main",
            "-t",
            "CODE",
            "-d",
            "code_ds",
            "--code-query",
            r#"{"operation": "capabilities"}"#,
            "-f",
            "json",
        ])
        .output()
        .expect("recall runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let items: serde_json::Value = serde_json::from_slice(&output.stdout).expect("a JSON document");
    assert_eq!(items[0]["kind"], "code", "{items}");
    assert_eq!(items[0]["raw"]["operation"], "capabilities", "{items}");

    // A seed the code graph cannot resolve is no code facts, not an error.
    keyless()
        .args([
            "recall",
            "no_such_symbol_anywhere",
            "-t",
            "CODE",
            "-d",
            "code_ds",
            "--code-query",
            r#"{"operation": "neighbors"}"#,
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("No results found for your query."));

    // The CODE options need `-t CODE`; an unknown operation is refused.
    keyless()
        .args(["search", "q", "-t", "CHUNKS", "--diagram", "mermaid"])
        .assert()
        .failure()
        .code(2)
        .stdout(predicate::str::contains(
            "--code-query, --diagram and --diagram-out require --query-type CODE.",
        ));
    keyless()
        .args([
            "recall",
            "q",
            "-t",
            "CODE",
            "-d",
            "code_ds",
            "--code-query",
            r#"{"operation": "teleport"}"#,
        ])
        .assert()
        .failure()
        .code(2);
}

/// `remember --content-type code` indexes a local repository as a code graph
/// on a keyless setup (SDK-1053 O5): one code-repo row, no documents, no LLM.
/// enola is the fake script of the `cognee-code-graph` tests. The content
/// type refuses `--session-id`, `--extractor` and unknown values.
#[cfg(unix)]
#[test]
fn remember_content_type_code_is_keyless() {
    let config_home = TempDir::new().expect("temp dir should be created");
    let workdir = TempDir::new().expect("temp dir should be created");
    let db_file_path = workdir.path().join("cognee.db");
    std::fs::File::create(&db_file_path).expect("sqlite database file should be created");
    config_set(
        &config_home,
        workdir.path(),
        "relational_db_url",
        &format!("\"sqlite://{}\"", db_file_path.display()),
    );
    config_set(
        &config_home,
        workdir.path(),
        "data_root_directory",
        &format!("\"{}\"", workdir.path().join("cognee_data").display()),
    );
    let enola =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../code-graph/tests/fixtures/bin/enola");
    let repo = workdir.path().join("shop");
    std::fs::create_dir(&repo).expect("repo dir");
    std::fs::write(repo.join("pyproject.toml"), "[project]\nname = \"shop\"\n").expect("write");
    std::fs::write(repo.join("main.py"), "def main():\n    pass\n").expect("write");
    std::fs::write(repo.join("README.md"), "Shop.\n").expect("write");
    std::fs::write(repo.join(".fake-enola"), "snapshot:basic").expect("write");

    let keyless = || {
        let mut cmd = make_cmd_in(&config_home, workdir.path());
        for var in [
            "LLM_API_KEY",
            "OPENAI_TOKEN",
            "EMBEDDING_API_KEY",
            "LLM_PROVIDER",
            "MOCK_LLM",
            "COGNEE_SKIP_PREFLIGHT",
            "COGNEE_SKIP_CONNECTION_TEST",
            "GRAPH_EXTRACTOR",
        ] {
            cmd.env_remove(var);
        }
        cmd.env("MOCK_EMBEDDING", "true");
        cmd.env("ENOLA_PATH", &enola);
        cmd
    };

    keyless()
        .args([
            "remember",
            repo.to_str().expect("utf-8 path"),
            "--content-type",
            "code",
            "--dataset-name",
            "code_ds",
        ])
        .assert()
        .success();
    assert_eq!(count_data_rows(&db_file_path), 1, "the repository only");
    assert!(repo.join(".enola").join("facts.jsonl").is_file());

    for (extra, message) in [
        (
            vec!["--session-id", "s1"],
            "session_id is not applicable to content_type='code'",
        ),
        (
            vec!["--extractor", "llm"],
            "--extractor is not supported with --content-type code",
        ),
    ] {
        let mut args = vec![
            "remember",
            repo.to_str().expect("utf-8 path"),
            "--content-type",
            "code",
        ];
        args.extend(extra);
        keyless()
            .args(args)
            .assert()
            .failure()
            .stdout(predicate::str::contains(message));
    }
    keyless()
        .args(["remember", "x", "--content-type", "skills"])
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "content_type='skills' is not supported by this SDK yet",
        ));
}
