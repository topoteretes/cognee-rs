//! The `Settings` key registry: one row per setting.
//!
//! Every surface that addresses a setting by name goes through this table:
//!
//! * the env binding, [`Settings::overlay_from`],
//! * the generic setter, [`ConfigManager::set`](super::ConfigManager::set),
//!   which the Python, C, TypeScript and Java bindings call,
//! * the CLI's `config list | get | set | unset`.
//!
//! So a setting added here is settable from env, from code and from the CLI
//! at once, and the three cannot drift apart. Adding a setting is a field on
//! [`Settings`] (with its default) plus one row below; see
//! `docs/configuration.md` § "Adding a setting".
//!
//! A row names the field, its parse rules (`kind`), the env vars that bind it
//! in priority order (an alias is read only when every earlier variable is
//! unset or empty), any alternate setting keys, and whether the value is a
//! secret.

use serde_json::Value;

use std::sync::OnceLock;

use cognee_config_core::ConfigSchema;

use super::{ConfigError, EnvSource, Settings, sslmode_from_connect_args};

/// One setting: its key, how it is read from env and JSON, and how it is
/// shown and reset.
pub struct KeySpec {
    /// The setting key: the `Settings` field name, and its serde name.
    pub key: &'static str,
    /// Alternate keys accepted by the setters (e.g. `embedding_model`).
    pub key_aliases: &'static [&'static str],
    /// Env vars that bind this setting, in priority order. Empty when the
    /// setting has no env binding.
    pub env: &'static [&'static str],
    /// Whether the value is a credential that must not be shown unmasked.
    pub secret: bool,
    /// Whether the value is part of `Settings`' serialized form, and so
    /// survives a save/load of a config file. `false` only for the two
    /// `#[serde(skip)]` fields.
    pub persisted: bool,
    pub(super) overlay: fn(&mut Settings, &dyn EnvSource),
    pub(super) set: fn(&mut Settings, &str, Value) -> Result<(), ConfigError>,
    pub(super) get: fn(&Settings) -> Value,
    pub(super) reset: fn(&mut Settings, &Settings),
}

impl std::fmt::Debug for KeySpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeySpec")
            .field("key", &self.key)
            .field("key_aliases", &self.key_aliases)
            .field("env", &self.env)
            .field("secret", &self.secret)
            .field("persisted", &self.persisted)
            .finish_non_exhaustive()
    }
}

/// Every setting, in `Settings` field order.
pub fn keys() -> &'static [KeySpec] {
    KEYS
}

/// The row for `key`, matching the setting key or one of its aliases.
pub fn key_spec(key: &str) -> Option<&'static KeySpec> {
    KEYS.iter()
        .find(|spec| spec.key == key || spec.key_aliases.contains(&key))
}

// -- Per-kind parse rules -----------------------------------------------------
//
// These are the rules `overlay_from_env` and `ConfigManager::set` have always
// applied; `tests/config_key_golden.rs` pins them.

/// The first variable of `names` that is set to a non-empty value.
fn first_set(env: &dyn EnvSource, names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| env.get(name).filter(|v| !v.is_empty()))
}

fn mismatch(key: &str, reason: &str) -> ConfigError {
    ConfigError::TypeMismatch {
        key: key.to_string(),
        reason: reason.to_string(),
    }
}

mod kind {
    use super::{ConfigError, EnvSource, Value, first_set, mismatch};

    pub(super) fn overlay_str(field: &mut String, env: &dyn EnvSource, names: &[&str]) {
        if let Some(v) = first_set(env, names) {
            *field = v;
        }
    }

    /// An integer: a value that does not parse leaves the field untouched,
    /// and does not fall through to a later alias.
    pub(super) fn overlay_parsed<T: std::str::FromStr>(
        field: &mut T,
        env: &dyn EnvSource,
        names: &[&str],
    ) {
        if let Some(n) = first_set(env, names).and_then(|v| v.parse::<T>().ok()) {
            *field = n;
        }
    }

    pub(super) fn overlay_opt_parsed<T: std::str::FromStr>(
        field: &mut Option<T>,
        env: &dyn EnvSource,
        names: &[&str],
    ) {
        if let Some(n) = first_set(env, names).and_then(|v| v.parse::<T>().ok()) {
            *field = Some(n);
        }
    }

    /// `true | 1 | yes | on` (trimmed, case-insensitive) is true; any other
    /// non-empty value is false.
    pub(super) fn overlay_bool(field: &mut bool, env: &dyn EnvSource, names: &[&str]) {
        if let Some(v) = first_set(env, names) {
            *field = cognee_utils::parse_env_bool(&v);
        }
    }

    pub(super) fn as_string(key: &str, value: &Value) -> Result<String, ConfigError> {
        value
            .as_str()
            .map(ToString::to_string)
            .ok_or_else(|| mismatch(key, "expected a string"))
    }

    pub(super) fn as_u64(key: &str, value: &Value) -> Result<u64, ConfigError> {
        value
            .as_u64()
            .ok_or_else(|| mismatch(key, "expected a positive integer (u64)"))
    }

