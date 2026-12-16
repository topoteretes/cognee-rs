//! AWS Bedrock provider (feature `bedrock`).
//!
//! [`BedrockAdapter`] implements [`Llm`] against the Bedrock **Converse** API,
//! `POST {endpoint}/model/{modelId}/converse`. The shared AWS plumbing — env
//! resolution, the region and endpoint chains, the credential ladder, SigV4
//! signing and the transport seam — lives in [`aws`]; the four modules beside
//! it carry the chat-side wire spec:
//!
//! | Module | Plan section | What it decides |
//! |---|---|---|
//! | [`model_id`] | §1.4.1 | normalisation, which runs **before** routing |
//! | [`route`] | §1.4.2 | converse vs invoke (and the explicit route prefixes) |
//! | [`caps`] | §1.4.3 / §1.0 | per-model capabilities and the output-token cap |
//! | [`converse`] | §1.4.2 / §1.4.3 | the request/response transforms |
//!
//! # Two rules that fail silently if forgotten
//!
//! 1. **Normalisation feeds routing and the capability lookup only — the
//!    request URL keeps the original id.** Every model cognee ships is
//!    `eu.`-prefixed while litellm's converse table stores bare ids, so
//!    skipping normalisation routes all three defaults to `invoke`
//!    (`model_id`).
//! 2. **Structured output is capability-gated, not hard-coded.** The synthetic
//!    `json_tool_call` tool is the *fallback*; both Anthropic ids cognee ships
//!    take Converse's native `outputConfig.textFormat` branch, and
//!    `amazon.nova-lite-v1:0` takes the tool branch **without** a forced
//!    `toolChoice` (`caps` + `converse::apply_structured_output`).
//!
//! # Scope
//!
//! * **No streaming** (plan §1.6): [`Llm::supports_streaming`] returns `false`.
//! * **No `/invoke` chat** (plan §6.7): an invoke-routed chat model is rejected
//!   at construction with [`LlmError::FeatureNotSupported`]. No model cognee
//!   ships routes there, and the legacy per-family transforms were the largest
//!   lump of code in the original plan.
//! * **Vision exceeds Python parity, on purpose** (plan §6.5):
//!   [`Llm::transcribe_image`] is implemented with Converse image blocks, while
//!   Python's `BedrockAdapter.transcribe_image` raises `NotImplementedError`.
//!   Plan P6 is the optional path to closing that gap from the Python side.

pub mod aws;
pub mod caps;
pub mod converse;
pub mod model_id;
pub mod route;

use std::sync::Arc;

use async_trait::async_trait;
use cognee_utils::pacing::{Pacer, llm_pacer};
use serde_json::{Map, Value, json};
use tracing::{debug, info, instrument, warn};

use self::aws::env::AwsInputs;
use self::aws::transport::{BedrockTransport, ReqwestBedrockTransport};
use self::caps::ModelCaps;
use self::converse::{ConverseResponse, RESPONSE_FORMAT_TOOL_NAME};
use self::route::BedrockRoute;
use crate::error::{LlmError, LlmResult};
use crate::llm_trait::{Llm, StructuredOutputValidator};
use crate::types::{GenerationOptions, GenerationResponse, Message, TokenUsage};

/// Native adapter for the AWS Bedrock Converse API.
///
/// Built by `cognee-components`' Bedrock factory (plan §4 R5); see the module
/// docs for the wire spec it implements.
pub struct BedrockAdapter {
    /// Dump every request/response body to stderr (`llm.debug_requests`).
    debug_requests: bool,
    /// The model id **exactly as configured**. This is what goes in the request
    /// URL — cross-region prefix, ARN wrapper and suffixes included.
    model: String,
    /// The §1.4.1-normalised id. Routing and the capability lookup key on this;
    /// nothing on the wire does.
    base_model: String,
    /// Capabilities resolved once from [`base_model`](Self::base_model).
    caps: ModelCaps,
    /// The model's documented output-token cap, or `None` when the model is
    /// not in [`caps::MODEL_CAPS`]. For an unlisted model, `caps` holds the
    /// conservative [`caps::UNKNOWN_MODEL_CAPS`] guess (4 096). That guess must
    /// not bound output, so every output budget goes through
    /// [`model_output_bound`](Self::model_output_bound), not
    /// `caps.max_output_tokens`.
    listed_output_cap: Option<u32>,
    /// Resolved runtime endpoint, without a trailing slash.
    endpoint: String,
    /// Resolved AWS region — kept for diagnostics; the transport holds its own
    /// copy for signing.
    region: String,
    /// The §3 transport seam. `pub(crate)` by design, so it never appears in a
    /// public signature of this adapter.
    transport: Arc<dyn BedrockTransport>,
    /// The resolved auth, kept so [`with_http_timeouts`](Self::with_http_timeouts)
    /// can rebuild the transport around a new HTTP client without re-running the
    /// §1.2 credential ladder. The transport holds its own clone; this one never
    /// reaches a log line (see the hand-written `Debug`).
    auth: Arc<aws::credentials::BedrockAuthProvider>,
    structured_output_retries: usize,
    /// Minimum transport attempts before the request may fail — a floor, not a
    /// cap, and `n + 1` of them: `LLM_NETWORK_RETRIES=2` buys three.
    ///
    /// ⚠️ The `+ 1` is the one thing here that still diverges from the other
    /// adapters, which read the same knob as the attempt floor itself. It
    /// predates `LLM_NETWORK_RETRIES`, it is preserved on purpose
    /// (see [`retry_budget`](Self::retry_budget)), and it is why this adapter's
    /// default of 3 means four HTTP attempts.
    ///
    /// The *other* historical divergence — no `retry_min_elapsed` floor at all,
    /// so `LLM_MIN_RETRY_SECONDS` did not reach Bedrock — is gone; see
    /// [`retry_min_elapsed`](Self::retry_min_elapsed) for why it took two
    /// tickets to close.
    network_retries: usize,
    /// Minimum elapsed time before the transport ladder may give up — the other
    /// half of Python's dual-floor stop condition
    /// (`stop_after_attempt(2) & stop_after_delay(240)`, `retry_config.py`, note
    /// the `&`). `ZERO` reduces the ladder back to a plain attempt cap.
    ///
    /// # Why this exists now, having been declined before
    ///
    /// SDK-612 rewrote this loop to add pacing and deliberately left Bedrock
    /// without a floor, reasoning that a floor is a "keep retrying for at least
    /// this long" guarantee, so adding one would *lengthen* Bedrock calls rather
    /// than bound them — the opposite of what the aggregate deadline is for —
    /// and that we should unify only with a reason to, not for symmetry.
    ///
    /// That reasoning was written for a loop with no aggregate bound. SDK-624
    /// gave this one a [`request_deadline`](Self::request_deadline), which
    /// clamps every backoff and every pacer / in-flight wait in
    /// [`call_converse_before`](Self::call_converse_before), so a floor added
    /// today cannot run away: it is bounded above by the deadline exactly as on
    /// [`OpenAIAdapter`](crate::OpenAIAdapter).
    ///
    /// And the reason to unify, rather than mere symmetry: without a floor the
    /// ladder is four attempts over ~28-56s of backoff, after which it returns
    /// `MaxRetriesExceeded` — which `structured_output_impl` treats as terminal.
    /// Under the default `FailureStop::FailFast` + `RollbackScope::WholeRun`
    /// one failed item then sweeps the entire run's output, so a transient
    /// throttle window that OpenAI and Anthropic ride out (240s by default) can
    /// roll back a whole dataset on Bedrock. Python applies the same
    /// `stop_after_attempt(2) & stop_after_delay(240)` to Bedrock on both of its
    /// paths.
    retry_min_elapsed: std::time::Duration,
    /// Wall-clock ceiling on **one logical structured-output call** — spanning
    /// every corrective re-ask and every transport retry inside them. `None`
    /// leaves the call unbounded.
    ///
    /// The same bound [`OpenAIAdapter`](crate::OpenAIAdapter) carries, and for
    /// the same reason: the HTTP client timeout is per-request and composes into
    /// no aggregate, so `structured_output_retries` re-asks each running a
    /// `network_retries + 1` transport ladder multiply out to
    /// `retries x (network_retries + 1) x request_timeout` — hours at the
    /// adapter defaults. It was unreachable from config here until SDK-624:
    /// there was no setter to call, so `LLM_REQUEST_DEADLINE_SECONDS` silently
    /// did nothing on Bedrock.
    ///
    /// Bounds *starting* work rather than cancelling it, so a request already on
    /// the wire when the budget expires still runs to its own timeout: the
    /// effective ceiling is `request_deadline + request_timeout`.
    request_deadline: Option<std::time::Duration>,
    /// Output-token ceiling (`llm_max_completion_tokens`). Bounds every request:
    /// the per-request `inferenceConfig.maxTokens` is `min(caller, this, the
    /// model cap)`, and a caller passing `None` gets `min(this, the model cap)`
    /// — see `effective_max_tokens`.
    max_completion_tokens: u32,
    /// Operator-configured sampling temperature, or `None` when unset.
    ///
    /// Applied only when the caller passes no temperature of its own, which is
    /// Python's rule: its validator folds `llm_temperature` into `llm_args`
    /// (which every adapter merges) if and only if the field was explicitly
    /// set, and per-request kwargs override it. `None` sends nothing, so the
    /// provider default applies — not the same as `Some(0.0)`.
    default_temperature: Option<f32>,
    /// `LLM_ARGS`, merged into `additionalModelRequestFields`.
    extra_args: Map<String, Value>,
    /// Dispatch pacer; `None` here falls back to the process-wide one, and only
    /// a process with no pacer installed at all runs unpaced.
    pacer: Option<Arc<Pacer>>,
}

