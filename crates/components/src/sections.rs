//! Config sections owned by the component kinds and the built-in adapters.
//!
//! A **kind** section holds the settings every adapter of that kind shares
//! (`llm.model`, `llm.api_key`, …); [`ComponentRegistry`](crate::ComponentRegistry)
//! registers it whenever the kind exists. An **adapter** section holds the
//! settings only one adapter reads; that adapter's factory returns it from
//! `config_sections()`, so it exists only when the factory is registered.
//!
//! Keys are namespaced (`<section>.<field>`); each keeps the Python SDK's flat
//! name as an alias (`llm_model`), and the env vars it has always had.

use cognee_config_core::{OptInBool, StrictBool, config_section};
use serde_json::{Map, Value};

use crate::context::AwsInputs;

config_section! {
    /// Settings shared by every LLM adapter. Registered by the LLM kind.
    pub struct LlmConfig in "llm" {
        /// Provider id selecting the LLM factory (`openai`, `anthropic`, `azure`,
        /// `bedrock`, `ollama`, …).
        pub provider: String = "openai".to_string() => {
            env: ["LLM_PROVIDER"], alias: ["llm_provider"], secret: false,
        },
        /// Model name, passed to the provider.
        pub model: String = "openai/gpt-5-mini".to_string() => {
            env: ["LLM_MODEL", "OPENAI_MODEL"], alias: ["llm_model"], secret: false,
        },
        /// API key.
        pub api_key: String = String::new() => {
            env: ["LLM_API_KEY", "OPENAI_TOKEN"], alias: ["llm_api_key"], secret: true,
        },
        /// Endpoint (base URL); empty uses the provider's default.
        pub endpoint: String = String::new() => {
            env: ["LLM_ENDPOINT", "OPENAI_URL"], alias: ["llm_endpoint"], secret: false,
        },
        /// API version (Azure `api-version`).
        pub api_version: String = String::new() => {
            env: ["LLM_API_VERSION"], alias: ["llm_api_version"], secret: false,
        },
        /// Reasoning-model detection: `auto`, `always` or `never`.
        pub reasoning: String = "auto".to_string() => {
            env: ["LLM_REASONING"], alias: ["llm_reasoning"], secret: false,
        },
        /// Structured-output request shape: `auto`, `tools`, `functions`, `json`
        /// or `json_schema`.
        pub structured_output_mode: String = "auto".to_string() => {
            env: ["LLM_STRUCTURED_OUTPUT_MODE"], alias: ["llm_structured_output_mode"], secret: false,
        },
        /// Sampling temperature; unset sends none (Python's `model_fields_set` gate).
        pub temperature: Option<f64> = None => {
            env: ["LLM_TEMPERATURE"], alias: ["llm_temperature"], secret: false,
        },
        /// Stream responses (Python's `llm_streaming`). Lowered into
        /// `LlmInputs::streaming`; no built-in adapter streams.
        pub streaming: bool = false => {
            env: ["LLM_STREAMING"], alias: ["llm_streaming"], secret: false,
        },
        /// Stream the plain-text answer of a concurrent session turn into a
        /// token sink (Python's `llm_answer_streaming`, deliberately not the
        /// older `llm_streaming`). Lowered into `LlmInputs::answer_streaming`;
        /// only the OpenAI-compatible adapter streams, and only for a recall
        /// that supplied a sink, so enabling it changes nothing otherwise.
        pub answer_streaming: bool = false => {
            env: ["LLM_ANSWER_STREAMING"], alias: ["llm_answer_streaming"], secret: false,
        },
        /// Completion-token ceiling sent with every request.
        pub max_completion_tokens: u32 = cognee_llm::OpenAIAdapter::DEFAULT_MAX_COMPLETION_TOKENS => {
            env: ["LLM_MAX_COMPLETION_TOKENS", "LLM_MAX_TOKENS"], alias: ["llm_max_completion_tokens"], secret: false,
        },
        /// Attempts at one structured-output call (first ask plus re-asks).
        pub max_retries: u32 = 3 => {
            env: ["LLM_MAX_RETRIES"], alias: ["llm_max_retries"], secret: false,
        },
        /// Minimum transport attempts for one HTTP request.
        pub network_retries: u32 = 2 => {
            env: ["LLM_NETWORK_RETRIES"], alias: ["llm_network_retries"], secret: false,
        },
        /// Minimum seconds a transient failure is retried for.
        pub min_retry_seconds: u32 = 240 => {
            env: ["LLM_MIN_RETRY_SECONDS"], alias: ["llm_min_retry_seconds"], secret: false,
        },
        /// Per-HTTP-request timeout in seconds.
        pub request_timeout_seconds: u32 = default_secs(cognee_llm::OpenAIAdapter::DEFAULT_REQUEST_TIMEOUT) => {
            env: ["LLM_REQUEST_TIMEOUT_SECONDS"], alias: ["llm_request_timeout_seconds"], secret: false,
        },
        /// TCP connect timeout in seconds.
        pub connect_timeout_seconds: u32 = default_secs(cognee_llm::OpenAIAdapter::DEFAULT_CONNECT_TIMEOUT) => {
            env: ["LLM_CONNECT_TIMEOUT_SECONDS"], alias: ["llm_connect_timeout_seconds"], secret: false,
        },
        /// Wall-clock ceiling on one structured-output call in seconds; 0 disables.
        pub request_deadline_seconds: u32 = default_secs(cognee_llm::OpenAIAdapter::DEFAULT_REQUEST_DEADLINE) => {
            env: ["LLM_REQUEST_DEADLINE_SECONDS"], alias: ["llm_request_deadline_seconds"], secret: false,
        },
        /// Extra parameters merged into every request (Python `llm_args`).
        pub args: Map<String, Value> = Map::new() => {
            env: ["LLM_ARGS"], alias: ["llm_args"], secret: false,
        },
        /// Pace dispatch at `rate_limit_requests` per `rate_limit_interval`.
        pub rate_limit_enabled: bool = false => {
            env: ["LLM_RATE_LIMIT_ENABLED"], alias: ["llm_rate_limit_enabled"], secret: false,
        },
        /// Requests per pacing interval.
        pub rate_limit_requests: u32 = 60 => {
            env: ["LLM_RATE_LIMIT_REQUESTS"], alias: ["llm_rate_limit_requests"], secret: false,
        },
        /// Pacing interval in seconds.
        pub rate_limit_interval: u32 = 60 => {
            env: ["LLM_RATE_LIMIT_INTERVAL"], alias: ["llm_rate_limit_interval"], secret: false,
        },
        /// Let provider overload switch pacing on by itself for a cooldown.
        pub auto_rate_limit: bool = true => {
            env: ["AUTO_RATE_LIMIT"], alias: ["auto_rate_limit"], secret: false,
        },
        /// Use the record/replay mock LLM instead of the provider.
        pub mock: bool = false => {
            env: ["MOCK_LLM"], alias: ["llm_mock"], secret: false,
        },
        /// Cassette replayed by the mock LLM.
        pub cassette: String = String::new() => {
            env: ["MOCK_LLM_CASSETTE"], alias: ["llm_cassette"], secret: false,
        },
        /// Record real responses to this cassette path.
        pub record_path: String = String::new() => {
            env: ["COGNEE_RECORD_LLM"], alias: ["llm_record_path"], secret: false,
        },
        /// Dump every request and response body to stderr.
        pub debug_requests: bool = false => {
            env: ["COGNEE_DEBUG_LLM_REQUEST"], alias: [], secret: false,
        },
        /// Fallback model (not used yet; see SDK-1070).
        pub fallback_model: String = String::new() => {
            env: [], alias: ["llm_fallback_model"], secret: false,
        },
        /// Fallback provider (not used yet; see SDK-1070).
        pub fallback_provider: String = String::new() => {
            env: [], alias: ["llm_fallback_provider"], secret: false,
        },
        /// Fallback endpoint (not used yet; see SDK-1070).
        pub fallback_endpoint: String = String::new() => {
            env: [], alias: ["llm_fallback_endpoint"], secret: false,
        },
        /// Fallback API key (not used yet; see SDK-1070).
        pub fallback_api_key: String = String::new() => {
            env: [], alias: ["llm_fallback_api_key"], secret: true,
        },
    }
}