    pub(super) fn as_u32(key: &str, value: &Value) -> Result<u32, ConfigError> {
        value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| mismatch(key, "expected a positive integer (u32)"))
    }

    pub(super) fn as_f64(key: &str, value: &Value) -> Result<f64, ConfigError> {
        value
            .as_f64()
            .ok_or_else(|| mismatch(key, "expected a number"))
    }

    /// A number accepted only where `in_range` holds; `why` names the env
    /// var and the range, as Python's `BaseConfig` validator does.
    pub(super) fn ranged_f64(
        key: &str,
        value: &Value,
        in_range: fn(f64) -> bool,
        why: &str,
    ) -> Result<f64, ConfigError> {
        let n = as_f64(key, value)?;
        if in_range(n) {
            Ok(n)
        } else {
            Err(mismatch(key, &format!("{why}, got {n}")))
        }
    }

    /// [`ranged_f64`] from env: a value that does not parse, or is out of
    /// range, is ignored with a warning and leaves the field untouched.
    pub(super) fn overlay_ranged_f64(
        field: &mut f64,
        env: &dyn EnvSource,
        names: &[&str],
        in_range: fn(f64) -> bool,
        why: &str,
    ) {
        let Some(raw) = first_set(env, names) else {
            return;
        };
        match raw.trim().parse::<f64>() {
            Ok(n) if in_range(n) => *field = n,
            _ => tracing::warn!(value = raw, "{why}; ignored"),
        }
    }

    pub(super) fn as_bool(key: &str, value: &Value) -> Result<bool, ConfigError> {
        value
            .as_bool()
            .ok_or_else(|| mismatch(key, "expected a boolean"))
    }
}

/// One row per plain setting:
/// `row!(field: kind [secret], env ["PRIMARY", "ALIAS"…] [aliases ["key"…]])`.
/// `kind` picks the parse rules: `str`, `u32`, `u64`, `bool`,
/// `opt_u32` (JSON `null` clears it) and `opt_f64` (likewise).
macro_rules! row {
    (@overlay str, $f:ident) => {
        |s, env| kind::overlay_str(&mut s.$f, env, ROW_ENV)
    };
    (@overlay bool, $f:ident) => {
        |s, env| kind::overlay_bool(&mut s.$f, env, ROW_ENV)
    };
    (@overlay opt_u32, $f:ident) => {
        |s, env| kind::overlay_opt_parsed::<u32>(&mut s.$f, env, ROW_ENV)
    };
    (@overlay opt_f64, $f:ident) => {
        |s, env| kind::overlay_opt_parsed::<f64>(&mut s.$f, env, ROW_ENV)
    };
    (@overlay $int:ident, $f:ident) => {
        |s, env| kind::overlay_parsed::<$int>(&mut s.$f, env, ROW_ENV)
    };
    (@set str, $f:ident) => {
        |s, key, v| {
            s.$f = kind::as_string(key, &v)?;
            Ok(())
        }
    };
    (@set u32, $f:ident) => {
        |s, key, v| {
            s.$f = kind::as_u32(key, &v)?;
            Ok(())
        }
    };
    (@set u64, $f:ident) => {
        |s, key, v| {
            s.$f = kind::as_u64(key, &v)?;
            Ok(())
        }
    };
    (@set bool, $f:ident) => {
        |s, key, v| {
            s.$f = kind::as_bool(key, &v)?;
            Ok(())
        }
    };
    (@set opt_u32, $f:ident) => {
        |s, key, v| {
            s.$f = if v.is_null() {
                None
            } else {
                Some(kind::as_u32(key, &v)?)
            };
            Ok(())
        }
    };
    (@set opt_f64, $f:ident) => {
        |s, key, v| {
            s.$f = if v.is_null() {
                None
            } else {
                Some(kind::as_f64(key, &v)?)
            };
            Ok(())
        }
    };
    ($f:ident: $kind:ident $($secret:ident)?, env [$($env:literal),*] $(aliases [$($alias:literal),*])?) => {{
        const ROW_ENV: &[&str] = &[$($env),*];
        KeySpec {
            key: stringify!($f),
            key_aliases: &[$($($alias),*)?],
            env: ROW_ENV,
            secret: row!(@secret $($secret)?),
            persisted: true,
            overlay: row!(@overlay $kind, $f),
            set: row!(@set $kind, $f),
            get: |s| serde_json::to_value(&s.$f).unwrap_or(Value::Null),
            reset: |s, d| s.$f.clone_from(&d.$f),
        }
    }};
    (@secret) => {
        false
    };
    (@secret secret) => {
        true
    };
}

/// A number setting accepted only in a range:
/// `ranged_f64!(field, env ["VAR"], "(0, 1]", |v| …)`. Out of range is an
/// error from the setter and ignored with a warning from env.
macro_rules! ranged_f64 {
    ($f:ident, env [$env:literal], $range:literal, $in_range:expr) => {{
        const ROW_ENV: &[&str] = &[$env];
        const WHY: &str = concat!($env, " must be in ", $range);
        KeySpec {
            key: stringify!($f),
            key_aliases: &[],
            env: ROW_ENV,
            secret: false,
            persisted: true,
            overlay: |s, env| kind::overlay_ranged_f64(&mut s.$f, env, ROW_ENV, $in_range, WHY),
            set: |s, key, v| {
                s.$f = kind::ranged_f64(key, &v, $in_range, WHY)?;
                Ok(())
            },
            get: |s| serde_json::to_value(s.$f).unwrap_or(Value::Null),
            reset: |s, d| s.$f = d.$f,
        }
    }};
}

use kind::{as_bool, as_string};

/// The setting key of backend access control.
pub(super) const ACCESS_CONTROL_KEY: &str = "enable_access_control";
/// Its env var, the Python SDK's name.
const ACCESS_CONTROL_ENV: &[&str] = &["ENABLE_BACKEND_ACCESS_CONTROL"];

/// The canonical `monitoring_tool`: `none` (also for an empty value), or why
/// the value is not supported. Python's `Observer` names `llmlite` and
/// `langsmith` too, but its `get_observe` rejects every tool but `none`;
/// tracing goes through OpenTelemetry instead (`COGNEE_TRACING_ENABLED`,
/// `OTEL_*`).
fn monitoring_tool(value: &str) -> Result<String, String> {
    let tool = value.trim().to_ascii_lowercase();
    if tool.is_empty() || tool == "none" {
        Ok("none".to_string())
    } else {
        Err(format!(
            "unsupported monitoring tool '{tool}': only `none` is supported; trace \
             through OpenTelemetry (COGNEE_TRACING_ENABLED, OTEL_EXPORTER_OTLP_ENDPOINT)"
        ))
    }
}