impl BedrockAdapter {
    /// Default structured-output repair retries (Python instructor parity: 5).
    pub const DEFAULT_STRUCTURED_OUTPUT_RETRIES: usize = 5;
    /// Default transient-network retries.
    pub const DEFAULT_NETWORK_RETRIES: usize = 3;
    /// Default minimum retry window for transient failures, aliasing the OpenAI
    /// adapter's so the two cannot drift — Python's `LLM_MIN_RETRY_SECONDS = 240`
    /// (`retry_config.py`). Overridable with
    /// [`with_min_retry_elapsed`](Self::with_min_retry_elapsed); this adapter
    /// carried no such floor at all until the aggregate deadline (SDK-624) made
    /// one safe — see the `retry_min_elapsed` field.
    pub const DEFAULT_MIN_RETRY_ELAPSED: std::time::Duration =
        crate::OpenAIAdapter::DEFAULT_MIN_RETRY_ELAPSED;
    /// Default output-token ceiling, aliasing the crate-wide
    /// [`crate::DEFAULT_MAX_COMPLETION_TOKENS`] so it moves in lockstep with the
    /// config and `GenerationOptions` defaults.
    pub const DEFAULT_MAX_COMPLETION_TOKENS: u32 = crate::DEFAULT_MAX_COMPLETION_TOKENS;
    /// Default per-HTTP-request timeout, aliasing the OpenAI adapter's so the
    /// two cannot drift. Overridable with
    /// [`with_http_timeouts`](Self::with_http_timeouts)
    /// (`LLM_REQUEST_TIMEOUT_SECONDS`); it was a bare `600` constant with no
    /// setter until SDK-624.
    pub const DEFAULT_REQUEST_TIMEOUT: std::time::Duration =
        crate::OpenAIAdapter::DEFAULT_REQUEST_TIMEOUT;
    /// Default TCP connect timeout, aliasing the OpenAI adapter's. `reqwest`
    /// applies none by default.
    pub const DEFAULT_CONNECT_TIMEOUT: std::time::Duration =
        crate::OpenAIAdapter::DEFAULT_CONNECT_TIMEOUT;

    /// Build an adapter for `model`.
    ///
    /// * `api_key` is the Bedrock API key (`LLM_API_KEY`). When set it
    ///   short-circuits to `Authorization: Bearer …` with **no** SigV4 and no
    ///   credential lookup at all (plan §1.2); when unset, the credential ladder
    ///   runs. Bedrock is exempt from cognee's API-key requirement (§1.1), so
    ///   `None` is a supported configuration, not an error.
    /// * `api_base` is the highest rung of the §1.3 endpoint chain. Pass `None`
    ///   to let `AWS_BEDROCK_RUNTIME_ENDPOINT` / the regional default decide —
    ///   in particular do **not** pass `LlmInputs::endpoint` through, which
    ///   aliases `OPENAI_URL` (the same trap `anthropic_base_url` exists to
    ///   avoid).
    /// * `aws` carries the §2.1 env-resolved AWS inputs.
    ///
    /// Fails when the model does not route to Converse (plan §6.7), or when the
    /// region / credential chains cannot resolve.
    pub async fn new(
        model: impl Into<String>,
        api_key: Option<&str>,
        api_base: Option<&str>,
        aws: &AwsInputs,
    ) -> LlmResult<Self> {
        let model: String = model.into();

        // Route first: an invoke-routed chat model must fail loudly here rather
        // than POST a Converse body to an endpoint that cannot serve it.
        let route = route::select_route(&model);
        if route != BedrockRoute::Converse {
            return Err(LlmError::FeatureNotSupported(format!(
                "Bedrock model {model:?} routes to `{}`, and this adapter only implements the \
                 Converse API. No model cognee ships routes elsewhere; see \
                 docs/roadmap/bedrock-provider-plan.md §6.7.",
                route.as_str()
            )));
        }

        let settings = aws.resolve();
        let region = aws::region::resolve_region(&settings, Some(&model)).await?;
        let endpoint = aws::endpoint::resolve_endpoint(api_base, &settings, &region);
        let auth = aws::credentials::resolve_auth_provider(api_key, &settings, &region).await?;

        let client =
            Self::build_http_client(Self::DEFAULT_REQUEST_TIMEOUT, Self::DEFAULT_CONNECT_TIMEOUT)?;
        let auth = Arc::new(auth);
        let transport = Arc::new(ReqwestBedrockTransport::with_auth_provider(
            client,
            Arc::clone(&auth),
            region.clone(),
        ));

        let base_model = model_id::base_model(&model);
        let caps = caps::caps_for_base_model(&base_model);
        let listed_output_cap = caps::lookup_base_model(&base_model).map(|c| c.max_output_tokens);
        if listed_output_cap.is_none() {
            // Once per adapter. The component factory builds the adapter once
            // per configured LLM, so this is not a per-request line.
            warn!(
                model = model.as_str(),
                base_model = base_model.as_str(),
                "Bedrock model not in the caps table; its output limit is unknown, so \
                 LLM_MAX_COMPLETION_TOKENS is the effective output cap. Lower it if the \
                 model's limit is smaller, or the model will reject requests",
            );
        }
        debug!(
            model = model.as_str(),
            base_model = base_model.as_str(),
            region = region.as_str(),
            endpoint = endpoint.as_str(),
            native_structured_output = caps.supports_native_structured_output,
            supports_tool_choice = caps.supports_tool_choice,
            "built Bedrock Converse adapter",
        );

        Ok(Self {
            debug_requests: false,
            model,
            base_model,
            caps,
            listed_output_cap,
            endpoint,
            region,
            transport,
            auth,
            structured_output_retries: Self::DEFAULT_STRUCTURED_OUTPUT_RETRIES,
            network_retries: Self::DEFAULT_NETWORK_RETRIES,
            retry_min_elapsed: Self::DEFAULT_MIN_RETRY_ELAPSED,
            request_deadline: None,
            max_completion_tokens: Self::DEFAULT_MAX_COMPLETION_TOKENS,
            default_temperature: None,
            extra_args: Map::new(),
            pacer: None,
        })
    }

    /// Configure structured-output repair retries (floored at 1).
    pub fn with_structured_output_retries(mut self, retries: u32) -> Self {
        self.structured_output_retries = usize::try_from(retries).unwrap_or(usize::MAX).max(1);
        self
    }

    /// Configure transient network/server retry attempts.
    ///
    /// A floor, not a cap: the ladder also keeps retrying until
    /// [`with_min_retry_elapsed`](Self::with_min_retry_elapsed) is satisfied.
    /// `n` here buys `n + 1` attempts — see the `network_retries` field.
    pub fn with_network_retries(mut self, retries: u32) -> Self {
        self.network_retries = usize::try_from(retries).unwrap_or(usize::MAX);
        self
    }

    /// Configure the minimum time transient failures are retried for
    /// (`LLM_MIN_RETRY_SECONDS`).
    ///
    /// [`std::time::Duration::ZERO`] reduces the stop condition to a plain
    /// attempt cap, which is the documented `0` escape hatch. See
    /// the `retry_min_elapsed` field for why this adapter has a floor at all.
    #[must_use]
    pub fn with_min_retry_elapsed(mut self, min_elapsed: std::time::Duration) -> Self {
        self.retry_min_elapsed = min_elapsed;
        self
    }