const fn default_secs(d: std::time::Duration) -> u32 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the adapter defaults are minutes, far below u32::MAX seconds"
    )]
    let secs = d.as_secs() as u32;
    secs
}

config_section! {
    /// The OpenAI-compatible LLM adapter (OpenAI, Ollama, Mistral, Gemini,
    /// custom endpoints, Azure).
    pub struct OpenAiCompatibleConfig in "llm.openai_compatible" {
        /// Model used for image description; unset uses `llm.model`.
        pub vision_model: Option<String> = None => {
            env: ["LLM_VISION_MODEL"], alias: ["llm_vision_model"], secret: false,
        },
        /// Model used for audio transcription; blank uses the default.
        pub transcription_model: String = cognee_llm::OpenAIAdapter::DEFAULT_TRANSCRIPTION_MODEL.to_string() => {
            env: ["TRANSCRIPTION_MODEL"], alias: ["transcription_model"], secret: false,
        },
    }
}

config_section! {
    /// The native Anthropic Messages adapter.
    pub struct AnthropicConfig in "llm.anthropic" {
        /// Base URL override. Deliberately not `llm.endpoint`, which defaults
        /// to the OpenAI-shaped `OPENAI_URL` alias.
        pub base_url: Option<String> = None => {
            env: ["ANTHROPIC_BASE_URL", "ANTHROPIC_API_BASE"], alias: ["anthropic_base_url"], secret: false,
        },
    }
}