/// The `session_search_mode` a value names (exactly `sequential` or
/// `concurrent`, like Python's `Literal`), `None` for anything else.
fn session_search_mode(value: &str) -> Option<cognee_search::SessionSearchMode> {
    match value {
        "sequential" => Some(cognee_search::SessionSearchMode::Sequential),
        "concurrent" => Some(cognee_search::SessionSearchMode::Concurrent),
        _ => None,
    }
}

/// The registry. Field order follows `Settings`.
static KEYS: &[KeySpec] = &[
    // -- System paths, users & datasets -------------------------------------
    row!(default_user_id: str, env ["COGNEE_DEFAULT_USER_ID"]),
    row!(default_dataset_name: str, env ["COGNEE_DEFAULT_DATASET_NAME"]),
    row!(system_root_directory: str, env ["COGNEE_SYSTEM_ROOT_DIRECTORY"]),
    row!(data_root_directory: str, env ["COGNEE_DATA_ROOT_DIRECTORY"]),
    row!(cache_root_directory: str, env ["CACHE_ROOT_DIRECTORY"]),
    row!(logs_root_directory: str, env ["COGNEE_LOGS_DIR"]),
    KeySpec {
        key: "monitoring_tool",
        key_aliases: &[],
        env: &["MONITORING_TOOL"],
        secret: false,
        persisted: true,
        // Python's `get_observe` supports only `none` and raises
        // `UnsupportedObserverError` for any other tool. Setting one fails the
        // same way; from env, an unsupported value is ignored with a warning,
        // as a value that does not parse is for every other key.
        overlay: |s, env| {
            if let Some(v) = first_set(env, &["MONITORING_TOOL"]) {
                match monitoring_tool(&v) {
                    Ok(tool) => s.monitoring_tool = tool,
                    Err(reason) => tracing::warn!(value = v, "MONITORING_TOOL: {reason}; ignored"),
                }
            }
        },
        set: |s, key, v| {
            s.monitoring_tool =
                monitoring_tool(&as_string(key, &v)?).map_err(|r| mismatch(key, &r))?;
            Ok(())
        },
        get: |s| Value::String(s.monitoring_tool.clone()),
        reset: |s, d| s.monitoring_tool = d.monitoring_tool.clone(),
    },
    // -- Cognify models -----------------------------------------------------
    row!(classification_model: str, env []),
    row!(summarization_model: str, env []),
    row!(graph_model: str, env []),
    KeySpec {
        key: "summarization_schema",
        key_aliases: &[],
        env: &[],
        secret: false,
        persisted: false,
        overlay: |_, _| {},
        // `null` clears it; anything else must pass the cognify schema check.
        set: |s, key, v| {
            if v.is_null() {
                s.summarization_schema = None;
                return Ok(());
            }
            cognee_cognify::config::validate_summary_schema(&v)
                .map_err(|e| mismatch(key, &e.to_string()))?;
            s.summarization_schema = Some(v);
            Ok(())
        },
        get: |s| s.summarization_schema.clone().unwrap_or(Value::Null),
        reset: |s, d| s.summarization_schema = d.summarization_schema.clone(),
    },
    // -- LLM ----------------------------------------------------------------
    row!(llm_max_parallel_requests: u32, env ["LLM_MAX_PARALLEL_REQUESTS"]),
    // Python's `LLMConfig.graph_prompt_path` (a `BaseSettings` field, so
    // `GRAPH_PROMPT_PATH` binds it there too).
    row!(graph_prompt_path: str, env ["GRAPH_PROMPT_PATH"]),
    // -- Chunking -----------------------------------------------------------
    row!(chunk_strategy: str, env []),
    row!(chunk_engine: str, env []),
    // Rust extension, no Python counterpart. `null` restores auto-sizing.
    row!(chunk_size: opt_u32, env ["COGNEE_CHUNK_SIZE", "CHUNK_SIZE"]),
    row!(chunk_overlap: u32, env ["COGNEE_CHUNK_OVERLAP", "CHUNK_OVERLAP"]),
    // -- Ingestion ----------------------------------------------------------
    // Rust-only hardening (SDK-2007), no Python counterpart. Must be positive:
    // 0 is an error from the setter and ignored from env, like a value that
    // does not parse.
    KeySpec {
        key: MAX_EXTRACTED_BYTES_KEY,
        key_aliases: &[],
        env: MAX_EXTRACTED_BYTES_ENV,
        secret: false,
        persisted: true,
        overlay: |s, env| {
            if let Some(n) = first_set(env, MAX_EXTRACTED_BYTES_ENV)
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|n| *n > 0)
            {
                s.max_extracted_bytes = n;
            }
        },
        set: |s, key, v| {
            let n = kind::as_u64(key, &v)?;
            if n == 0 {
                return Err(mismatch(key, "expected a positive byte count"));
            }
            s.max_extracted_bytes = n;
            Ok(())
        },
        get: |s| Value::from(s.max_extracted_bytes),
        reset: |s, d| s.max_extracted_bytes = d.max_extracted_bytes,
    },
    // -- Relational database ------------------------------------------------
    KeySpec {
        key: "db_sslmode",
        key_aliases: &[],
        env: &["DB_SSLMODE", "DATABASE_CONNECT_ARGS"],
        secret: false,
        persisted: true,
        // The explicit libpq `DB_SSLMODE` wins; otherwise the mode is derived
        // from the `ssl` key of the Python chart's `DATABASE_CONNECT_ARGS`.
        overlay: |s, env| {
            if let Some(v) = first_set(env, &["DB_SSLMODE"]) {
                s.db_sslmode = v;
            } else if let Some(mode) = first_set(env, &["DATABASE_CONNECT_ARGS"])
                .and_then(|v| sslmode_from_connect_args(&v))
            {
                s.db_sslmode = mode;
            }
        },
        set: |s, key, v| {
            s.db_sslmode = as_string(key, &v)?;
            Ok(())
        },
        get: |s| Value::String(s.db_sslmode.clone()),
        reset: |s, d| s.db_sslmode = d.db_sslmode.clone(),
    },
    row!(default_system_prompt_path: str, env []),
    // -- Session / cache ----------------------------------------------------
    // `cache_backend`, `session_ttl_seconds` and `enable_caching` are aliases
    // of the `session` section's `store`, `ttl_seconds` and `caching`.
    row!(auto_feedback: bool, env ["AUTO_FEEDBACK"]),
    KeySpec {
        key: "session_search_mode",
        key_aliases: &[],
        env: &["SESSION_SEARCH_MODE"],
        secret: false,
        persisted: true,
        overlay: |s, env| {
            s.invalid_env
                .retain(|(key, _)| *key != "session_search_mode");
            if let Some(value) = first_set(env, &["SESSION_SEARCH_MODE"]) {
                match session_search_mode(&value) {
                    Some(mode) => s.session_search_mode = mode,
                    // Python validates the setting as a `Literal`, so an invalid
                    // value is an error; `check_supported` reports it.
                    None => s.invalid_env.push(("session_search_mode", value)),
                }
            }
        },
        set: |s, key, value| {
            s.session_search_mode = session_search_mode(&as_string(key, &value)?)
                .ok_or_else(|| mismatch(key, "expected sequential or concurrent"))?;
            s.invalid_env
                .retain(|(key, _)| *key != "session_search_mode");
            Ok(())
        },
        get: |s| serde_json::to_value(s.session_search_mode).unwrap_or(Value::Null),
        reset: |s, d| {
            s.session_search_mode = d.session_search_mode;
            s.invalid_env
                .retain(|(key, _)| *key != "session_search_mode");
        },
    },
    // -- Feedback & personalization (Python's `BaseConfig`) -------------------
    ranged_f64!(
        default_feedback_influence,
        env["DEFAULT_FEEDBACK_INFLUENCE"],
        "[0, 1]",
        |v| (0.0..=1.0).contains(&v)
    ),
    ranged_f64!(preference_alpha, env["PREFERENCE_ALPHA"], "(0, 1]", |v| v
        > 0.0
        && v <= 1.0),
    ranged_f64!(preference_beta, env["PREFERENCE_BETA"], "[0, 1)", |v| (0.0
        ..1.0)
        .contains(&v)),
    row!(personalization_enabled: bool, env ["PERSONALIZATION_ENABLED"]),
    ranged_f64!(
        personalization_influence,
        env["PERSONALIZATION_INFLUENCE"],
        "[0, 1]",
        |v| (0.0..=1.0).contains(&v)
    ),
    // -- Authentication / ACL -----------------------------------------------
    row!(default_user_email: str, env ["DEFAULT_USER_EMAIL"]),
    row!(default_user_password: str secret, env ["DEFAULT_USER_PASSWORD"]),
    // Per-dataset storage: every dataset gets its own graph and vector
    // database (`docs/design/per-dataset-storage.md`). The Python SDK's name.
    KeySpec {
        key: ACCESS_CONTROL_KEY,
        key_aliases: &[],
        env: ACCESS_CONTROL_ENV,
        secret: false,
        persisted: true,
        overlay: |s, env| {
            kind::overlay_bool(&mut s.enable_access_control, env, ACCESS_CONTROL_ENV);
        },
        set: |s, key, v| {
            s.enable_access_control = as_bool(key, &v)?;
            Ok(())
        },
        get: |s| Value::Bool(s.enable_access_control),
        reset: |s, d| s.enable_access_control = d.enable_access_control,
    },
    // -- Search history -----------------------------------------------------
    row!(log_search_history: bool, env ["COGNEE_LOG_SEARCH_HISTORY"]),
    // -- Outbound requests & local paths --------------------------------------
    row!(allow_http_requests: str, env ["ALLOW_HTTP_REQUESTS"] aliases ["code_graph.allow_http_requests"]),
    row!(allowed_local_file_roots: str, env ["COGNEE_ALLOWED_LOCAL_FILE_ROOTS"]),
    // -- Logging ------------------------------------------------------------
    row!(log_level: str, env ["LOG_LEVEL"]),
    // -- Observability ------------------------------------------------------
    row!(cognee_tracing_enabled: bool, env ["COGNEE_TRACING_ENABLED"]),
    row!(otel_service_name: str, env ["OTEL_SERVICE_NAME"]),
    row!(otel_exporter_otlp_endpoint: str, env ["OTEL_EXPORTER_OTLP_ENDPOINT"]),
    row!(otel_exporter_otlp_headers: str secret, env ["OTEL_EXPORTER_OTLP_HEADERS"]),
    row!(otel_exporter_otlp_protocol: str, env ["OTEL_EXPORTER_OTLP_PROTOCOL"]),
    row!(otel_span_processor: str, env ["OTEL_SPAN_PROCESSOR"]),
    row!(otel_traces_sampler: str, env ["OTEL_TRACES_SAMPLER"]),
    row!(otel_traces_sampler_arg: str, env ["OTEL_TRACES_SAMPLER_ARG"]),
    row!(otel_deployment_environment: str, env ["ENV"]),
    // -- Feature flags ------------------------------------------------------
    row!(enable_last_accessed: bool, env ["ENABLE_LAST_ACCESSED"]),
    row!(strict_config: bool, env ["COGNEE_STRICT_CONFIG"]),
    row!(skip_preflight: bool, env ["COGNEE_SKIP_PREFLIGHT"]),
    row!(skip_connection_test: bool, env ["COGNEE_SKIP_CONNECTION_TEST"]),
];