    /// The stop condition for this adapter's transient-failure retries.
    ///
    /// The `+ 1` preserves this adapter's historical `0..=network_retries`
    /// attempt count, which is one more than the other adapters get from the
    /// same knob. Dropping an attempt is not what adding the time floor is for,
    /// and it would make the very failure this floor exists to survive slightly
    /// more likely; the divergence is documented on
    /// [`network_retries`](Self::network_retries) instead.
    fn retry_budget(&self) -> crate::retry::RetryBudget {
        crate::retry::RetryBudget::new(
            u32::try_from(self.network_retries)
                .unwrap_or(u32::MAX)
                .saturating_add(1),
            self.retry_min_elapsed,
        )
    }

    /// Build the HTTP client used for every request.
    ///
    /// Kept as one place so `new` and
    /// [`with_http_timeouts`](Self::with_http_timeouts) cannot drift in which
    /// timeouts they set. `0` means "no limit" for both, matching the OpenAI
    /// adapter: handing `reqwest` a `Duration::ZERO` timeout times every request
    /// out instantly, so an operator generalising the `0` escape hatch from
    /// `LLM_REQUEST_DEADLINE_SECONDS` would stop all traffic rather than lift a
    /// bound.
    fn build_http_client(
        request_timeout: std::time::Duration,
        connect_timeout: std::time::Duration,
    ) -> LlmResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder();
        if !request_timeout.is_zero() {
            builder = builder.timeout(request_timeout);
        }
        // See `OpenAIAdapter::DEFAULT_CONNECT_TIMEOUT`: without this a
        // black-holed connect consumes the whole request timeout.
        if !connect_timeout.is_zero() {
            builder = builder.connect_timeout(connect_timeout);
        }
        builder
            .build()
            .map_err(|e| LlmError::ConfigError(format!("Failed to create HTTP client: {e}")))
    }

    /// Override the per-request and TCP-connect timeouts
    /// (`LLM_REQUEST_TIMEOUT_SECONDS` / `LLM_CONNECT_TIMEOUT_SECONDS`).
    ///
    /// Rebuilds the client *and* the transport around it, reusing the auth
    /// resolved in [`new`](Self::new) rather than re-running the credential
    /// ladder — which is why this is a builder rather than a setter: it is only
    /// sound before any request is in flight. On the (TLS-init-only) failure
    /// path the existing transport is kept and a warning logged, so a
    /// misconfigured timeout degrades to the defaults rather than failing
    /// component construction.
    #[must_use]
    pub fn with_http_timeouts(
        mut self,
        request_timeout: std::time::Duration,
        connect_timeout: std::time::Duration,
    ) -> Self {
        match Self::build_http_client(request_timeout, connect_timeout) {
            Ok(client) => {
                self.transport = Arc::new(ReqwestBedrockTransport::with_auth_provider(
                    client,
                    Arc::clone(&self.auth),
                    self.region.clone(),
                ));
            }
            Err(e) => warn!(
                error = %e,
                "failed to rebuild the Bedrock HTTP client with configured timeouts; \
                 keeping defaults",
            ),
        }
        self
    }

    /// Set the aggregate ceiling for one logical structured-output call
    /// (`LLM_REQUEST_DEADLINE_SECONDS`). `None` disables it.
    ///
    /// See the [`request_deadline`](Self::request_deadline) field for what it
    /// does and does not bound.
    #[must_use]
    pub fn with_request_deadline(mut self, deadline: Option<std::time::Duration>) -> Self {
        self.request_deadline = deadline;
        self
    }

    /// The deadline error for a call that started at `started`, if the budget is
    /// set and already spent.
    ///
    /// Returns the error rather than a bool so the message can name the budget,
    /// the elapsed time and the stage that was about to be entered — without
    /// that, an aggregate cut is indistinguishable from a provider timeout in a
    /// log.
    fn deadline_exceeded(&self, started: std::time::Instant, next_stage: &str) -> Option<LlmError> {
        let deadline = self.request_deadline?;
        let elapsed = started.elapsed();
        if elapsed < deadline {
            return None;
        }
        Some(LlmError::Timeout(format!(
            "Bedrock structured output exceeded its {}s aggregate budget \
             (LLM_REQUEST_DEADLINE_SECONDS) after {:.0}s, before {next_stage}; raise the \
             budget, or lower LLM_MAX_RETRIES / LLM_NETWORK_RETRIES so the retry ladder \
             fits inside it",
            deadline.as_secs(),
            elapsed.as_secs_f64(),
        )))
    }

    /// Attach a dispatch pacer, overriding the process-wide one.
    pub fn with_pacer(mut self, pacer: Arc<Pacer>) -> Self {
        self.pacer = Some(pacer);
        self
    }

    /// The pacer governing this adapter, falling back to the process-wide one.
    fn pacer(&self) -> Option<Arc<Pacer>> {
        self.pacer.clone().or_else(llm_pacer)
    }

    /// Set the output-token ceiling (`llm_max_completion_tokens`). The
    /// per-request `maxTokens` is still clamped to the model's documented cap.
    pub fn with_max_completion_tokens(mut self, ceiling: u32) -> Self {
        self.max_completion_tokens = ceiling;
        self
    }

    /// Set the operator-configured temperature (`llm_temperature`).
    ///
    /// It fills a call whose options carry no temperature, and is the
    /// temperature of an option-less call in place of
    /// [`GenerationOptions::default`]'s `0.0`. `None` means the operator set
    /// none: options without a temperature then send none, and an option-less
    /// call keeps `0.0`. A per-call `GenerationOptions::temperature` still wins.
    #[must_use]
    pub fn with_default_temperature(mut self, temperature: Option<f32>) -> Self {
        self.default_temperature = temperature;
        self
    }

    /// The options of a call: the caller's, or the defaults with the
    /// configured temperature in place of [`GenerationOptions::default`]'s
    /// `0.0`, which would otherwise shadow it in `inference_config`.
    fn resolve_options(&self, options: Option<GenerationOptions>) -> GenerationOptions {
        options.unwrap_or_else(|| {
            let defaults = GenerationOptions::default();
            GenerationOptions {
                temperature: self.default_temperature.or(defaults.temperature),
                ..defaults
            }
        })
    }

    /// Set `LLM_ARGS`, merged into `additionalModelRequestFields`. Explicit
    /// keys the adapter sets always win (litellm's `{**llm_args, **kwargs}`).
    /// Dump every request and response body to stderr (`llm.debug_requests`).
    #[must_use]
    pub fn with_debug_requests(mut self, enabled: bool) -> Self {
        self.debug_requests = enabled;
        self
    }

    pub fn with_extra_args(mut self, args: Map<String, Value>) -> Self {
        self.extra_args = args;
        self
    }

    /// The §1.4.1-normalised model id used for routing and the capability
    /// lookup. Exposed for diagnostics and tests; never sent on the wire.
    pub fn base_model(&self) -> &str {
        &self.base_model
    }

    /// The resolved AWS region.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// The resolved runtime endpoint.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Capabilities resolved for this model.
    pub fn caps(&self) -> ModelCaps {
        self.caps
    }

    /// The configured ceiling bounded by the model's documented output cap. For
    /// a model not in [`caps::MODEL_CAPS`], the cap is unknown, so this is the
    /// ceiling alone (the constructor logs a warning). Not floored; callers
    /// floor at 1.
    fn model_output_bound(&self) -> u32 {
        match self.listed_output_cap {
            Some(model_cap) => self.max_completion_tokens.min(model_cap),
            None => self.max_completion_tokens,
        }
    }

    /// The `inferenceConfig.maxTokens` to send: `min(caller value, configured
    /// ceiling, model cap)`, floored at 1 (plan §1.0). A caller that passes no
    /// budget of its own — `None`, which is what `GenerationOptions::default()`
    /// leaves in `max_tokens` and what cognify's graph extraction passes — gets
    /// the configured ceiling (`llm_max_completion_tokens`,
    /// `LLM_MAX_COMPLETION_TOKENS`), still clamped to the model cap. For a
    /// model not in the caps table there is no model cap to apply (see
    /// [`model_output_bound`](Self::model_output_bound)).
    ///
    /// Always bounded, so `base_request` always sends `maxTokens`. The ceiling
    /// bounds **every** path, the way the Anthropic and OpenAI-compatible
    /// adapters apply it, so a caller cannot silently bypass an
    /// operator-configured ceiling by passing no budget. A listed model's cap
    /// is applied last so Bedrock never 400s on `maxTokens > model limit`.
    ///
    /// HISTORY: this intentionally diverges from Python, and reverses #190
    /// (2c4d611). #190 made a `None` budget omit `maxTokens` entirely, for
    /// parity with Python, whose Bedrock adapter never sends one (so Bedrock
    /// applies the model maximum, 64000 for Sonnet 4.5). That left
    /// `LLM_MAX_COMPLETION_TOKENS` with no effect on the cognify path, and the
    /// cost showed up in production: a stochastic runaway generation (~4.5% of
    /// Sonnet 4.5 extraction calls, see the truncation branch of
    /// `structured_output_impl`) ran to 64000 output tokens on a 2303-token
    /// chunk, with `LLM_MAX_COMPLETION_TOKENS=16384` configured, and was then
    /// re-asked at the same 64000. In that run no well-formed answer out of
    /// 26068 extraction calls exceeded 11170 output tokens. A runaway is now
    /// cut at the ceiling, and the truncation re-ask that usually clears it is
    /// 4x cheaper. An operator who needs the model's full output budget sets
    /// `LLM_MAX_COMPLETION_TOKENS` to it (64000 for Sonnet 4.5); anything above
    /// the model cap is clamped to it.
    fn effective_max_tokens(&self, opts: &GenerationOptions) -> u32 {
        let requested = opts.max_tokens.unwrap_or(self.max_completion_tokens);
        requested.min(self.model_output_bound()).max(1)
    }

    /// The budget a truncation re-ask may raise to: the configured ceiling,
    /// bounded by a listed model's cap. A request already at it has no larger
    /// budget to move to.
    ///
    /// TRADE-OFF: the ceiling is a hard cap here. A re-ask never escalates
    /// above `LLM_MAX_COMPLETION_TOKENS`, which #190 allowed (it re-asked up to
    /// the model maximum). So a genuinely dense answer longer than the ceiling
    /// now fails after its re-asks instead of growing to 64000. That is the
    /// intended choice: unbounded re-asks turned one runaway into three
    /// 64000-token calls, and the largest well-formed extraction answer in
    /// 26068 production calls was 11170 tokens. For dense corpora, raise
    /// `LLM_MAX_COMPLETION_TOKENS`. With `RollbackScope::FailedItems`, one such
    /// failed chunk drops one document, not the run.
    fn effective_output_cap(&self) -> u32 {
        self.model_output_bound().max(1)
    }

    /// Build the Converse body shared by completion, structured output and the
    /// repair loop.
    fn base_request(&self, messages: &[Message], opts: &GenerationOptions) -> Value {
        let (system, turns) = converse::split_messages(messages);
        // Converse requires at least one user/assistant turn. When the caller
        // passes only system messages, hoisting leaves `turns` empty and the API
        // 400s on an empty `messages` array — so fold the system blocks into a
        // single user turn instead, the way the Anthropic adapter does.
        let (system, turns) = if turns.is_empty() && !system.is_empty() {
            (
                Vec::new(),
                vec![json!({ "role": "user", "content": system })],
            )
        } else {
            (system, turns)
        };

        let mut body = json!({ "messages": turns });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        // Caller's own temperature wins; otherwise the operator-configured one;
        // otherwise nothing at all. Mirrors Python, where per-request kwargs
        // override the folded `llm_args` value and an unset field contributes
        // no key.
        body["inferenceConfig"] = converse::inference_config(
            opts,
            Some(self.effective_max_tokens(opts)),
            self.default_temperature,
        );
        converse::merge_additional_model_request_fields(
            &mut body,
            &self.extra_args,
            &converse::penalty_model_fields(opts),
        );
        body
    }

    /// POST `request_body` to the Converse endpoint, unbounded by any aggregate
    /// budget.
    ///
    /// The plain-completion entry point; the structured-output loop goes through
    /// [`call_converse_before`](Self::call_converse_before) so its re-asks share
    /// one deadline.
    async fn call_converse(&self, request_body: &Value) -> LlmResult<ConverseResponse> {
        self.call_converse_before(request_body, None).await
    }

    /// POST `request_body` to the Converse endpoint with a transient-retry
    /// ladder and exponential backoff.
    ///
    /// The ladder stops on [`retry_budget`](Self::retry_budget)'s dual floor —
    /// attempts made **and** elapsed time, both satisfied — so the attempt count
    /// alone no longer ends it.
    ///
    /// `deadline` is the caller's aggregate budget as an absolute instant, so it
    /// already counts every earlier attempt in the same logical call, and it is
    /// what bounds the floor from above: every backoff and every dispatch wait
    /// below is clamped to what is left of it. `None` leaves the ladder bounded
    /// only by the floor, exactly as on the OpenAI and Anthropic adapters.
    #[instrument(
        name = "llm.api_call",
        level = "info",
        skip(self, request_body, deadline),
        fields(
            url = tracing::field::Empty,
            cognee.llm.model = self.model.as_str(),
            cognee.llm.provider = "bedrock",
        ),
    )]
    async fn call_converse_before(
        &self,
        request_body: &Value,
        deadline: Option<std::time::Instant>,
    ) -> LlmResult<ConverseResponse> {
        let url = converse::converse_url(&self.endpoint, &self.model);
        tracing::Span::current().record("url", url.as_str());

        let debug_enabled = self.debug_requests;
        if debug_enabled {
            let pretty = serde_json::to_string_pretty(request_body)
                .unwrap_or_else(|_| request_body.to_string());
            eprintln!("\n[COGNEE_DEBUG_LLM_REQUEST] POST {url}\n{pretty}\n");
        }

        let payload = serde_json::to_vec(request_body).map_err(|e| {
            LlmError::SerializationError(format!("Failed to serialize Converse request: {e}"))
        })?;

        let mut last_error = LlmError::NetworkError("No attempt made".to_string());
        let budget = self.retry_budget();
        // Wall clock for the whole ladder: what the deadline messages report,
        // and — minus `queued_for_permit` below — what the retry floor is
        // measured against.
        let started = std::time::Instant::now();
        // Time this call has spent queued for an in-flight permit, subtracted
        // from the elapsed time handed to `RetryBudget::is_exhausted`. See the
        // note beside the queue below for why it must not be charged against the
        // floor.
        let mut queued_for_permit = std::time::Duration::ZERO;
        let pacer = self.pacer();
        let mut attempt: u32 = 0;

        loop {
            if attempt > 0 {
                // Shared jittered backoff (issue #19): a batch of concurrent
                // requests that all throttle at once must not retry in lockstep.
                let mut delay = crate::retry::retry_backoff(attempt);
                // The caller's aggregate budget outranks the retry ladder. Give
                // up rather than start an attempt that cannot finish inside it,
                // and never sleep past it — a 128s backoff against 5s of
                // remaining budget would otherwise blow the ceiling on its own.
                if let Some(deadline) = deadline {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(LlmError::Timeout(format!(
                            "Bedrock request abandoned after {:.0}s with {attempt} attempt(s): \
                             the call's aggregate budget (LLM_REQUEST_DEADLINE_SECONDS) was spent \
                             mid-retry; last error: {last_error}",
                            started.elapsed().as_secs_f64(),
                        )));
                    }
                    delay = delay.min(remaining);
                }
                warn!(
                    attempt,
                    network_retries = self.network_retries,
                    delay_ms = delay.as_millis() as u64,
                    error = %last_error,
                    "Bedrock request failed, retrying",
                );
                tokio::time::sleep(delay).await;
            }

            // Admission per attempt, then the in-flight permit, then a re-gate —
            // the same three steps and the same order as the OpenAI and
            // Anthropic adapters. The permit is taken *after* admission and
            // dropped at the end of the iteration so it only ever covers a live
            // socket (PR #174); the re-gate exists because an overload episode
            // can open while this caller sits in the queue, and is skipped when
            // the first admission already paced this attempt so no attempt ever
            // spends two tokens.
            //
            // `queued_for_permit` below is the same bookkeeping those two carry,
            // and it arrived with the retry floor: this loop used to omit it, on
            // the grounds that the subtraction protects a minimum-elapsed floor
            // and this ladder had none. The moment a floor exists it is
            // mandatory — `RetryBudget::is_exhausted` is
            // `attempts >= min && elapsed >= min_elapsed`, so a *larger* elapsed
            // can only end the ladder earlier, and charging queue time against a
            // "keep retrying for at least this long" guarantee silently shortens
            // it. The aggregate *deadline* bounding the waits below is the
            // opposite mechanism and is measured on its own absolute instant, so
            // it is unaffected by this subtraction.
            //
            // Pacing and the in-flight queue can outlast the caller's aggregate
            // budget on their own — a 900s overload cooldown dwarfs the 1200s
            // default once callers queue behind it — and the guard at the top of
            // the loop cannot see that, because it runs before the wait exists.
            // `docs/configuration.md` states this clock counts time paced and
            // queued for a slot, so without this the documented contract is not
            // delivered on Bedrock.
            //
            // Both waits are therefore bounded by what is left of the budget,
            // exactly as in the OpenAI and Anthropic adapters — including the
            // zero left to an attempt whose backoff the top-of-loop guard
            // clamped, which keeps its right to dispatch but not to wait. See
            // `crate::retry::dispatch_budget`.
            let dispatch_budget =
                || crate::retry::dispatch_budget(attempt, deadline, std::time::Instant::now());

            let paced_before_queue = match pacer.as_deref() {
                Some(pacer) => match pacer.admit_within(dispatch_budget()).await {
                    Some(paced) => paced,
                    None => {
                        return Err(crate::retry::dispatch_budget_spent(
                            "Bedrock",
                            started.elapsed(),
                            attempt,
                            &last_error,
                        ));
                    }
                },
                None => false,
            };
            let permit_queue_started = std::time::Instant::now();
            let _in_flight =
                match crate::in_flight::acquire_in_flight_within(dispatch_budget()).await {
                    Ok(permit) => permit,
                    Err(_) => {
                        return Err(crate::retry::dispatch_budget_spent(
                            "Bedrock",
                            started.elapsed(),
                            attempt,
                            &last_error,
                        ));
                    }
                };
            queued_for_permit += permit_queue_started.elapsed();
            if !paced_before_queue
                && let Some(pacer) = pacer.as_deref()
                && pacer.admit_within(dispatch_budget()).await.is_none()
            {
                return Err(crate::retry::dispatch_budget_spent(
                    "Bedrock",
                    started.elapsed(),
                    attempt,
                    &last_error,
                ));
            }

            // Counted here, as in the OpenAI adapter: `dispatch_budget` above
            // reads a 0-indexed attempt (the first attempt waits unbounded),
            // while the stop condition below counts attempts *made*.
            attempt += 1;

            let response = match self.transport.post_json(&url, payload.clone()).await {
                Ok(response) => response,
                Err(error) => {
                    // A transport timeout is the one error shape here that
                    // carries no status code, and it is how a saturated
                    // provider presents before it starts answering with 429s.
                    if matches!(error, LlmError::Timeout(_))
                        && let Some(pacer) = pacer.as_deref()
                    {
                        pacer.record_overload("timeout");
                    }
                    if !converse::is_retryable(&error) {
                        return Err(error);
                    }
                    last_error = error;
                    if budget
                        .is_exhausted(attempt, started.elapsed().saturating_sub(queued_for_permit))
                    {
                        break;
                    }
                    continue;
                }
            };

            if !response.status.is_success() {
                // Bedrock reports ThrottlingException as 429 and a busy or
                // not-yet-ready model as 503, so the shared status classifier
                // covers it without a Bedrock-specific notion of overload.
                // Recorded before the terminal check: a 429 that turns out to be
                // terminal still means the provider is saturated right now.
                if let Some(reason) = crate::retry::overload_reason(response.status.as_u16())
                    && let Some(pacer) = pacer.as_deref()
                {
                    pacer.record_overload(reason);
                }

                let error = converse::map_error(response.status.as_u16(), &response.body_lossy());
                // Terminal: auth, unknown model, and a ValidationException —
                // re-POSTing the identical body cannot start working.
                if !converse::is_retryable(&error) {
                    return Err(error);
                }
                last_error = error;
                if budget.is_exhausted(attempt, started.elapsed().saturating_sub(queued_for_permit))
                {
                    break;
                }
                continue;
            }

            let body = response.body_lossy().into_owned();
            if debug_enabled {
                eprintln!("\n[COGNEE_DEBUG_LLM_RESPONSE] POST {url}\n{body}\n");
            }
            return serde_json::from_str::<ConverseResponse>(&body).map_err(|e| {
                LlmError::DeserializationError(format!(
                    "Failed to parse Converse response: {e}. Raw body: {body}"
                ))
            });
        }

        Err(LlmError::MaxRetriesExceeded(format!(
            "Bedrock request failed after {} attempt(s) over {:.1}s: {}",
            attempt,
            started.elapsed().as_secs_f64(),
            last_error
        )))
    }

    /// Shared structured-output loop with instructor-style corrective retries.
    ///
    /// A re-implementation of the Anthropic repair loop's *behaviour* over
    /// Converse's JSON (`stopReason`, `toolUse.input`, native text format) —
    /// plan §6.7 makes clear that loop is a pattern, not shared code. Invalid,
    /// empty or validator-rejected output triggers a corrective re-ask inside
    /// the same retry budget, with a backoff between re-asks; terminal provider
    /// errors short-circuit instead of burning it.
    async fn structured_output_impl(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        options: Option<GenerationOptions>,
        validator: Option<StructuredOutputValidator<'_>>,
    ) -> LlmResult<Value> {
        let opts = self.resolve_options(options);
        let mut body = self.base_request(&messages, &opts);
        // §1.4.3: the branch is read from the capability table, never hard-coded.
        converse::apply_structured_output(&mut body, json_schema, &self.caps);

        let mut last_error =
            LlmError::InvalidResponse("No structured-output attempt made".to_string());
        // Set only by the truncation branch, so the retry log can distinguish an
        // expensive truncation loop from a routine corrective re-ask.
        let mut truncation_retry = false;

        // Start of the aggregate budget. Every re-ask and transport retry below
        // is measured against this one instant, because the thing that needs
        // bounding is the *logical* call: no individual HTTP request in a
        // 45-minute extraction was itself slow.
        let call_started = std::time::Instant::now();
        // Absolute form of the budget, threaded into every transport call below
        // so the retry ladder inside an attempt is bounded by it too, not just
        // the gaps between attempts.
        let call_deadline = self.request_deadline.map(|d| call_started + d);

        for attempt in 0..self.structured_output_retries {
            if attempt > 0 {
                // `call_converse`'s ladder only covers transport retries inside
                // a single attempt, so without this the outer loop would re-ask
                // immediately (Python waits between structured retries via
                // `wait_exponential_jitter`).
                let mut delay = crate::retry::retry_backoff(attempt as u32);
                // Never sleep past the aggregate budget: a 128s backoff against
                // 5s of remaining budget would blow the ceiling on its own. The
                // check below then abandons rather than paying for a re-ask the
                // budget can no longer cover.
                if let Some(deadline) = call_deadline {
                    delay =
                        delay.min(deadline.saturating_duration_since(std::time::Instant::now()));
                }
                // Never render `last_error` here. `DeserializationError` embeds
                // the raw Converse body verbatim (see `call_converse`), which on
                // the cognify path is model output derived from the user's
                // ingested documents — logging it would put user content in
                // operator logs. Only the variant is safe unconditionally; the
                // message is included solely for the errors this loop synthesises
                // itself, which quote no provider payload.
                // Only the variant, never the message. `DeserializationError`
                // embeds the raw Converse body, and `converse::map_error` puts
                // the raw HTTP body into `InvalidResponse` for a 400 /
                // ValidationException — which can echo the offending input. On
                // the cognify path both are model output derived from the user's
                // ingested documents, so neither may reach a log sink. The
                // truncation case gets its own message on the branch below.
                let reason = last_error.log_kind();
                // `warn` only for a truncation re-ask: that one costs a full
                // generation plus this backoff and is what makes a cognify stall
                // for minutes with nothing at INFO to explain it. A validator- or
                // parse-driven repair is routine and expected — cognify runs this
                // loop once per chunk, so shouting about those would emit a WARN
                // per repaired chunk on an ordinary ingest.
                if truncation_retry {
                    warn!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        max_tokens = ?body["inferenceConfig"].get("maxTokens"),
                        reason,
                        "retrying Bedrock structured output after a truncated answer",
                    );
                } else {
                    debug!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        max_tokens = ?body["inferenceConfig"].get("maxTokens"),
                        reason,
                        "retrying Bedrock structured output",
                    );
                }
                tokio::time::sleep(delay).await;
            }
            // Aggregate budget check at the head of the attempt — after the
            // backoff above, so a sleep that consumed the rest of the budget
            // aborts here rather than buying one more full generation, and
            // inside the loop rather than only around it so a long transport
            // ladder inside one attempt is bounded too.
            if let Some(e) = self.deadline_exceeded(call_started, "another re-ask") {
                return Err(e);
            }
            // Cleared per attempt: the flag describes the attempt that just
            // failed, so leaving it latched would label a later validator-driven
            // re-ask as a truncation and reintroduce the WARN-per-chunk noise.
            truncation_retry = false;

            match self.call_converse_before(&body, call_deadline).await {
                Ok(response) => {
                    // Emitted at INFO so a production run shows how close real
                    // answers come to the budget. `budget` is always present: the
                    // adapter always sends `maxTokens` (the configured ceiling when
                    // the caller set none). This intentionally diverges from Python,
                    // which sends no `maxTokens`. Answers that keep landing at
                    // `truncated = true` with `output_tokens == budget` mean the
                    // ceiling is too low for the corpus: raise
                    // `LLM_MAX_COMPLETION_TOKENS`. Isolated ones are the stochastic
                    // runaway the truncation branch below re-asks.
                    if let Some(usage) = response.usage.as_ref() {
                        info!(
                            attempt,
                            input_tokens = usage.input_tokens,
                            output_tokens = usage.output_tokens,
                            truncated = response.is_truncated(),
                            budget = ?body["inferenceConfig"].get("maxTokens"),
                            "bedrock structured output usage",
                        );
                    }
                    // Truncation is classified *before* the payload is inspected,
                    // because a cut-off answer arrives in one of two disguises
                    // and neither is self-describing. On the native branch it is
                    // always the harder one: `structured_payload` parses the
                    // response *text* as JSON, and text cut off at maxTokens
                    // never parses — so testing truncation only on a *present*
                    // payload left the stall recorded as "did not contain
                    // parseable JSON", re-asked at the SAME budget, and
                    // re-truncated at the same point every attempt until
                    // MaxRetriesExceeded, burning a full generation plus a
                    // backoff each time. On the fallback branch the partial
                    // `toolUse.input` usually does survive parsing, and must not
                    // be validated and returned either.
                    if response.is_truncated() {
                        // Matching the Python reference (instructor), a
                        // length-truncated structured response is rejected
                        // outright rather than returned as a partial object — a
                        // shallow top-level check cannot tell a complete object
                        // that happened to finish at the budget from one whose
                        // nested list/string was cut off. Re-asking with the SAME
                        // budget would truncate at the same point, so raise it
                        // toward the effective output cap: the configured
                        // `llm_max_completion_tokens` ceiling, bounded by a listed
                        // model's cap. It is a hard upper bound on every path; a
                        // re-ask never escalates past it (see
                        // `effective_output_cap` for the trade-off).
                        let cap = self.effective_output_cap();
                        // `base_request` always sends `maxTokens`, so it is
                        // present here. Should it ever be missing, read it as
                        // already AT the cap: never as headroom, and never as
                        // the model maximum, which would let a re-ask escalate
                        // past the configured ceiling.
                        let current = body["inferenceConfig"]["maxTokens"]
                            .as_u64()
                            .map_or(cap, |v| u32::try_from(v).unwrap_or(u32::MAX));
                        truncation_retry = true;
                        // At the cap there is no larger budget to move to, but a
                        // re-ask is still worth an attempt, because this failure
                        // is STOCHASTIC rather than a property of the input.
                        //
                        // Measured on Bedrock/Sonnet 4.5 with native structured
                        // output: ~4.5% of extraction calls run away and emit
                        // until they hit the model maximum, on ordinary ~2.7k-token
                        // chunks whose siblings answer in under 2k. It is a
                        // per-call dice roll, not a poisoned chunk — the runaway
                        // chunk ids differ between runs of the same document.
                        //
                        // Direct evidence that a re-ask clears it: in one run a
                        // call ran past the 600s transport timeout, the network
                        // ladder re-POSTed the IDENTICAL body, and the retry
                        // returned a normal 686-token answer 11 seconds later.
                        // Same chunk, same request, same budget.
                        //
                        // Returning terminally here therefore threw away a run for
                        // a failure that a second attempt usually survives — and
                        // because `RollbackScope::WholeRun` then sweeps, 2 bad
                        // chunks out of 55 discarded all 53 good extractions.
                        //
                        // Bounded by `structured_output_retries`, so a chunk that
                        // truly cannot be answered still terminates, now with the
                        // exhaustion error rather than this one.
                        let at_cap = current >= cap;
                        if !at_cap {
                            body["inferenceConfig"]["maxTokens"] = json!(cap);
                        }
                        // The cap is named in the message so the exhaustion error a
                        // caller finally sees still says which budget was hit, not
                        // merely that something truncated.
                        let at_cap_reason;
                        let reason: &str = if at_cap {
                            at_cap_reason = format!(
                                "the previous answer ran to the effective {cap}-token output \
                                 budget without completing the object; produce a smaller, \
                                 complete result rather than continuing the previous one"
                            );
                            &at_cap_reason
                        } else {
                            "the previous answer was cut off at maxTokens before the \
                             object was complete"
                        };
                        last_error = LlmError::InvalidResponse(format!(
                            "Bedrock structured output truncated: {reason}"
                        ));
                        converse::append_corrective_instruction(
                            &mut body,
                            Some(reason),
                            self.caps.supports_native_structured_output,
                        );
                        // Explicit, because the payload match below must stay
                        // unreachable for a truncated response however parseable
                        // the fragment happens to look.
                        continue;
                    }

                    match response.structured_payload(&self.caps) {
                        Some(payload) => match validator.map(|validate| validate(&payload)) {
                            None | Some(Ok(())) => return Ok(payload),
                            Some(Err(reason)) => {
                                last_error = LlmError::InvalidResponse(format!(
                                    "Bedrock structured output failed validation: {reason}"
                                ));
                                converse::append_corrective_instruction(
                                    &mut body,
                                    Some(&reason),
                                    self.caps.supports_native_structured_output,
                                );
                            }
                        },
                        None => {
                            last_error = LlmError::InvalidResponse(
                                if self.caps.supports_native_structured_output {
                                    "Bedrock response did not contain parseable JSON in its text \
                                 output"
                                        .to_string()
                                } else {
                                    format!(
                                        "Bedrock response did not contain a `{RESPONSE_FORMAT_TOOL_NAME}` toolUse block"
                                    )
                                },
                            );
                            converse::append_corrective_instruction(
                                &mut body,
                                None,
                                self.caps.supports_native_structured_output,
                            );
                        }
                    }
                }
                // Terminal: retrying cannot fix auth or an unknown model, and
                // `call_converse` has already exhausted its own transport ladder
                // when it returns MaxRetriesExceeded — re-entering it would
                // restart backoff at attempt 0 and hammer a failing endpoint.
                Err(
                    e @ (LlmError::AuthenticationError(_)
                    | LlmError::ModelNotFound(_)
                    | LlmError::ConfigError(_)
                    // A mid-ladder deadline abort. Terminal for the same reason
                    // the others are, and it must be listed explicitly: the
                    // aggregate budget is already spent, so a re-ask can only
                    // spend more of a budget that has none left. Falling through
                    // to the retryable arm below would also splice this
                    // adapter's own control-plane message ("the call's aggregate
                    // budget ... was spent mid-retry") into the prompt as a
                    // corrective instruction, and would surface the failure as
                    // `MaxRetriesExceeded` rather than `Timeout` whenever
                    // `structured_output_retries` is 1 — which is what
                    // `LLM_MAX_RETRIES=0` floors to.
                    | LlmError::Timeout(_)
                    | LlmError::MaxRetriesExceeded(_)),
                ) => return Err(e),
                // What reaches here is a ValidationException (InvalidResponse):
                // 429/5xx/network all exhaust inside `call_converse`. Retrying it
                // is Python-faithful, but re-POSTing an identical body just fails
                // the same way — so append the reason so the next attempt
                // differs, the way instructor always reasks with changed content.
                Err(e) => {
                    converse::append_corrective_instruction(
                        &mut body,
                        Some(&e.to_string()),
                        self.caps.supports_native_structured_output,
                    );
                    last_error = e;
                }
            }
        }

        Err(LlmError::MaxRetriesExceeded(format!(
            "Bedrock structured output failed after {} attempt(s): {}",
            self.structured_output_retries, last_error
        )))
    }
}