impl AnthropicConfig {
    /// The base URL, trimmed; empty means unset.
    pub fn base_url(&self) -> Option<String> {
        self.base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

config_section! {
    /// AWS credentials and endpoints for the Bedrock LLM and embedding
    /// adapters. Each field falls back to the litellm/boto3 env var of the
    /// same name inside the adapter when unset here.
    pub struct AwsConfig in "aws" {
        /// Region. No env binding on purpose: filling it from `AWS_REGION_NAME`
        /// would push the region embedded in a model ARN below the env vars,
        /// inverting Python's precedence. The adapter applies the env rungs.
        pub region: Option<String> = None => {
            env: [], alias: ["aws_region_name"], secret: false,
        },
        /// Access key id.
        pub access_key_id: Option<String> = None => {
            env: ["AWS_ACCESS_KEY_ID"], alias: ["aws_access_key_id"], secret: true,
        },
        /// Secret access key.
        pub secret_access_key: Option<String> = None => {
            env: ["AWS_SECRET_ACCESS_KEY"], alias: ["aws_secret_access_key"], secret: true,
        },
        /// Session token.
        pub session_token: Option<String> = None => {
            env: ["AWS_SESSION_TOKEN"], alias: ["aws_session_token"], secret: true,
        },
        /// Profile name (`AWS_PROFILE_NAME`, not `AWS_PROFILE`).
        pub profile_name: Option<String> = None => {
            env: ["AWS_PROFILE_NAME"], alias: ["aws_profile_name"], secret: false,
        },
        /// IAM role ARN to assume.
        pub role_name: Option<String> = None => {
            env: ["AWS_ROLE_NAME"], alias: ["aws_role_name"], secret: false,
        },
        /// STS session name.
        pub session_name: Option<String> = None => {
            env: ["AWS_SESSION_NAME"], alias: ["aws_session_name"], secret: false,
        },
        /// Web identity token.
        pub web_identity_token: Option<String> = None => {
            env: ["AWS_WEB_IDENTITY_TOKEN"], alias: ["aws_web_identity_token"], secret: true,
        },
        /// STS endpoint.
        pub sts_endpoint: Option<String> = None => {
            env: ["AWS_STS_ENDPOINT"], alias: ["aws_sts_endpoint"], secret: false,
        },
        /// External id for role assumption.
        pub external_id: Option<String> = None => {
            env: ["AWS_EXTERNAL_ID"], alias: ["aws_external_id"], secret: false,
        },
        /// Bedrock runtime endpoint.
        pub bedrock_runtime_endpoint: Option<String> = None => {
            env: ["AWS_BEDROCK_RUNTIME_ENDPOINT"], alias: ["aws_bedrock_runtime_endpoint"], secret: false,
        },
        /// Bedrock API-key bearer token.
        pub bearer_token: Option<String> = None => {
            env: ["AWS_BEARER_TOKEN_BEDROCK"], alias: ["aws_bearer_token_bedrock"], secret: true,
        },
    }
}

impl AwsConfig {
    /// The adapter inputs: each value trimmed, an empty one treated as unset.
    pub fn to_inputs(&self) -> AwsInputs {
        let clean = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        AwsInputs {
            region: clean(&self.region),
            access_key_id: clean(&self.access_key_id),
            secret_access_key: clean(&self.secret_access_key),
            session_token: clean(&self.session_token),
            profile_name: clean(&self.profile_name),
            role_name: clean(&self.role_name),
            session_name: clean(&self.session_name),
            web_identity_token: clean(&self.web_identity_token),
            sts_endpoint: clean(&self.sts_endpoint),
            external_id: clean(&self.external_id),
            bedrock_runtime_endpoint: clean(&self.bedrock_runtime_endpoint),
            bearer_token: clean(&self.bearer_token),
        }
    }
}

/// The local embedding model as `(provider, model, dimensions)`: the default
/// on Android, and what embeddings switch to elsewhere when cognify's keyless
/// defaults apply (Python's fastembed `BAAI/bge-small-en-v1.5`).
pub const LOCAL_EMBEDDING: (&str, &str, u32) = ("onnx", "BGE-Small-v1.5", 384);

#[cfg(target_os = "android")]
fn default_embedding() -> (&'static str, &'static str, u32) {
    LOCAL_EMBEDDING
}
#[cfg(not(target_os = "android"))]
fn default_embedding() -> (&'static str, &'static str, u32) {
    ("openai", "text-embedding-3-small", 1536)
}

config_section! {
    /// Settings shared by every embedding provider. Registered by the
    /// embedding kind. The default is local ONNX (BGE-Small) on Android and
    /// OpenAI `text-embedding-3-small` elsewhere, matching the Python SDK.
    pub struct EmbeddingConfig in "embedding" {
        /// Provider id selecting the embedding factory (`openai`,
        /// `openai_compatible`, `ollama`, `onnx`/`fastembed`, `bedrock`, `mock`).
        pub provider: String = default_embedding().0.to_string() => {
            env: ["EMBEDDING_PROVIDER"], alias: ["embedding_provider"], secret: false,
        },
        /// Model name.
        pub model: String = default_embedding().1.to_string() => {
            env: ["EMBEDDING_MODEL"], alias: ["embedding_model_name", "embedding_model"], secret: false,
        },
        /// Vector dimensions (must match the model).
        pub dimensions: u32 = default_embedding().2 => {
            env: ["EMBEDDING_DIMENSIONS"], alias: ["embedding_dimensions"], secret: false,
        },
        /// Endpoint; unset inherits `llm.endpoint` unless only the embedder is
        /// Bedrock.
        pub endpoint: String = String::new() => {
            env: ["EMBEDDING_ENDPOINT"], alias: ["embedding_endpoint"], secret: false,
        },
        /// API key; unset inherits `llm.api_key` unless only the embedder is
        /// Bedrock.
        pub api_key: String = String::new() => {
            env: ["EMBEDDING_API_KEY", "LLM_API_KEY"], alias: ["embedding_api_key"], secret: true,
        },
        /// Texts per embedding request (Python's `embedding_batch_size`).
        pub batch_size: u32 = 32 => {
            env: ["EMBEDDING_BATCH_SIZE"], alias: ["embedding_batch_size"], secret: false,
        },
        /// Data points allowed in flight to the embedder; concurrent batches
        /// are `max(1, max_concurrent_data_points / batch_size)` (Python's
        /// `embedding_max_concurrent_data_points`).
        pub max_concurrent_data_points: u32 = 150 => {
            env: ["EMBEDDING_MAX_CONCURRENT_DATA_POINTS"], alias: ["embedding_max_concurrent_data_points"], secret: false,
        },
        /// Maximum input tokens per text for the local ONNX provider
        /// (`onnx`/`fastembed`): it truncates input and is the embedding term
        /// of cognify's auto chunk size. Remote providers ignore it and use
        /// `embedding.max_completion_tokens` instead.
        pub max_sequence_length: u32 = 512 => {
            env: ["EMBEDDING_MAX_SEQUENCE_LENGTH"], alias: ["embedding_max_sequence_length"], secret: false,
        },
        /// Input-token limit of the remote embedding API (`openai`,
        /// `openai_compatible`, `ollama`, `bedrock`); for those providers it is
        /// also the embedding term of cognify's auto chunk size.
        pub max_completion_tokens: u32 = 8191 => {
            env: ["EMBEDDING_MAX_COMPLETION_TOKENS"], alias: ["embedding_max_completion_tokens"], secret: false,
        },
        /// Pace dispatch at `rate_limit_requests` per `rate_limit_interval`.
        pub rate_limit_enabled: bool = false => {
            env: ["EMBEDDING_RATE_LIMIT_ENABLED"], alias: ["embedding_rate_limit_enabled"], secret: false,
        },
        /// Requests per pacing interval.
        pub rate_limit_requests: u32 = 60 => {
            env: ["EMBEDDING_RATE_LIMIT_REQUESTS"], alias: ["embedding_rate_limit_requests"], secret: false,
        },
        /// Pacing interval in seconds.
        pub rate_limit_interval: u32 = 60 => {
            env: ["EMBEDDING_RATE_LIMIT_INTERVAL"], alias: ["embedding_rate_limit_interval"], secret: false,
        },
        /// Mock embedder: `zero` gives all-zero vectors; `true`, `1`, `yes`,
        /// `deterministic` or `hash` give deterministic hash vectors; anything
        /// else (or unset) uses the real provider.
        pub mock: String = String::new() => {
            env: ["MOCK_EMBEDDING"], alias: ["mock_embedding"], secret: false,
        },
    }
}

impl EmbeddingConfig {
    /// The mock mode, or `None` for the real provider.
    pub fn mock_mode(&self) -> Option<cognee_embedding::MockVectorMode> {
        match self.mock.trim().to_lowercase().as_str() {
            "zero" => Some(cognee_embedding::MockVectorMode::Zero),
            "true" | "1" | "yes" | "deterministic" | "hash" => {
                Some(cognee_embedding::MockVectorMode::Deterministic)
            }
            _ => None,
        }
    }
}

config_section! {
    /// The local ONNX (fastembed) embedding provider (`onnx` feature).
    pub struct OnnxEmbeddingConfig in "embedding.onnx" {
        /// Model file, downloaded there when missing; empty derives
        /// `<cache_root_directory>/models/BGE-Small-v1.5-model_quantized.onnx`.
        pub model_path: String = String::new() => {
            env: ["EMBEDDING_MODEL_PATH", "COGNEE_E2E_EMBED_MODEL_PATH"], alias: ["embedding_model_path"], secret: false,
        },
        /// Tokenizer file, downloaded there when missing; empty derives
        /// `<cache_root_directory>/models/bge-small-tokenizer.json`.
        pub tokenizer_path: String = String::new() => {
            env: ["EMBEDDING_TOKENIZER_PATH", "COGNEE_E2E_TOKENIZER_PATH"], alias: ["embedding_tokenizer_path"], secret: false,
        },
    }
}

impl OnnxEmbeddingConfig {
    /// File name of the default model under `<cache_root_directory>/models`.
    pub const DEFAULT_MODEL_FILE: &'static str = "BGE-Small-v1.5-model_quantized.onnx";
    /// File name of the default tokenizer under `<cache_root_directory>/models`.
    pub const DEFAULT_TOKENIZER_FILE: &'static str = "bge-small-tokenizer.json";

    /// The model file: `model_path`, or the default file under
    /// `<cache_root>/models` when it is empty.
    pub fn resolved_model_path(&self, cache_root: &std::path::Path) -> std::path::PathBuf {
        resolve_model_file(&self.model_path, cache_root, Self::DEFAULT_MODEL_FILE)
    }

    /// The tokenizer file: `tokenizer_path`, or the default file under
    /// `<cache_root>/models` when it is empty.
    pub fn resolved_tokenizer_path(&self, cache_root: &std::path::Path) -> std::path::PathBuf {
        resolve_model_file(
            &self.tokenizer_path,
            cache_root,
            Self::DEFAULT_TOKENIZER_FILE,
        )
    }
}

fn resolve_model_file(
    configured: &str,
    cache_root: &std::path::Path,
    default_file: &str,
) -> std::path::PathBuf {
    let configured = configured.trim();
    if configured.is_empty() {
        cache_root.join("models").join(default_file)
    } else {
        std::path::PathBuf::from(configured)
    }
}

config_section! {
    /// The OpenAI-compatible embedding provider (OpenAI, Azure, vLLM, TEI, …).
    pub struct OpenAiCompatibleEmbeddingConfig in "embedding.openai_compatible" {
        /// API version (Azure `api-version`).
        pub api_version: Option<String> = None => {
            env: ["EMBEDDING_API_VERSION"], alias: ["embedding_api_version"], secret: false,
        },
    }
}

config_section! {
    /// The Ollama embedding provider.
    pub struct OllamaEmbeddingConfig in "embedding.ollama" {
        /// Hugging Face tokenizer id used to count tokens for this model.
        pub huggingface_tokenizer: Option<String> = None => {
            env: ["HUGGINGFACE_TOKENIZER"], alias: ["huggingface_tokenizer"], secret: false,
        },
    }
}

/// Trim an optional string; empty means unset.
pub(crate) fn non_empty(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The default vector backend: `lancedb`, except on an Android build without
/// the `lancedb` feature, whose effective backend has always been in-memory
/// brute-force.
///
/// `lancedb` is kept as the literal default so existing configs boot without
/// edits. It is not a fallback: the registry ERRORS when no factory is
/// registered under the provider id, naming the feature to rebuild with, so a
/// consumer that drops the `lancedb` feature (default-on in `cognee` and every
/// binding) must set `vector.provider` explicitly. Production deployments
/// should set `pgvector` (with `vector.url`) for durable storage.
///
/// Android is the one first-party profile that drops `lancedb`
/// (`cognee/android-default`: the Arrow + lance native stack does not
/// cross-compile). Its effective backend has always been brute-force anyway —
/// when the feature IS present, `LanceDbFactory::build` falls back to
/// brute-force on Android — so naming brute-force here keeps that behaviour
/// and stops a stock Android build from erroring on a provider whose factory
/// was never registered.
///
/// This covers only the *default*. An explicit `lancedb` still arrives from a
/// persisted config.json or `VECTOR_DB_PROVIDER`; that is absorbed by
/// `ANDROID_LANCEDB_FALLBACK` in `ComponentRegistry::resolve_vector_key`. Keep
/// the two in step.
fn default_vector_provider() -> String {
    if cfg!(all(target_os = "android", not(feature = "lancedb"))) {
        "brute-force".to_string()
    } else {
        "lancedb".to_string()
    }
}

/// `vector.collection_dimensions` (`VECTOR_COLLECTION_DIMENSIONS`) as it was
/// given: a JSON object from collection names to vector lengths, or, from the
/// env var, the raw text when it is not one.
///
/// It is checked when a vector engine is built ([`Self::dimensions`], called
/// by [`ComponentRegistry::build_vector`](crate::ComponentRegistry::build_vector)
/// and `build_dataset_storage`), not when it is read, so a malformed value is
/// never dropped: the generic `ConfigValue` of a JSON object ignores a
/// malformed env value with a warning, and a section built from values keeps
/// its default for a value that does not convert. Python refuses such a value
/// at start-up (`CollectionVectorLengthSettingError`), and so does this.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionDimensionsSetting(Value);

impl Default for CollectionDimensionsSetting {
    fn default() -> Self {
        Self(Value::Object(Map::new()))
    }
}

impl CollectionDimensionsSetting {
    /// The setting, checked: every name a collection's, every length at
    /// least 1. Whether the lengths fit the model and the store is checked
    /// by [`cognee_vector::require_collection_lengths_apply`].
    pub fn dimensions(
        &self,
    ) -> Result<cognee_vector::CollectionDimensions, cognee_vector::CollectionDimensionsError> {
        cognee_vector::CollectionDimensions::from_json(&self.0)
    }

    /// The value as it was given.
    pub fn raw(&self) -> &Value {
        &self.0
    }
}

impl From<Map<String, Value>> for CollectionDimensionsSetting {
    fn from(entries: Map<String, Value>) -> Self {
        Self(Value::Object(entries))
    }
}

impl cognee_config_core::ConfigValue for CollectionDimensionsSetting {
    /// A JSON object is kept as one; any other text is kept as it is, to be
    /// refused when a vector engine is built.
    fn parse_env(raw: &str) -> Option<Self> {
        Some(match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(entries)) => Self(Value::Object(entries)),
            _ => Self(Value::String(raw.to_string())),
        })
    }
    /// An object, or a string (the env var's text, refused later when it
    /// does not hold an object); `null` is the empty setting.
    fn from_json(value: &Value) -> Result<Self, String> {
        match value {
            Value::Null => Ok(Self::default()),
            Value::Object(_) | Value::String(_) => Ok(Self(value.clone())),
            _ => Err("expected a JSON object from collection names to vector lengths".to_string()),
        }
    }
    fn to_json(&self) -> Value {
        self.0.clone()
    }
}

config_section! {
    /// Settings shared by every vector database backend. Registered by the
    /// vector kind.
    pub struct VectorConfig in "vector" {
        /// Backend id selecting the vector factory (`lancedb`, `pgvector`,
        /// `brute-force`, …). `lancedb` is kept as the default so existing
        /// configs boot unchanged; it errors, rather than falling back, when its
        /// feature is missing (except on Android, see `ANDROID_LANCEDB_FALLBACK`).
        pub provider: String = default_vector_provider() => {
            env: ["VECTOR_DB_PROVIDER"], alias: ["vector_db_provider"], secret: false,
        },
        /// URL or path; empty derives `{system_root}/vectors`.
        pub url: String = String::new() => {
            env: ["VECTOR_DB_URL"], alias: ["vector_db_url"], secret: false,
        },
        /// Port.
        pub port: u16 = 1234 => {
            env: ["VECTOR_DB_PORT"], alias: ["vector_db_port"], secret: false,
        },
        /// Database name.
        pub name: String = String::new() => {
            env: ["VECTOR_DB_NAME"], alias: ["vector_db_name"], secret: false,
        },
        /// API key.
        pub key: String = String::new() => {
            env: ["VECTOR_DB_KEY"], alias: ["vector_db_key"], secret: true,
        },
        /// Username.
        pub username: String = String::new() => {
            env: ["VECTOR_DB_USERNAME"], alias: ["vector_db_username"], secret: false,
        },
        /// Password.
        pub password: String = String::new() => {
            env: ["VECTOR_DB_PASSWORD"], alias: ["vector_db_password"], secret: true,
        },
        /// Host.
        pub host: String = String::new() => {
            env: ["VECTOR_DB_HOST"], alias: ["vector_db_host"], secret: false,
        },
        /// Dataset database handler under per-dataset storage
        /// (`ENABLE_BACKEND_ACCESS_CONTROL`): `lancedb`, `pgvector`,
        /// `pgvector_shared`, `memory`, or an adapter's. Empty derives it from
        /// the provider (`default_vector_handler`).
        pub dataset_database_handler: String = String::new() => {
            env: ["VECTOR_DATASET_DATABASE_HANDLER"], alias: ["vector_dataset_database_handler"], secret: false,
        },
        /// Shorter vectors for chosen collections: a JSON object from
        /// collection names (`<Class>_<field>`, such as `Entity_name`) to a
        /// vector length between 1 and the embedding model's. Such a
        /// collection keeps the first numbers of each vector, made unit length
        /// again; only right for a Matryoshka embedding model. Empty: every
        /// collection keeps the model's length. Applied by LanceDB and
        /// pgvector (and a vector store whose factory opts in with
        /// `VectorDbFactory::supports_collection_dimensions`); any other
        /// vector store, and a malformed value, is refused when the vector
        /// engine is built.
        pub collection_dimensions: CollectionDimensionsSetting = CollectionDimensionsSetting::default() => {
            env: ["VECTOR_COLLECTION_DIMENSIONS"], alias: ["vector_collection_dimensions"], secret: false,
        },
    }
}

config_section! {
    /// Settings shared by every graph database backend. Registered by the
    /// graph kind.
    pub struct GraphConfig in "graph" {
        /// Backend id selecting the graph factory. The default is derived from
        /// the compiled backends (see `default_graph_provider`).
        pub provider: String = crate::default_graph_provider().to_string() => {
            env: ["GRAPH_DATABASE_PROVIDER"], alias: ["graph_database_provider"], secret: false,
        },
        /// URL.
        pub url: String = String::new() => {
            env: ["GRAPH_DATABASE_URL"], alias: ["graph_database_url"], secret: false,
        },
        /// Database name.
        pub name: String = String::new() => {
            env: ["GRAPH_DATABASE_NAME"], alias: ["graph_database_name"], secret: false,
        },
        /// Username.
        pub username: String = String::new() => {
            env: ["GRAPH_DATABASE_USERNAME"], alias: ["graph_database_username"], secret: false,
        },
        /// Password.
        pub password: String = String::new() => {
            env: ["GRAPH_DATABASE_PASSWORD"], alias: ["graph_database_password"], secret: true,
        },
        /// Port.
        pub port: u16 = 123 => {
            env: ["GRAPH_DATABASE_PORT"], alias: ["graph_database_port"], secret: false,
        },
        /// Host.
        pub host: String = String::new() => {
            env: ["GRAPH_DATABASE_HOST"], alias: ["graph_database_host"], secret: false,
        },
        /// API key.
        pub key: String = String::new() => {
            env: ["GRAPH_DATABASE_KEY"], alias: ["graph_database_key"], secret: true,
        },
        /// Embedded graph file path; empty derives `{system_root}/graph`.
        pub file_path: String = String::new() => {
            env: ["GRAPH_FILE_PATH"], alias: ["graph_file_path"], secret: false,
        },
        /// Dataset database handler under per-dataset storage
        /// (`ENABLE_BACKEND_ACCESS_CONTROL`): `ladybug`, `kuzu`,
        /// `postgres_graph`, `postgres_graph_shared`, `memory`, or an
        /// adapter's. Empty derives it from the provider
        /// (`default_graph_handler`).
        pub dataset_database_handler: String = String::new() => {
            env: ["GRAPH_DATASET_DATABASE_HANDLER"], alias: ["graph_dataset_database_handler"], secret: false,
        },
        /// Graph file name (not used yet; see SDK-1070).
        pub filename: String = String::new() => {
            env: [], alias: ["graph_filename"], secret: false,
        },
    }
}

config_section! {
    /// File storage. Registered by the storage kind.
    pub struct StorageConfig in "storage" {
        /// Backend id selecting the storage factory (`local`; object stores
        /// such as S3 come from an external factory).
        pub backend: String = "local".to_string() => {
            env: ["STORAGE_BACKEND"], alias: ["storage_backend"], secret: false,
        },
        /// Bucket for object-store backends. No OSS backend reads it.
        pub bucket_name: String = String::new() => {
            env: ["STORAGE_BUCKET_NAME"], alias: ["storage_bucket_name"], secret: false,
        },
    }
}

config_section! {
    /// Ontology grounding of extracted entities. Registered by the ontology
    /// kind.
    pub struct OntologyConfig in "ontology" {
        /// Ontology file(s) (`.owl`, `.ttl`, `.rdf`, …), several separated
        /// by commas; empty disables ontology grounding (the no-op resolver).
        pub file_path: String = String::new() => {
            env: ["ONTOLOGY_FILE_PATH"], alias: ["ontology_file_path"], secret: false,
        },
        /// Resolver id selecting the ontology factory (`rdflib`).
        pub resolver: String = "rdflib".to_string() => {
            env: ["ONTOLOGY_RESOLVER"], alias: ["ontology_resolver"], secret: false,
        },
        /// Entity-name matching strategy (`fuzzy`).
        pub matching_strategy: String = "fuzzy".to_string() => {
            env: ["ONTOLOGY_MATCHING_STRATEGY"], alias: ["ontology_matching_strategy"], secret: false,
        },
        /// How strictly the ontology is applied: `annotate` (enrich only, the
        /// default) or `strict` (also drop extracted entities the ontology
        /// does not ground, with their edges). An unknown value warns and
        /// falls back to `annotate`. A per-run `CognifyConfig::ontology_mode`
        /// overrides it.
        pub mode: String = "annotate".to_string() => {
            env: ["ONTOLOGY_MODE"], alias: ["ontology_mode"], secret: false,
        },
    }
}

config_section! {
    /// Graph extraction during cognify. Registered by the graph-extraction
    /// kind.
    pub struct GraphExtractionConfig in "graph_extraction" {
        /// The default extractor kind: `auto` (the LLM when one is usable,
        /// else `gliner`), `llm` (the built-in extractor), or a registered
        /// backend such as `gliner` (alias `gliner_demo`). A per-call
        /// `extractor` or `graphBackend` selection overrides it.
        pub backend: String = crate::AUTO_GRAPH_EXTRACTOR.to_string() => {
            env: ["GRAPH_EXTRACTOR"], alias: ["graph_extractor"], secret: false,
        },
    }
}

config_section! {
    /// The relational database. Registered by the relational kind.
    pub struct RelationalConfig in "relational" {
        /// Backend id selecting the relational factory (`sqlite`, `postgres`).
        /// For `postgres` the URL is built from the connection parts below;
        /// otherwise `url` is used verbatim.
        pub provider: String = "sqlite".to_string() => {
            env: ["DB_PROVIDER"], alias: ["db_provider"], secret: false,
        },
        /// Connection URL (`sqlite:…`, `postgres://…`) when not built from parts.
        pub url: String = "sqlite:./cognee.db?mode=rwc".to_string() => {
            env: ["DATABASE_URL"], alias: ["relational_db_url"], secret: false,
        },
        /// Source database URL for `cognee-cli migrate`.
        pub migration_url: String = String::new() => {
            env: [], alias: ["migration_db_url"], secret: false,
        },
        /// Server host (`postgres`).
        pub host: String = "localhost".to_string() => {
            env: ["DB_HOST"], alias: ["db_host"], secret: false,
        },
        /// Server port (`postgres`).
        pub port: u16 = 5432 => {
            env: ["DB_PORT"], alias: ["db_port"], secret: false,
        },
        /// Database name (`postgres`).
        pub name: String = "cognee_db".to_string() => {
            env: ["DB_NAME"], alias: ["db_name"], secret: false,
        },
        /// User name (`postgres`).
        pub username: String = String::new() => {
            env: ["DB_USERNAME"], alias: ["db_username"], secret: false,
        },
        /// Password (`postgres`).
        pub password: String = String::new() => {
            env: ["DB_PASSWORD"], alias: ["db_password"], secret: true,
        },
    }
}

config_section! {
    /// Session (Q&A history) storage. Registered by the session-store kind.
    pub struct SessionConfig in "session" {
        /// Store id selecting the session-store factory: `relational` (the
        /// relational database; `seaorm`, and Python's `sqlite` and
        /// `postgres`, are the same store), `fs`, `redis`, or an externally
        /// registered id. An id with no registered factory is an error. Empty
        /// (the default) falls back to `cache_backend`, then `relational`.
        pub store: String = String::new() => {
            env: ["COGNEE_SESSION_STORE"], alias: ["session_store"], secret: false,
        },
        /// Python's `CACHE_BACKEND`: the store used while `store` is empty.
        /// Unlike `store`, an id with no registered factory here (Python's
        /// `turso` / `tapes`, or `redis` / `fs` on a build without their
        /// feature) does not fail: it is reported with a warning and the
        /// `relational` store is used, so a `.env` shared with Python cannot
        /// take down a stock build.
        pub cache_backend: String = String::new() => {
            env: ["CACHE_BACKEND"], alias: ["cache_backend"], secret: false,
        },
        /// Keep session memory at all (Python's `CACHING`). Off, every session
        /// read is empty and every write fails, whatever the store.
        pub caching: bool = true => {
            env: ["CACHING"], alias: ["enable_caching", "caching"], secret: false,
        },
        /// Seconds a session lives after its last write, on the stores that
        /// expire sessions (`redis`, `fs`); 0 or a negative value never
        /// expires, as with Python's `SESSION_TTL_SECONDS` (see
        /// [`SessionConfig::effective_ttl_seconds`]).
        pub ttl_seconds: i64 = 604_800 => {
            env: ["SESSION_TTL_SECONDS"], alias: ["session_ttl_seconds"], secret: false,
        },
        /// How long the LLM call that writes a trace step's session feedback
        /// may take, in milliseconds, before the step is stored without it.
        pub feedback_llm_timeout_ms: u64 = 8000 => {
            env: ["COGNEE_FEEDBACK_LLM_TIMEOUT_MS"], alias: [], secret: false,
        },
        /// A session idle this long (seconds) counts as abandoned in session
        /// listings and statistics.
        pub abandon_after_seconds: u64 = 1800 => {
            env: ["SESSION_ABANDON_AFTER_SECONDS"], alias: ["session_abandon_after_seconds"], secret: false,
        },
        /// How many newer sessions of the same user and dataset agent guidance
        /// may go unused through before recall's `session_context` lane hides
        /// it (and archives it, on a recall that records context usage). 0
        /// counts as 1.
        pub agent_context_unused_sessions: u64 = 20 => {
            env: ["COGNEE_AGENT_CONTEXT_UNUSED_SESSIONS"], alias: [], secret: false,
        },
    }
}

impl SessionConfig {
    /// The session expiry the stores apply, in seconds; `0` never expires.
    /// A non-positive `ttl_seconds` means "never expire", as Python's cache
    /// adapters treat any `session_ttl_seconds` that is not `> 0`.
    #[must_use]
    pub fn effective_ttl_seconds(&self) -> u64 {
        u64::try_from(self.ttl_seconds).unwrap_or(0)
    }
}

config_section! {
    /// The filesystem session store. Registered by the `fs` session-store
    /// factory.
    pub struct FsSessionConfig in "session.fs" {
        /// Directory holding the session files; empty means
        /// `<system_root_directory>/sessions`.
        pub directory: String = String::new() => {
            env: ["COGNEE_SESSION_DIR"], alias: ["session_directory"], secret: false,
        },
    }
}

config_section! {
    /// The Redis session store (Python's Redis cache adapter). Registered by
    /// the `redis` session-store factory.
    pub struct RedisSessionConfig in "session.redis" {
        /// Redis host.
        pub host: String = "localhost".to_string() => {
            env: ["CACHE_HOST"], alias: ["cache_host"], secret: false,
        },
        /// Redis port.
        pub port: u16 = 6379 => {
            env: ["CACHE_PORT"], alias: ["cache_port"], secret: false,
        },
        /// Redis user name.
        pub username: String = String::new() => {
            env: ["CACHE_USERNAME"], alias: ["cache_username"], secret: false,
        },
        /// Redis password.
        pub password: String = String::new() => {
            env: ["CACHE_PASSWORD"], alias: ["cache_password"], secret: true,
        },
    }
}

config_section! {
    /// The cognify pipeline: token counting and failure handling. An engine
    /// section, registered with the kind sections.
    pub struct CognifySettings in "cognify" {
        /// Token counter for chunk sizing: `tiktoken`, `word`, `huggingface`
        /// (uses `embedding.ollama.huggingface_tokenizer`). Empty derives it
        /// from the embedding provider.
        pub token_counter: String = String::new() => {
            env: ["COGNEE_TOKEN_COUNTER"], alias: [], secret: false,
        },
        /// Restore the legacy per-word token count (over-counts; off).
        pub legacy_per_word_token_count: bool = false => {
            env: ["COGNEE_LEGACY_PER_WORD_TOKEN_COUNT"], alias: [], secret: false,
        },
        /// Stop the run at the first failed data item (`true`, the default
        /// when unset) or process every item and report (`false`). From env,
        /// a value that is not a recognised boolean (`true|1|yes|on`,
        /// `false|0|no|off`) is ignored with a warning, so a typo keeps the
        /// fail-fast default instead of switching to run-to-end.
        pub raise_incremental_loading_errors: Option<StrictBool> = None => {
            env: ["RAISE_INCREMENTAL_LOADING_ERRORS", "COGNEE_RAISE_INCREMENTAL_LOADING_ERRORS"],
            alias: ["raise_incremental_loading_errors"], secret: false,
        },
        /// What a failed run rolls back: `whole_run`, `failed_items` or
        /// `nothing`. Unset, it follows `incremental_loading`: `failed_items`
        /// with it on (the default), `whole_run` with it off (SDK-1694 D4).
        pub rollback_scope: String = String::new() => {
            env: ["COGNEE_COGNIFY_ROLLBACK_SCOPE"], alias: [], secret: false,
        },
        /// Keep a data item whose summarization failed instead of failing it.
        pub tolerate_summarization_failures: bool = false => {
            env: ["COGNEE_COGNIFY_TOLERATE_SUMMARIZATION_FAILURES"], alias: [], secret: false,
        },
        /// Record which chunk supports which graph edge
        /// (`provenance_edge_evidence`) during cognify, so `include_references`
        /// can cite edge sources (Python `EDGE_EVIDENCE_ENABLED`,
        /// `provenance/edge_evidence/config.py`).
        pub edge_evidence_enabled: bool = true => {
            env: ["EDGE_EVIDENCE_ENABLED"], alias: [], secret: false,
        },
        /// Index each document's chunks before entity extraction (Python's
        /// `EARLY_CHUNK_INDEXING`, on by default): chunk searches answer while
        /// extraction runs, and a document whose extraction fails keeps its
        /// chunks searchable. `false` writes chunks only with the rest of
        /// their document.
        pub early_chunk_indexing: bool = true => {
            env: ["EARLY_CHUNK_INDEXING"], alias: ["early_chunk_indexing"], secret: false,
        },
        /// Share of failed chunks, in (0, 1]. Still read and validated, but it
        /// no longer decides anything: since SDK-1694 O5b any failed chunk
        /// fails its data item, as in Python.
        pub max_chunk_failure_ratio: f64 = 0.05 => {
            env: ["COGNEE_COGNIFY_MAX_CHUNK_FAILURE_RATIO"], alias: [], secret: false,
        },
        /// Failures listed individually in a run's report (> 0).
        pub failure_report_cap: u32 = 100 => {
            env: ["COGNEE_COGNIFY_FAILURE_REPORT_CAP"], alias: [], secret: false,
        },
        /// Chunks of one data item per graph-building block (Python's
        /// `CognifyConfig.chunks_per_batch`); 0 uses the default, 2000. LLM
        /// extraction calls are not batched by it.
        pub chunks_per_batch: u32 = 2000 => {
            env: ["CHUNKS_PER_BATCH"], alias: ["chunks_per_batch"], secret: false,
        },
        /// Let an extracted edge's endpoint match a node an earlier chunk of
        /// the same data item (or `chunks_per_batch` block of it) declared
        /// (`true`, the default), or the node's name. `false` matches Python:
        /// an endpoint resolves only within its own chunk and only by the
        /// verbatim node id. Endpoints never match across data items.
        pub cross_chunk_endpoints: bool = true => {
            env: ["COGNEE_COGNIFY_CROSS_CHUNK_ENDPOINTS"], alias: [], secret: false,
        },
        /// How many documents may be in progress and not yet saved at once.
        /// Each document is saved as soon as all its results are in; a
        /// document's chunks are sent to the LLM only while fewer than this
        /// many are waiting to be saved. Bounds the LLM results waiting to be
        /// saved; chunk text, the run's merged graph and the result still
        /// grow with the run. 0 counts as 1.
        pub max_unsaved_documents: u32 = 32 => {
            env: ["COGNEE_COGNIFY_MAX_UNSAVED_DOCUMENTS"], alias: [], secret: false,
        },
        /// Startup recovery's age floor in seconds (Python's
        /// `STALE_RUN_RECOVERY_MIN_AGE_SECONDS`, `cognify/recovery.py:34`): a
        /// `STARTED` run younger than this is treated as live and never
        /// recovered. Eligibility only; the run's ownership marker is the proof.
        pub stale_run_recovery_min_age_seconds: u64 = 3600 => {
            env: ["COGNEE_STALE_RUN_RECOVERY_MIN_AGE_SECONDS"], alias: [], secret: false,
        },
        /// Graph extraction strategy: `single_pass` (default; one LLM call per
        /// chunk) or `cascade` (Python's multi-round
        /// `extract_graph_from_data_v2`: nodes, relationship names, edge
        /// triplets). Rust-only knob; Python reaches the cascade only from its
        /// eval framework.
        pub extraction_strategy: String = String::new() => {
            env: ["COGNEE_COGNIFY_EXTRACTION_STRATEGY"], alias: [], secret: false,
        },
        /// Rounds per cascade stage (Python's `n_rounds`); 0 uses the default, 2.
        pub cascade_rounds: u32 = 2 => {
            env: ["COGNEE_COGNIFY_CASCADE_ROUNDS"], alias: [], secret: false,
        },
    }
}

config_section! {
    /// The self-improvement loop (`improve()`): Python's `ImproveConfig`
    /// (`cognee/modules/improve/config.py`, env prefix `IMPROVE_`). An engine
    /// section, registered with the kind sections. The values are checked when
    /// they are resolved (`Settings::improve_config`), not here.
    pub struct ImproveSettings in "improve" {
        /// Run `improve()` automatically after a session `remember()` (the
        /// kill switch of the automatic improve). A value that is not a
        /// recognised boolean is ignored with a warning.
        pub auto_enabled: StrictBool = StrictBool(true) => {
            env: ["IMPROVE_AUTO_ENABLED"], alias: [], secret: false,
        },
        /// Default of `improve(review_conflicts=None)`: run the
        /// `review_conflicts` stage (an explicit per-call value wins).
        pub review_conflicts: StrictBool = StrictBool(true) => {
            env: ["IMPROVE_REVIEW_CONFLICTS"], alias: [], secret: false,
        },
        /// Default of `improve(build_global_context_index=None)`: run the
        /// `global_context_index` stage (an explicit per-call value wins).
        pub global_context_index: StrictBool = StrictBool(true) => {
            env: ["IMPROVE_GLOBAL_CONTEXT_INDEX"], alias: [], secret: false,
        },
        /// Document metadata key holding a source's effective date.
        pub effective_date_key: String = "effective_date".to_string() => {
            env: ["IMPROVE_EFFECTIVE_DATE_KEY"], alias: [], secret: false,
        },
        /// Auto-improve debounce: run only after this many new session entries
        /// (>= 0; 0 turns the entry trigger off, 1 fires on every call).
        pub debounce_entries: i64 = 1 => {
            env: ["IMPROVE_DEBOUNCE_ENTRIES"], alias: [], secret: false,
        },
        /// Auto-improve debounce: or after this many seconds (>= 0; 0 turns
        /// the time trigger off).
        pub debounce_seconds: f64 = 0.0 => {
            env: ["IMPROVE_DEBOUNCE_SECONDS"], alias: [], secret: false,
        },
        /// Comma-separated stage names skipped with `disabled_by_config`. The
        /// fatal `persist_session_qa` cannot be disabled; an unknown name is
        /// an error.
        pub stages_disabled: String = String::new() => {
            env: ["IMPROVE_STAGES_DISABLED"], alias: [], secret: false,
        },
        /// Learning rate of the `feedback_weights` stage, in (0, 1], when a
        /// run does not pass its own.
        pub feedback_alpha: f64 = 0.1 => {
            env: ["IMPROVE_FEEDBACK_ALPHA"], alias: [], secret: false,
        },
        /// Agent trace steps per persisted document (>= 0; 0 = all pending).
        pub trace_window_steps: i64 = 0 => {
            env: ["IMPROVE_TRACE_WINDOW_STEPS"], alias: [], secret: false,
        },
        /// Agent trace documents one run may cognify (>= 0; 0 = drain).
        pub trace_windows_per_run: i64 = 0 => {
            env: ["IMPROVE_TRACE_WINDOWS_PER_RUN"], alias: [], secret: false,
        },
        /// Curator batches per distillation run (>= 0; 0 = uncapped).
        pub distill_max_batches_per_run: i64 = 0 => {
            env: ["IMPROVE_DISTILL_MAX_BATCHES_PER_RUN"], alias: [], secret: false,
        },
    }
}

config_section! {
    /// Search and retrieval. An engine section, registered with the kind
    /// sections.
    pub struct SearchSettings in "search" {
        /// Allow the CYPHER and NATURAL_LANGUAGE search types to run graph
        /// queries (Python's `ALLOW_CYPHER_QUERY`). Off by default; from env
        /// only `true|1|yes` enables them and every other value, `on`
        /// included, disables them, as Python's `cypher_queries_allowed`
        /// (topoteretes/cognee@351fc3274
        /// `cognee/modules/search/search_type_policy.py:10-12`). An allowed
        /// query still runs read-only.
        pub allow_cypher_query: OptInBool = OptInBool(false) => {
            env: ["ALLOW_CYPHER_QUERY"], alias: ["allow_cypher_query"], secret: false,
        },
        /// Neighbours expanded per seed node in triplet search; unset or 0
        /// is uncapped.
        pub triplet_neighbor_cap: Option<u32> = None => {
            env: ["COGNEE_TRIPLET_NEIGHBOR_CAP"], alias: [], secret: false,
        },
    }
}

config_section! {
    /// Recall's warm-up short-circuit. An engine section.
    pub struct RecallSettings in "recall" {
        /// Return a "warming up" or "build failed" note instead of searching a
        /// graph that is not built.
        pub warmup_shortcircuit: StrictBool = StrictBool(true) => {
            env: ["RECALL_WARMUP_SHORTCIRCUIT"], alias: [], secret: false,
        },
        /// The datapoint count a graph needs to be warm. The probe reports a
        /// fixed large count for any built graph, so only an empty one is cold.
        pub warmup_threshold: u64 = 1 => {
            env: ["RECALL_WARMUP_THRESHOLD"], alias: [], secret: false,
        },
        /// Seconds a warm verdict is cached. Cold verdicts never are.
        pub warmup_cache_ttl: f64 = 60.0 => {
            env: ["RECALL_WARMUP_CACHE_TTL"], alias: [], secret: false,
        },
    }
}

config_section! {
    /// The HYBRID_COMPLETION retriever's context budget. An engine section.
    pub struct HybridSearchSettings in "search.hybrid" {
        /// Context budget in tokens; unset uses the LLM's context length, 0
        /// turns budgeting off.
        pub max_context_tokens: Option<u32> = None => {
            env: ["COGNEE_HYBRID_MAX_CONTEXT_TOKENS"], alias: [], secret: false,
        },
        /// Summarize passages that overflow the budget instead of dropping
        /// them.
        pub summarize_overflow: bool = false => {
            env: ["COGNEE_HYBRID_SUMMARIZE_OVERFLOW"], alias: [], secret: false,
        },
        /// Overflow passages summarized per LLM call (>= 1).
        pub summarize_batch: u32 = 1 => {
            env: ["COGNEE_HYBRID_SUMMARIZE_BATCH"], alias: [], secret: false,
        },
        /// JSON file of precomputed overflow summaries (passage → summary);
        /// empty means none.
        pub overflow_summary_file: String = String::new() => {
            env: ["COGNEE_HYBRID_OVERFLOW_SUMMARY_FILE"], alias: [], secret: false,
        },
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use cognee_config_core::{ConfigSchema, ConfigSection, ConfigValues, MapEnv};
    use serde_json::json;

    use super::*;

    fn vector_from_env(raw: &str) -> VectorConfig {
        let mut schema = ConfigSchema::new();
        schema.add(VectorConfig::schema()).unwrap();
        let mut values = ConfigValues::new();
        schema.overlay_env(
            &mut values,
            &MapEnv::new().with("VECTOR_COLLECTION_DIMENSIONS", raw),
        );
        VectorConfig::from_values(&values)
    }

    #[test]
    fn collection_dimensions_are_empty_by_default() {
        let config = VectorConfig::default();
        assert!(
            config
                .collection_dimensions
                .dimensions()
                .unwrap()
                .is_empty()
        );
        assert_eq!(config.collection_dimensions.raw(), &json!({}));
    }

    #[test]
    fn collection_dimensions_are_read_from_env_json() {
        let config = vector_from_env(r#"{"Entity_name": 512, "EntityType_name": 256}"#);
        let lengths = config.collection_dimensions.dimensions().unwrap();
        assert_eq!(lengths.get("Entity_name"), Some(512));
        assert_eq!(lengths.get("EntityType_name"), Some(256));
    }

    /// A malformed value is kept, not ignored, so the build refuses it.
    #[test]
    fn a_malformed_env_value_is_kept_to_be_refused() {
        for raw in ["not json", "[1, 2]", "512", r#"{"Entity": 512}"#] {
            let config = vector_from_env(raw);
            assert!(
                config.collection_dimensions.dimensions().is_err(),
                "{raw} is refused"
            );
        }
    }

    #[test]
    fn collection_dimensions_are_set_under_the_python_alias() {
        let mut schema = ConfigSchema::new();
        schema.add(VectorConfig::schema()).unwrap();
        let mut values = ConfigValues::new();
        let key = schema
            .set(
                &mut values,
                "vector_collection_dimensions",
                &json!({"Entity_name": 8}),
            )
            .unwrap();
        assert_eq!(key, "vector.collection_dimensions");
        let lengths = VectorConfig::from_values(&values)
            .collection_dimensions
            .dimensions()
            .unwrap();
        assert_eq!(lengths.get("Entity_name"), Some(8));
        // Only a JSON object (or text holding one) can be the setting.
        assert!(
            schema
                .set(&mut values, "vector.collection_dimensions", &json!(7))
                .is_err()
        );
    }
}