/// The `Settings` key of the per-document extraction budget; the field is
/// `Settings::max_extracted_bytes`, serialized under this name.
const MAX_EXTRACTED_BYTES_KEY: &str = "ingestion.max_extracted_bytes";
const MAX_EXTRACTED_BYTES_ENV: &[&str] = &["COGNEE_MAX_EXTRACTED_BYTES"];

/// [`builtin_schema`], once something has built it. `Settings`' `Debug` reads
/// it with `get()`, so formatting never builds the component registry.
static BUILTIN_SCHEMA: OnceLock<ConfigSchema> = OnceLock::new();

/// The configuration schema of a default build: the `Settings` keys and env
/// vars reserved, plus the sections of every factory
/// `ComponentRegistry::with_builtins()` registers for the enabled features.
///
/// A custom registry adds its sections to a [`ConfigManager`](super::ConfigManager)
/// with [`ConfigManager::extend_schema`](super::ConfigManager::extend_schema)
/// (which `ComponentManager::with_registry` does).
pub fn builtin_schema() -> &'static ConfigSchema {
    BUILTIN_SCHEMA.get_or_init(|| {
        let mut schema = core_schema();
        let builtins = cognee_components::ComponentRegistry::with_builtins()
            .config_schema()
            .expect("built-in config sections do not collide (pinned by builtin_schema_has_no_collisions)");
        schema
            .merge(&builtins)
            .expect("built-in config sections do not claim Settings keys (pinned by builtin_schema_has_no_collisions)");
        schema
    })
}