/// Hand-written so the resolved auth (held by the transport) can never reach a
/// log line through `{:?}`; only the routing/limit decisions are shown.
impl std::fmt::Debug for BedrockAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BedrockAdapter")
            .field("model", &self.model)
            .field("base_model", &self.base_model)
            .field("region", &self.region)
            .field("endpoint", &self.endpoint)
            .field("caps", &self.caps)
            .field("max_completion_tokens", &self.max_completion_tokens)
            .field("default_temperature", &self.default_temperature)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Llm for BedrockAdapter {
    async fn generate(
        &self,
        messages: Vec<Message>,
        options: Option<GenerationOptions>,
    ) -> LlmResult<GenerationResponse> {
        let opts = self.resolve_options(options);
        let body = self.base_request(&messages, &opts);
        let response = self.call_converse(&body).await?;
        Ok(GenerationResponse {
            content: response.text(),
            // Converse echoes no model id, so report the one we addressed.
            model: self.model.clone(),
            finish_reason: response.stop_reason,
            usage: response.usage.map(TokenUsage::from),
        })
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        options: Option<GenerationOptions>,
    ) -> LlmResult<Value> {
        // The raw path has no Rust type to deserialize into, so synthesise a
        // schema-aware validator (shared with the OpenAI/Anthropic adapters): a
        // payload omitting a required field drives a corrective retry instead of
        // returning `Ok` and aborting the caller at deserialization.
        let validator = crate::schema::schema_required_validator(json_schema);
        self.structured_output_impl(messages, json_schema, options, Some(&validator))
            .await
    }

    async fn create_structured_output_with_messages_raw_validated(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        options: Option<GenerationOptions>,
        validator: StructuredOutputValidator<'_>,
    ) -> LlmResult<Value> {
        self.structured_output_impl(messages, json_schema, options, Some(validator))
            .await
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from(&self.model)
    }

    /// `false` — Converse streaming uses the binary `vnd.amazon.eventstream`
    /// framing, which is out of scope (plan §1.6).
    fn supports_streaming(&self) -> bool {
        false
    }

    fn supports_function_calling(&self) -> bool {
        true
    }

    fn max_context_length(&self) -> u32 {
        self.caps.max_input_tokens
    }

    /// The configured ceiling clamped by a listed model's documented output
    /// cap — the same bound [`effective_max_tokens`](Self::effective_max_tokens)
    /// applies per request. For an unlisted model, the ceiling alone.
    fn max_completion_tokens(&self) -> u32 {
        self.model_output_bound()
    }

    fn supports_vision(&self) -> bool {
        self.caps.supports_vision
    }

    /// Describe an image via Converse image content blocks.
    ///
    /// Plan §6.5: this **exceeds** Python parity, whose
    /// `BedrockAdapter.transcribe_image` raises `NotImplementedError`. Without
    /// it, a dataset containing an image would abort a whole cognify run under
    /// `LLM_PROVIDER=bedrock`.
    async fn transcribe_image(
        &self,
        image_bytes: &[u8],
        mime_type: &str,
        options: Option<GenerationOptions>,
    ) -> LlmResult<String> {
        use base64::Engine as _;

        // Normalised the same way `image_format_for_mime` normalises, so a
        // valid-but-oddly-cased `IMAGE/PNG` is not rejected here before the
        // helper below ever gets to map it.
        let normalised_mime = mime_type.trim().to_ascii_lowercase();
        if !normalised_mime.starts_with("image/") {
            return Err(LlmError::InvalidResponse(format!(
                "Expected image/* MIME type, got: {mime_type}"
            )));
        }
        let Some(format) = converse::image_format_for_mime(mime_type) else {
            return Err(LlmError::FeatureNotSupported(format!(
                "Bedrock Converse accepts png, jpeg, gif and webp images; got: {mime_type}"
            )));
        };
        if !self.caps.supports_vision {
            return Err(LlmError::FeatureNotSupported(format!(
                "Vision is not supported by Bedrock model: {}",
                self.model
            )));
        }

        let encoded = base64::engine::general_purpose::STANDARD.encode(image_bytes);
        // Clamp to the same effective budget as the chat path — the lesser of
        // the model's documented output cap and the configured
        // `llm_max_completion_tokens` ceiling. A caller passing a large
        // max_tokens against a model that caps lower would otherwise 400, and
        // would slip past an operator ceiling that bounds every other path.
        // Floored at 1 so a zero never 400s either.
        //
        // A caller who sets nothing keeps the 300-token vision default. Note the
        // asymmetry with the chat path above, which substitutes the *ceiling* for
        // an unset budget: 300 is a deliberate vision-specific floor, not the
        // configured ceiling. Since SDK-581 that also covers
        // `GenerationOptions::default()`, which no longer carries 16384 — so a
        // published-crate caller passing default options gets 300 here where it
        // used to get 16384. The only in-tree caller
        // (`cognee-ingestion`'s image loader) passes `None` and always took this
        // path.
        let max_tokens = options
            .as_ref()
            .and_then(|o| o.max_tokens)
            .unwrap_or(300)
            .min(self.model_output_bound())
            .max(1);

        // Built directly rather than via `base_request`, so `LLM_ARGS` do not
        // bleed into the description request (matching the other adapters).
        let body = json!({
            "messages": [converse::image_message(format, &encoded)],
            "inferenceConfig": { "maxTokens": max_tokens },
        });

        let response = self.call_converse(&body).await?;
        Ok(response.text())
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

    /// Offline construction: a bearer key short-circuits the credential ladder
    /// and an explicit region short-circuits the region chain, so nothing here
    /// touches the network or `~/.aws`.
    async fn adapter(model: &str) -> BedrockAdapter {
        let aws = AwsInputs {
            region: Some("eu-central-1".to_string()),
            ..AwsInputs::default()
        };
        BedrockAdapter::new(model, Some("bedrock-api-key"), None, &aws)
            .await
            .expect("adapter should build")
    }

    #[tokio::test]
    async fn invoke_routed_chat_models_are_rejected_at_construction() {
        let aws = AwsInputs {
            region: Some("us-east-1".to_string()),
            ..AwsInputs::default()
        };
        let error = BedrockAdapter::new("cohere.command-text-v14", Some("k"), None, &aws)
            .await
            .expect_err("an invoke-routed chat model is out of scope");
        assert!(
            matches!(error, LlmError::FeatureNotSupported(_)),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn an_absent_caller_budget_sends_the_configured_ceiling() {
        // `LLM_MAX_COMPLETION_TOKENS` bounds a call that passes no budget of
        // its own — cognify's graph extraction passes `max_tokens: None`. A
        // production run with the ceiling at 16384 still let a runaway
        // extraction emit 64000 tokens because `None` used to omit `maxTokens`.
        let sonnet = adapter("eu.anthropic.claude-sonnet-4-5-20250929-v1:0").await;
        assert_eq!(
            sonnet.effective_max_tokens(&GenerationOptions::default()),
            BedrockAdapter::DEFAULT_MAX_COMPLETION_TOKENS,
            "the default ceiling applies when the caller sets no budget",
        );
        let capped = adapter("eu.anthropic.claude-sonnet-4-5-20250929-v1:0")
            .await
            .with_max_completion_tokens(16_384);
        assert_eq!(
            capped.effective_max_tokens(&GenerationOptions::default()),
            16_384
        );
        // Still clamped by the model cap: nova-lite answers at most 10000.
        let nova = adapter("eu.amazon.nova-lite-v1:0").await;
        assert_eq!(
            nova.effective_max_tokens(&GenerationOptions::default()),
            10_000,
        );
        // An operator who wants the model's full budget raises the ceiling;
        // anything past the model cap is clamped to it.
        let full = adapter("eu.anthropic.claude-sonnet-4-5-20250929-v1:0")
            .await
            .with_max_completion_tokens(1_000_000);
        assert_eq!(
            full.effective_max_tokens(&GenerationOptions::default()),
            64_000
        );
        assert_eq!(full.effective_output_cap(), 64_000);
        assert_eq!(capped.effective_output_cap(), 16_384);
        // And the body actually carries it, on the plain-completion path too.
        let body = capped.base_request(&[Message::user("hi")], &GenerationOptions::default());
        assert_eq!(body["inferenceConfig"]["maxTokens"], 16_384);
    }

    #[tokio::test]
    async fn an_explicit_caller_budget_is_still_clamped() {
        // An explicit budget keeps every previous guarantee: bounded by the
        // configured ceiling, then by the model cap, and never zero.
        let nova = adapter("eu.amazon.nova-lite-v1:0").await;
        assert_eq!(
            nova.effective_max_tokens(&GenerationOptions {
                max_tokens: Some(50_000),
                ..Default::default()
            }),
            10_000,
            "clamped to the nova-lite model cap",
        );
        let capped = adapter("eu.anthropic.claude-sonnet-4-5-20250929-v1:0")
            .await
            .with_max_completion_tokens(2_000);
        assert_eq!(
            capped.effective_max_tokens(&GenerationOptions {
                max_tokens: Some(9_000),
                ..Default::default()
            }),
            2_000,
            "clamped to the configured ceiling",
        );
        let zeroed = adapter("eu.amazon.nova-lite-v1:0")
            .await
            .with_max_completion_tokens(0);
        assert_eq!(
            zeroed.effective_max_tokens(&GenerationOptions {
                max_tokens: Some(500),
                ..Default::default()
            }),
            1,
            "a zero ceiling must not 400 every request",
        );
    }

    #[tokio::test]
    async fn an_unlisted_model_sends_the_ceiling_not_the_fallback_cap() {
        // An unlisted model gets UNKNOWN_MODEL_CAPS (max_output_tokens 4096).
        // That guess must not clamp a no-budget call: cognify extraction would
        // be silently cut to 4096 tokens. The ceiling is the effective cap.
        let model = "converse/acme.some-future-model-v9:0";
        let unknown = adapter(model).await.with_max_completion_tokens(16_384);
        assert_eq!(
            unknown.caps(),
            caps::UNKNOWN_MODEL_CAPS,
            "{model} must be unlisted"
        );
        assert_eq!(unknown.listed_output_cap, None);
        assert_eq!(
            unknown.effective_max_tokens(&GenerationOptions::default()),
            16_384,
            "no budget: the configured ceiling, not the 4096 fallback",
        );
        assert_eq!(unknown.effective_output_cap(), 16_384);
        assert_eq!(Llm::max_completion_tokens(&unknown), 16_384);
        let body = unknown.base_request(&[Message::user("hi")], &GenerationOptions::default());
        assert_eq!(body["inferenceConfig"]["maxTokens"], 16_384);
        // A caller budget still applies, bounded by the ceiling.
        assert_eq!(
            unknown.effective_max_tokens(&GenerationOptions {
                max_tokens: Some(6_000),
                ..Default::default()
            }),
            6_000,
        );
        assert_eq!(
            unknown.effective_max_tokens(&GenerationOptions {
                max_tokens: Some(50_000),
                ..Default::default()
            }),
            16_384,
        );
    }

    #[tokio::test]
    async fn a_listed_model_below_the_ceiling_is_still_clamped_to_its_cap() {
        // Claude 3 Haiku is listed with a 4096 output cap. Unlike the unlisted
        // fallback, that cap is documented, so it still bounds the request.
        let haiku = adapter("anthropic.claude-3-haiku-20240307-v1:0")
            .await
            .with_max_completion_tokens(16_384);
        assert_eq!(haiku.listed_output_cap, Some(4_096));
        assert_eq!(
            haiku.effective_max_tokens(&GenerationOptions::default()),
            4_096
        );
        assert_eq!(haiku.effective_output_cap(), 4_096);
        assert_eq!(Llm::max_completion_tokens(&haiku), 4_096);
    }

    #[tokio::test]
    async fn base_request_folds_system_only_input_into_a_user_turn() {
        let adapter = adapter("eu.amazon.nova-lite-v1:0").await;
        let body = adapter.base_request(
            &[Message::system("be terse")],
            &GenerationOptions::default(),
        );
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"][0]["text"], "be terse");
        assert!(body.get("system").is_none());
    }

    #[tokio::test]
    async fn transcribe_image_rejects_non_image_and_unsupported_formats() {
        let adapter = adapter("eu.amazon.nova-lite-v1:0").await;
        let error = adapter
            .transcribe_image(b"not an image", "text/plain", None)
            .await
            .unwrap_err();
        assert!(matches!(error, LlmError::InvalidResponse(_)), "{error:?}");

        let error = adapter
            .transcribe_image(b"x", "image/tiff", None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, LlmError::FeatureNotSupported(_)),
            "{error:?}"
        );
    }

    // ── dispatch-wait deadline bound ────────────────────────────────────────
    //
    // The arithmetic is unit-tested on the pure `crate::retry::dispatch_budget`.
    // What only the loop can show is the interaction these two cover: a retry
    // whose backoff the top-of-loop guard clamped arrives at the dispatch wait
    // with its budget exactly spent, and must still *dispatch* while refusing to
    // *wait*. Those two halves pull in opposite directions, which is why both
    // are asserted here rather than left to the predicate.

    /// Answers every request with a Bedrock throttling error, counting calls.
    struct AlwaysThrottles {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl AlwaysThrottles {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl BedrockTransport for AlwaysThrottles {
        async fn post_json(
            &self,
            _url: &str,
            _body: Vec<u8>,
        ) -> LlmResult<aws::transport::BedrockHttpResponse> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(aws::transport::BedrockHttpResponse {
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                body: br#"{"message":"ThrottlingException"}"#.to_vec(),
            })
        }
    }

    /// An adapter that talks to `transport` and paces through `pacer`.
    async fn throttling_adapter(pacer: Pacer) -> (BedrockAdapter, Arc<AlwaysThrottles>) {
        let transport = AlwaysThrottles::new();
        let mut adapter = adapter("eu.amazon.nova-lite-v1:0")
            .await
            .with_pacer(Arc::new(pacer));
        adapter.transport = Arc::clone(&transport) as Arc<dyn BedrockTransport>;
        (adapter, transport)
    }

    /// The hole. A retry backoff clamped to the last of the budget leaves the
    /// attempt it slept for standing exactly on the deadline — and that attempt
    /// used to enter an *unbounded* pacing wait, so a 900s overload cooldown
    /// could be added on top of a ceiling already reached, and the 600s request
    /// after it on top of that.
    ///
    /// Against the unbounded wait this test does not merely fail, it hangs for
    /// the length of the bucket wait, which is why the call is wrapped.
    #[tokio::test]
    async fn a_clamped_retry_refuses_a_pacing_wait_it_has_no_budget_for() {
        // One request per hour, pacing forced on: the first attempt takes the
        // only token, and a second would have to sleep out the rest of the hour.
        let (adapter, transport) = throttling_adapter(Pacer::new(
            1,
            std::time::Duration::from_secs(3600),
            true,
            true,
        ))
        .await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            adapter.call_converse_before(&json!({"messages": []}), Some(deadline)),
        )
        .await
        .expect("must give up on the pacing wait, not serve out the hour")
        .expect_err("the provider only ever throttles");

        assert!(
            matches!(&error, LlmError::Timeout(message) if message.contains("waiting for dispatch")),
            "expected the dispatch-wait bound to report, got {error:?}",
        );
        assert_eq!(
            transport.calls(),
            1,
            "the clamped attempt must be abandoned before it opens a socket",
        );
    }

    /// The other half, and the reason the bound is a zero budget rather than an
    /// abort: the top-of-loop guard deliberately clamps its backoff and lets the
    /// attempt it slept for run, so with nothing to wait *for* that attempt must
    /// still reach the provider. Aborting it instead would delete the last
    /// attempt of every deadline-bounded call and make the clamp a sleep that
    /// buys nothing.
    #[tokio::test]
    async fn a_clamped_retry_still_dispatches_when_nothing_makes_it_wait() {
        // Pacing off and auto-reaction off, so the 429 opens no episode and the
        // bucket is never consulted — the fast path, which costs no time.
        let (adapter, transport) = throttling_adapter(Pacer::new(
            1,
            std::time::Duration::from_secs(3600),
            false,
            false,
        ))
        .await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            adapter.call_converse_before(&json!({"messages": []}), Some(deadline)),
        )
        .await
        .expect("an unpaced ladder cannot outlive its own budget by seconds")
        .expect_err("the provider only ever throttles");

        assert!(
            matches!(&error, LlmError::Timeout(message) if message.contains("spent mid-retry")),
            "expected the top-of-loop guard to end the ladder, got {error:?}",
        );
        assert_eq!(
            transport.calls(),
            2,
            "the attempt the clamped backoff slept for must still have been sent",
        );
    }
}