/// The built-in schema plus the sections of `extra` (a custom registry's
/// `config_schema()`): what a process using that registry must load env with.
pub fn schema_with(extra: &ConfigSchema) -> Result<ConfigSchema, cognee_config_core::SchemaError> {
    let mut schema = builtin_schema().clone();
    schema.merge(extra)?;
    Ok(schema)
}

/// An empty schema with every `Settings` key, key alias and primary env var
/// reserved, so no section can claim them.
pub(super) fn core_schema() -> ConfigSchema {
    let mut schema = ConfigSchema::new();
    schema
        .reserve(
            "Settings",
            KEYS.iter()
                .flat_map(|spec| std::iter::once(spec.key).chain(spec.key_aliases.iter().copied())),
            // Primary env vars only, the same rule sections follow: a fallback
            // (`LLM_API_KEY` behind `embedding_api_key`) may be another
            // owner's primary.
            KEYS.iter().filter_map(|spec| spec.env.first().copied()),
        )
        .expect("Settings keys are unique (pinned by env_vars_and_keys_are_unique)");
    schema
}

impl Settings {
    /// Set the setting `key` (a `Settings` key, a built-in section key, or an
    /// alias of either) from a JSON value, with the same parse rules as
    /// [`ConfigManager::set`](super::ConfigManager::set).
    ///
    /// This is the plain assignment: unlike
    /// [`ConfigManager::set_system_root_directory`](super::ConfigManager::set_system_root_directory)
    /// it does not move the paths derived from the system root. An unknown key
    /// is a warning, or [`ConfigError::UnknownKey`] when `strict_config` is on.
    pub fn set_key(&mut self, key: &str, value: Value) -> Result<(), ConfigError> {
        if let Some(spec) = key_spec(key) {
            (spec.set)(self, key, value)?;
            // A section entry of the same name (an alias that used to be a
            // section key, e.g. `code_graph.allow_http_requests`) would
            // otherwise be applied over this value on the next load.
            self.sections.remove(key);
            return Ok(());
        }
        let schema = builtin_schema();
        if schema.key_def(key).is_some() {
            schema.set(&mut self.sections, key, &value)?;
            return Ok(());
        }
        cognee_config_core::unknown_key(key, self.strict_config).map_err(ConfigError::from)
    }

    /// Fail if a setting holds a value cognee-rust rejects. Today that is an
    /// invalid `SESSION_SEARCH_MODE` from the environment (the overlay cannot
    /// return an error; see `Settings::invalid_env`). `enable_access_control = true`
    /// (`ENABLE_BACKEND_ACCESS_CONTROL`), the earlier unsupported value, turns
    /// on per-dataset storage now (`docs/design/per-dataset-storage.md`).
    /// [`ConfigManager::check_supported`](super::ConfigManager::check_supported)
    /// runs before every component build.
    pub fn check_supported(&self, _application_access_control: bool) -> Result<(), ConfigError> {
        match self.invalid_env.first() {
            Some((key, value)) => Err(mismatch(
                key,
                &format!("'{value}' is not a valid value (expected sequential or concurrent)"),
            )),
            None => Ok(()),
        }
    }

    /// The current value of setting `key` (or an alias) as JSON, unmasked.
    /// `None` for an unknown key.
    pub fn get_key(&self, key: &str) -> Option<Value> {
        match key_spec(key) {
            Some(spec) => Some((spec.get)(self)),
            None => builtin_schema().get(&self.sections, key),
        }
    }

    /// Restore setting `key` (or an alias) to its default, or remove a stale
    /// section entry that no component owns. Any other unknown key is a
    /// warning, or [`ConfigError::UnknownKey`] when `strict_config` is on.
    pub fn reset_key(&mut self, key: &str) -> Result<(), ConfigError> {
        if let Some(spec) = key_spec(key) {
            (spec.reset)(self, &Settings::default());
            // Also a stale section entry of the same name (see `set_key`), so
            // `config unset` repairs a file that holds one.
            self.sections.remove(key);
            return Ok(());
        }
        if builtin_schema().remove(&mut self.sections, key).is_some() {
            return Ok(());
        }
        // A stale entry no component owns (e.g. written by a build with more
        // features): removing it is how a config is repaired, so it is allowed
        // even in strict mode.
        if self.sections.remove(key).is_some() {
            return Ok(());
        }
        cognee_config_core::unknown_key(key, self.strict_config).map_err(ConfigError::from)
    }

    /// Overlay the variables of `env` on top of `self`: the `Settings` keys
    /// and every built-in section.
    ///
    /// Same rules as [`Settings::overlay_from_env`] (only set, non-empty
    /// variables change a value), but reading from `env` instead of the
    /// process environment, and without loading `.env`.
    pub fn overlay_from(&mut self, env: &dyn EnvSource) {
        self.overlay_from_with_schema(env, builtin_schema());
    }

    /// [`Settings::overlay_from`] for a build whose component registry adds
    /// sections of its own: `schema` must include the built-in sections too
    /// (see [`schema_with`]).
    ///
    /// The section values the environment set are also kept as the settings'
    /// [`env_layer`](Settings::env_layer), replacing any earlier one.
    pub fn overlay_from_with_schema(&mut self, env: &dyn EnvSource, schema: &ConfigSchema) {
        for spec in KEYS {
            (spec.overlay)(self, env);
        }
        // `overlay_env` only inserts what the environment sets, so reading it
        // into an empty map first and merging that is the same overlay, with
        // the env-sourced values kept on the side.
        let mut from_env = cognee_config_core::ConfigValues::new();
        schema.overlay_env(&mut from_env, env);
        self.sections.extend(
            from_env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        self.env_layer = super::EnvLayer::new(from_env);
    }
}

/// One value of [`Settings`]' `Debug` output, as compact JSON: a secret by
/// [`mask_secret`](cognee_config_core::mask_secret) (the marker when set,
/// itself when `null` or `""`), any other value with embedded credentials
/// masked by [`redact_credentials`](cognee_config_core::redact_credentials).
struct ShownValue<'a> {
    value: &'a Value,
    secret: bool,
}

impl std::fmt::Debug for ShownValue<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.secret && cognee_config_core::secret_is_set(self.value) {
            return f.write_str(cognee_config_core::REDACTED);
        }
        let json = self.value.to_string();
        f.write_str(&cognee_config_core::redact_credentials(&json))
    }
}

/// The `sections` map of [`Settings`]' `Debug` output, secrets masked.
struct ShownSections<'a>(&'a cognee_config_core::ConfigValues);

impl std::fmt::Debug for ShownSections<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Only an already built schema: building it here would construct the
        // component registry inside a formatter.
        let schema = BUILTIN_SCHEMA.get();
        let mut map = f.debug_map();
        for (key, value) in self.0 {
            // A key of a built-in section (or an alias of one) is masked by its
            // `secret` flag. A key no built-in section owns (a custom
            // registry's, a stale one, or any key before the built-in schema
            // exists) may be a credential: a string is masked unless empty.
            let secret = match schema.and_then(|schema| schema.key_def(key)) {
                Some(def) => def.secret,
                None => value.is_string(),
            };
            map.entry(&key, &ShownValue { value, secret });
        }
        map.finish()
    }
}

/// Never prints a credential, and has no side effects: every setting is shown
/// as JSON; a setting marked `secret` (a registry row, or a built-in section
/// key) shows as [`REDACTED`](cognee_config_core::REDACTED) when set and as its
/// `null` / `""` otherwise; any other value has embedded credentials (a URL
/// password, `password=…`) masked. A `sections` entry no built-in section owns
/// is masked when it is a non-empty string, since only the registry that owns
/// it knows whether it is a secret.
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = f.debug_struct("Settings");
        for spec in KEYS {
            let value = (spec.get)(self);
            out.field(
                spec.key,
                &ShownValue {
                    value: &value,
                    secret: spec.secret,
                },
            );
        }
        out.field("sections", &ShownSections(&self.sections));
        out.finish()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    /// Every serialized `Settings` field, plus the `#[serde(skip)]` one,
    /// has exactly one row, and no row names a field that does not exist.
    #[test]
    fn every_settings_field_has_exactly_one_row() {
        let mut fields: Vec<String> = serde_json::to_value(Settings::default())
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        fields.push("summarization_schema".to_string());
        fields.sort();

        let mut rows: Vec<String> = KEYS.iter().map(|s| s.key.to_string()).collect();
        rows.sort();
        let mut deduped = rows.clone();
        deduped.dedup();
        assert_eq!(rows, deduped, "a key has two rows");
        assert_eq!(rows, fields, "registry rows and Settings fields differ");
    }

    /// An env overlay keeps what the environment set as the env layer: the
    /// same values it wrote into `sections`, none of the defaults, nothing
    /// set later in code, and `Debug` never prints them.
    #[test]
    fn an_env_overlay_keeps_its_section_values_as_the_env_layer() {
        let mut settings = Settings::default();
        assert!(settings.env_layer.values().is_empty());
        settings.overlay_from(
            &crate::config::MapEnv::new()
                .with("LLM_API_KEY", "sk-env-layer")
                .with("LLM_MODEL", "env-model"),
        );
        let layer = settings.env_layer.values();
        assert_eq!(layer["llm.api_key"], serde_json::json!("sk-env-layer"));
        assert_eq!(settings.sections["llm.model"], layer["llm.model"]);
        assert!(!layer.contains_key("llm.provider"), "no defaults");
        assert!(!format!("{settings:?}").contains("sk-env-layer"));
        assert!(!format!("{:?}", settings.env_layer).contains("sk-env-layer"));

        let config = crate::config::ConfigManager::new(settings);
        config.set_llm_model("set-in-code");
        let after = config.read().clone();
        assert_eq!(
            after.env_layer.values()["llm.model"],
            serde_json::json!("env-model")
        );
    }

    /// No env var and no setting key binds two rows.
    #[test]
    fn env_vars_and_keys_are_unique() {
        let mut names: Vec<&str> = KEYS
            .iter()
            .flat_map(|s| std::iter::once(s.key).chain(s.key_aliases.iter().copied()))
            .collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "a setting key or key alias is reused");

        // An env var may serve as a *fallback* for another row
        // (`LLM_API_KEY` backs `embedding_api_key`), but may be the primary
        // variable of only one row.
        let mut primaries: Vec<&str> = KEYS.iter().filter_map(|s| s.env.first().copied()).collect();
        let total = primaries.len();
        primaries.sort_unstable();
        primaries.dedup();
        assert_eq!(
            primaries.len(),
            total,
            "an env var is the primary of two rows"
        );
    }

    /// The built-in sections neither collide with each other nor claim a
    /// `Settings` key or env var.
    #[test]
    fn builtin_schema_has_no_collisions() {
        let mut schema = core_schema();
        let builtins = cognee_components::ComponentRegistry::with_builtins()
            .config_schema()
            .unwrap();
        schema.merge(&builtins).unwrap();
    }

    fn env_settings(raw: &str) -> Settings {
        let mut s = Settings::default();
        s.overlay_from(&crate::config::MapEnv::new().with("ENABLE_BACKEND_ACCESS_CONTROL", raw));
        s
    }

    /// `ENABLE_BACKEND_ACCESS_CONTROL` is an ordinary boolean: per-dataset
    /// storage, accepted from env, `set`, `set_key`, `apply_patch` and a loaded
    /// config, with or without an application-provided ACL.
    #[test]
    fn access_control_is_an_ordinary_boolean() {
        use crate::config::ConfigManager;
        for raw in ["true", "1", "yes", "ON"] {
            let s = env_settings(raw);
            assert!(s.enable_access_control, "{raw:?}");
            ConfigManager::new(s).check_strict().unwrap();
        }
        for raw in ["false", "0", "no", ""] {
            assert!(!env_settings(raw).enable_access_control, "{raw:?}");
        }

        let cm = ConfigManager::new(Settings::default());
        cm.set("enable_access_control", Value::Bool(true)).unwrap();
        assert_eq!(cm.get("enable_access_control"), Some(Value::Bool(true)));
        cm.set("enable_access_control", Value::Bool(false)).unwrap();
        let patch = serde_json::json!({ "enable_access_control": true });
        cm.apply_patch(patch.as_object().unwrap()).unwrap();
        assert!(cm.read().enable_access_control);
        cm.check_strict().unwrap();
        assert!(matches!(
            cm.set("enable_access_control", Value::from("yes")),
            Err(ConfigError::TypeMismatch { reason, .. }) if reason == "expected a boolean"
        ));

        let mut s = Settings::default();
        s.set_key("enable_access_control", Value::Bool(true))
            .unwrap();
        assert!(s.enable_access_control);
        let s: Settings =
            serde_json::from_value(serde_json::json!({ "enable_access_control": true })).unwrap();
        ConfigManager::new(s).check_strict().unwrap();
    }

    /// `apply_patch` is atomic: a failing key leaves every other key of the
    /// patch unapplied and the version unchanged.
    #[test]
    fn apply_patch_is_atomic() {
        use crate::config::ConfigManager;
        let cm = ConfigManager::new(Settings::default());
        let before = cm.read().chunk_overlap;
        let patch = serde_json::json!({
            "chunk_overlap": before + 7,
            "llm.model": "patched-model",
            "custom.unknown": 1,
            "enable_access_control": "yes",
        });
        assert!(matches!(
            cm.apply_patch(patch.as_object().unwrap()),
            Err(ConfigError::TypeMismatch { .. })
        ));
        assert_eq!(cm.version(), 0);
        assert_eq!(cm.read().chunk_overlap, before);
        assert_ne!(cm.read().llm().model, "patched-model");
        assert!(!cm.read().sections.contains_key("custom.unknown"));

        let patch = serde_json::json!({ "chunk_overlap": before + 7, "llm.model": "m" });
        cm.apply_patch(patch.as_object().unwrap()).unwrap();
        assert_eq!(cm.version(), 1, "one bump per patch");
        assert_eq!(cm.read().chunk_overlap, before + 7);
        assert_eq!(cm.read().llm().model, "m");
    }

    /// `{:?}` of `Settings` never prints a credential: a secret row, a
    /// built-in section secret (canonical or alias), or a string under a key
    /// no built-in section owns.
    #[test]
    fn settings_debug_redacts_secrets() {
        let mut s = Settings {
            default_user_password: "pw-row-secret".to_string(),
            otel_exporter_otlp_headers: "authorization=hdr-row-secret".to_string(),
            ..Settings::default()
        };
        s.sections
            .insert("llm.api_key".into(), Value::from("sk-section-secret"));
        s.sections
            .insert("embedding_api_key".into(), Value::from("sk-alias-secret"));
        s.sections
            .insert("custom.api_key".into(), Value::from("sk-unknown-secret"));
        s.sections
            .insert("custom.enabled".into(), Value::Bool(true));
        s.sections
            .insert("llm.model".into(), Value::from("gpt-4o-mini"));
        // Not secrets, but they embed one.
        s.sections.insert(
            "relational.url".into(),
            Value::from("postgres://cognee:url-pw-secret@db:5432/cognee"),
        );
        s.sections.insert(
            "graph.url".into(),
            Value::from("host=db user=cognee password=dsn-pw-secret dbname=g"),
        );
        // Only an already built schema is consulted by `Debug`.
        let _ = builtin_schema();

        for out in [format!("{s:?}"), format!("{s:#?}")] {
            for secret in [
                "pw-row-secret",
                "hdr-row-secret",
                "sk-section-secret",
                "sk-alias-secret",
                "sk-unknown-secret",
                "url-pw-secret",
                "dsn-pw-secret",
            ] {
                assert!(!out.contains(secret), "{secret} leaked: {out}");
            }
            assert!(out.contains("gpt-4o-mini"), "non-secret shown: {out}");
            assert!(out.contains(cognee_config_core::REDACTED), "{out}");
        }
        let out = format!("{s:?}");
        assert!(out.contains("\"custom.enabled\": true"), "{out}");
        assert!(out.contains("enable_access_control: false"), "{out}");
        assert!(
            out.contains("postgres://cognee:***REDACTED***@db:5432/cognee"),
            "{out}"
        );
        // An unset (empty) string secret shows as itself, not as the marker.
        let out = format!("{:?}", Settings::default());
        assert!(out.contains("default_user_password: \"\""), "{out}");
        assert!(!out.contains(cognee_config_core::REDACTED), "{out}");
    }

    /// Every row's get/set round-trips its default value.
    #[test]
    fn every_row_round_trips_its_default() {
        let default = Settings::default();
        for spec in KEYS {
            let mut s = Settings::default();
            let value = (spec.get)(&default);
            (spec.set)(&mut s, spec.key, value.clone())
                .unwrap_or_else(|e| panic!("{}: {e}", spec.key));
            assert_eq!((spec.get)(&s), value, "{}", spec.key);
        }
    }

    // Ported from Python's
    // `cognee/tests/unit/modules/user_preferences/test_config_validation.py`:
    // the personalization knobs are range-checked when set.
    const PERSONALIZATION_KNOBS: [(&str, &str); 4] = [
        ("preference_alpha", "PREFERENCE_ALPHA"),
        ("preference_beta", "PREFERENCE_BETA"),
        ("personalization_influence", "PERSONALIZATION_INFLUENCE"),
        ("default_feedback_influence", "DEFAULT_FEEDBACK_INFLUENCE"),
    ];

    #[test]
    fn out_of_range_personalization_knob_is_rejected() {
        use crate::config::ConfigManager;
        let cases: [(&str, f64); 10] = [
            ("preference_alpha", 0.0),
            ("preference_alpha", -0.1),
            ("preference_alpha", 1.5),
            ("preference_beta", 1.0),
            ("preference_beta", -0.1),
            ("preference_beta", 1.5),
            ("personalization_influence", -0.1),
            ("personalization_influence", 1.5),
            ("default_feedback_influence", -0.1),
            ("default_feedback_influence", 1.5),
        ];
        for (key, value) in cases {
            let cm = ConfigManager::new(Settings::default());
            let before = cm.get(key);
            let err = cm.set(key, Value::from(value)).unwrap_err();
            let env = PERSONALIZATION_KNOBS
                .iter()
                .find(|(k, _)| *k == key)
                .unwrap()
                .1;
            assert!(err.to_string().contains(env), "{key}={value}: {err}");
            assert_eq!(cm.get(key), before, "{key} unchanged");

            // From env the value is ignored, keeping the default.
            let mut s = Settings::default();
            s.overlay_from(&crate::config::MapEnv::new().with(env, value.to_string()));
            assert_eq!(
                serde_json::to_value(&s).unwrap()[key],
                serde_json::to_value(Settings::default()).unwrap()[key],
                "{env}={value}"
            );
        }
    }

    #[test]
    fn personalization_knob_boundary_values_are_accepted() {
        use crate::config::ConfigManager;
        let cases: [(&str, f64); 8] = [
            ("preference_alpha", 1.0),
            ("preference_alpha", 0.01),
            ("preference_beta", 0.0),
            ("preference_beta", 0.99),
            ("personalization_influence", 0.0),
            ("personalization_influence", 1.0),
            ("default_feedback_influence", 0.0),
            ("default_feedback_influence", 1.0),
        ];
        for (key, value) in cases {
            let cm = ConfigManager::new(Settings::default());
            cm.set(key, Value::from(value)).unwrap();
            assert_eq!(cm.get(key), Some(Value::from(value)), "{key}");
        }
    }

    #[test]
    fn personalization_defaults_and_env() {
        let d = Settings::default();
        assert_eq!(d.preference_alpha, 0.3);
        assert_eq!(d.preference_beta, 0.02);
        assert_eq!(d.personalization_influence, 0.3);
        assert_eq!(d.default_feedback_influence, 0.0);
        assert!(!d.personalization_enabled);

        let mut s = Settings::default();
        s.overlay_from(
            &crate::config::MapEnv::new()
                .with("PERSONALIZATION_ENABLED", "true")
                .with("PREFERENCE_ALPHA", " 0.5 ")
                .with("PREFERENCE_BETA", "0.1")
                .with("PERSONALIZATION_INFLUENCE", "0.7")
                .with("DEFAULT_FEEDBACK_INFLUENCE", "0.2"),
        );
        assert!(s.personalization_enabled);
        assert_eq!(s.preference_alpha, 0.5);
        assert_eq!(s.preference_beta, 0.1);
        assert_eq!(s.personalization_influence, 0.7);
        assert_eq!(s.default_feedback_influence, 0.2);
    }

    /// `Settings::improve_config` resolves the `improve` section and fails on
    /// a value Python's `ImproveConfig` rejects.
    #[test]
    fn improve_config_resolves_the_improve_section() {
        let mut s = Settings::default();
        assert_eq!(
            s.improve_config().unwrap(),
            crate::api::ImproveConfig::default()
        );
        s.sections
            .insert("improve.feedback_alpha".into(), Value::from(0.5));
        s.sections.insert(
            "improve.stages_disabled".into(),
            Value::from("review_conflicts, distill_sessions"),
        );
        let config = s.improve_config().unwrap();
        assert_eq!(config.feedback_alpha, 0.5);
        assert_eq!(
            config.stages_disabled,
            ["review_conflicts", "distill_sessions"]
        );
        assert!(s.auto_improve_config().is_some());

        s.sections.insert(
            "improve.stages_disabled".into(),
            Value::from("persist_session_qa"),
        );
        assert!(s.improve_config().is_err());
        // The automatic improve is skipped instead of failing.
        assert!(s.auto_improve_config().is_none());
    }
}
