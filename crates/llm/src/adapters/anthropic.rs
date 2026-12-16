//! Anthropic Messages API adapter (native, not OpenAI-compatible).
//!
//! The Anthropic Messages API differs structurally from the OpenAI chat API:
//! the system prompt is a top-level `system` field (not a `system` role inside
//! `messages`), roles are limited to `user`/`assistant`, `max_tokens` is
//! required, and structured output is produced via `tool_use` rather than
//! `response_format`. This adapter hoists system messages into `system`, maps
//! the remaining messages to content, and forces a single tool whose
//! `input_schema` is the response schema so the model returns the structured
//! object as the tool input.
//!
//! It reuses the shared [`Llm`] trait, the `Message` / `GenerationOptions` /
//! `GenerationResponse` types, and the [`LlmError`] enum, and mirrors the
//! transient-retry shape of [`crate::adapters::OpenAIAdapter`]. See issue #17
//! (Tier 2).

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cognee_utils::pacing::{Pacer, llm_pacer};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{debug, instrument, warn};

use crate::error::{LlmError, LlmResult};
use crate::llm_trait::{Llm, StructuredOutputValidator};
use crate::types::{GenerationOptions, GenerationResponse, Message, MessageRole, TokenUsage};

/// Native adapter for the Anthropic Messages API.
pub struct AnthropicAdapter {
    /// Dump every request/response body to stderr (`llm.debug_requests`).
    debug_requests: bool,
    model: String,
    api_key: String,
    base_url: String,
    anthropic_version: String,
    client: Client,
    structured_output_retries: usize,
    /// Minimum HTTP attempts before the request may fail (a floor, not a cap).
    network_retries: usize,
    /// Minimum elapsed time before the request may fail — the other half of
    /// Python's dual-floor stop condition.
    retry_min_elapsed: Duration,
    /// Wall-clock ceiling on **one logical structured-output call** — spanning
    /// every corrective re-ask and every transport retry inside them. `None`
    /// leaves the call unbounded.
    ///
    /// The same bound [`OpenAIAdapter`](crate::OpenAIAdapter) carries, and for
    /// the same reason: the reqwest client timeout is per-HTTP-request and
    /// composes into no aggregate, so `structured_output_retries` re-asks each
    /// running a transport ladder that keeps retrying for `retry_min_elapsed`
    /// multiply out well past an hour. It was unreachable from config on this
    /// adapter until SDK-624 — there was no setter to call — so
    /// `LLM_REQUEST_DEADLINE_SECONDS` silently did nothing here.
    ///
    /// Bounds *starting* work rather than cancelling it, so a request already on
    /// the wire when the budget expires still runs to its own timeout: the
    /// effective ceiling is `request_deadline + request_timeout`.
    request_deadline: Option<Duration>,
    /// Dispatch pacer; `None` leaves the adapter unpaced.
    pacer: Option<Arc<Pacer>>,
    /// Output-token ceiling (Python's `llm_max_completion_tokens`). The per-request
    /// `max_tokens` sent to Anthropic is `min(this, the model's documented cap)`.
    max_completion_tokens: u32,
    /// Extra request parameters merged into every Messages request body, lowered
    /// from `LLM_ARGS` (Python `llm_config.llm_args`). Empty = no-op. Explicit
    /// request keys always win, so this only fills gaps (e.g. `top_p`).
    extra_args: serde_json::Map<String, Value>,
    /// Temperature of an option-less call, replacing
    /// [`GenerationOptions::default`]'s `0.0` (the configured
    /// `llm_temperature`).
    default_temperature: Option<f32>,
}

impl AnthropicAdapter {
    /// Default Anthropic API base URL.
    pub const DEFAULT_BASE_URL: &'static str = "https://api.anthropic.com/v1";
    /// Default `anthropic-version` request header.
    pub const DEFAULT_ANTHROPIC_VERSION: &'static str = "2023-06-01";
    /// Default structured-output repair retries (Python instructor parity: 5).
    pub const DEFAULT_STRUCTURED_OUTPUT_RETRIES: usize = 5;
    /// Default transient-network retries.
    pub const DEFAULT_NETWORK_RETRIES: usize = 3;
    /// Default minimum retry window for transient failures — Python's
    /// `LLM_MIN_RETRY_SECONDS = 240` (`retry_config.py`).
    pub const DEFAULT_MIN_RETRY_ELAPSED: Duration = Duration::from_secs(240);
    /// Default per-HTTP-request timeout, aliasing the OpenAI adapter's so the
    /// two cannot drift. Was a bare `600` literal in `new` until SDK-624.
    pub const DEFAULT_REQUEST_TIMEOUT: Duration = crate::OpenAIAdapter::DEFAULT_REQUEST_TIMEOUT;
    /// Default TCP connect timeout, aliasing the OpenAI adapter's. `reqwest`
    /// applies none by default, so without it a black-holed connect burns the
    /// whole request timeout doing nothing.
    pub const DEFAULT_CONNECT_TIMEOUT: Duration = crate::OpenAIAdapter::DEFAULT_CONNECT_TIMEOUT;
    /// Default output-token ceiling, matching Python's `llm_max_completion_tokens`.
    /// The per-request value is clamped to the model's documented cap. Aliases the
    /// crate-wide [`crate::DEFAULT_MAX_COMPLETION_TOKENS`] so it moves in lockstep
    /// with the config and `GenerationOptions` defaults.
    pub const DEFAULT_MAX_COMPLETION_TOKENS: u32 = crate::DEFAULT_MAX_COMPLETION_TOKENS;

    /// Create a new Anthropic adapter.
    ///
    /// A leading litellm-style `anthropic/` model prefix is stripped for parity
    /// with the Python SDK. `base_url` defaults to the Anthropic API and has any
    /// trailing slash trimmed so request paths never double up.
    pub fn new(
        model: impl Into<String>,
        api_key: impl Into<String>,
        base_url: Option<String>,
    ) -> LlmResult<Self> {
        let client =
            Self::build_http_client(Self::DEFAULT_REQUEST_TIMEOUT, Self::DEFAULT_CONNECT_TIMEOUT)?;

        let model: String = model.into();
        let model = model
            .strip_prefix("anthropic/")
            .map(str::to_string)
            .unwrap_or(model);

        Ok(Self {
            debug_requests: false,
            model,
            api_key: api_key.into(),
            base_url: base_url
                .map(|u| u.trim_end_matches('/').to_string())
                .unwrap_or_else(|| Self::DEFAULT_BASE_URL.to_string()),
            anthropic_version: Self::DEFAULT_ANTHROPIC_VERSION.to_string(),
            client,
            structured_output_retries: Self::DEFAULT_STRUCTURED_OUTPUT_RETRIES,
            network_retries: Self::DEFAULT_NETWORK_RETRIES,
            retry_min_elapsed: Self::DEFAULT_MIN_RETRY_ELAPSED,
            request_deadline: None,
            pacer: None,
            max_completion_tokens: Self::DEFAULT_MAX_COMPLETION_TOKENS,
            extra_args: serde_json::Map::new(),
            default_temperature: None,
        })
    }

    /// Configure retry attempts for structured output extraction (floored at 1).
    pub fn with_structured_output_retries(mut self, retries: u32) -> Self {
        self.structured_output_retries = usize::try_from(retries).unwrap_or(usize::MAX).max(1);
        self
    }

    /// Configure transient network/server retry attempts.
    pub fn with_network_retries(mut self, retries: u32) -> Self {
        self.network_retries = usize::try_from(retries).unwrap_or(usize::MAX);
        self
    }

    /// Configure the minimum time transient failures are retried for.
    /// [`Duration::ZERO`] reduces the stop condition to a plain attempt cap.
    pub fn with_min_retry_elapsed(mut self, min_elapsed: Duration) -> Self {
        self.retry_min_elapsed = min_elapsed;
        self
    }

    /// Attach a dispatch pacer, overriding the process-wide one.
    pub fn with_pacer(mut self, pacer: Arc<Pacer>) -> Self {
        self.pacer = Some(pacer);
        self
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
        request_timeout: Duration,
        connect_timeout: Duration,
    ) -> LlmResult<Client> {
        let mut builder = Client::builder();
        if !request_timeout.is_zero() {
            builder = builder.timeout(request_timeout);
        }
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
    /// Rebuilds the client, which is why this is a builder rather than a setter:
    /// it is only sound before any request is in flight. On the (TLS-init-only)
    /// failure path the existing client is kept and a warning logged, so a
    /// misconfigured timeout degrades to the defaults rather than failing
    /// component construction — the same contract as
    /// [`OpenAIAdapter::with_http_timeouts`](crate::OpenAIAdapter::with_http_timeouts).
    #[must_use]
    pub fn with_http_timeouts(
        mut self,
        request_timeout: Duration,
        connect_timeout: Duration,
    ) -> Self {
        match Self::build_http_client(request_timeout, connect_timeout) {
            Ok(client) => self.client = client,
            Err(e) => warn!(
                error = %e,
                "failed to rebuild the Anthropic HTTP client with configured timeouts; \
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
    pub fn with_request_deadline(mut self, deadline: Option<Duration>) -> Self {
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
    fn deadline_exceeded(&self, started: Instant, next_stage: &str) -> Option<LlmError> {
        let deadline = self.request_deadline?;
        let elapsed = started.elapsed();
        if elapsed < deadline {
            return None;
        }
        Some(LlmError::Timeout(format!(
            "Anthropic structured output exceeded its {}s aggregate budget \
             (LLM_REQUEST_DEADLINE_SECONDS) after {:.0}s, before {next_stage}; raise the \
             budget, or lower LLM_MAX_RETRIES / LLM_MIN_RETRY_SECONDS so the retry \
             ladder fits inside it",
            deadline.as_secs(),
            elapsed.as_secs_f64(),
        )))
    }

    /// The stop condition for this adapter's transient-failure retries.
    fn retry_budget(&self) -> crate::retry::RetryBudget {
        crate::retry::RetryBudget::new(
            u32::try_from(self.network_retries).unwrap_or(u32::MAX),
            self.retry_min_elapsed,
        )
    }

    /// The pacer governing this adapter, falling back to the process-wide one.
    fn pacer(&self) -> Option<Arc<Pacer>> {
        self.pacer.clone().or_else(llm_pacer)
    }

    /// Set the output-token ceiling (wire from `llm_max_completion_tokens`). The
    /// per-request `max_tokens` is still clamped to the model's documented cap.
    pub fn with_max_completion_tokens(mut self, ceiling: u32) -> Self {
        self.max_completion_tokens = ceiling;
        self
    }

    /// Set extra request parameters (`LLM_ARGS` / Python `llm_config.llm_args`),
    /// merged into each Messages request body. Explicit keys the adapter sets
    /// (model / max_tokens / messages / tools / ...) always win; these only fill
    /// the gaps, matching Python's `{**self.llm_args, **kwargs}`.
    /// Dump every request and response body to stderr (`llm.debug_requests`).
    #[must_use]
    pub fn with_debug_requests(mut self, enabled: bool) -> Self {
        self.debug_requests = enabled;
        self
    }

    pub fn with_extra_args(mut self, args: serde_json::Map<String, Value>) -> Self {
        self.extra_args = args;
        self
    }

    /// Set the temperature of an option-less call, lowered from
    /// `llm_temperature`. `None` keeps [`GenerationOptions::default`]'s. A
    /// caller's own options win; options without a temperature get the
    /// configured one through [`with_extra_args`](Self::with_extra_args)
    /// (`LLM_ARGS`, which the factory folds it into).
    pub fn with_default_temperature(mut self, temperature: Option<f32>) -> Self {
        self.default_temperature = temperature;
        self
    }

    /// The options of a call: the caller's, or the defaults with the
    /// configured temperature.
    fn resolve_options(&self, options: Option<GenerationOptions>) -> GenerationOptions {
        options.unwrap_or_else(|| {
            let defaults = GenerationOptions::default();
            GenerationOptions {
                temperature: self.default_temperature.or(defaults.temperature),
                ..defaults
            }
        })
    }

    /// Documented output-token cap per Anthropic model family, mirroring the
    /// `litellm.model_cost[model]["max_tokens"]` lookup the Python adapter uses.
    ///
    /// Substring-matched **in order**, so a broader pattern must never precede a
    /// narrower one it would shadow (`claude-3` after `claude-3-5`; `opus-4`
    /// after `opus-4-5`). Adding a model is a data edit here rather than a new
    /// branch in the lookup.
    ///
    /// Note: this is a hand-maintained table and needs refreshing as Anthropic
    /// ships models. Sourcing it from a real caps dataset (litellm's
    /// `model_cost`) is the durable fix and belongs with the shared `llm::http`
    /// extraction follow-up.
    const MODEL_OUTPUT_CAPS: &'static [(&'static str, u32)] = &[
        // Claude 3.x
        ("claude-3-5", 8_192),
        ("claude-3.5", 8_192),
        ("claude-3-7", 64_000), // 3.7 Sonnet supports 64K extended output
        ("claude-3.7", 64_000),
        ("claude-3", 4_096), // Claude 3 opus / sonnet / haiku
        // Claude 4.x — narrower (point-release) patterns first.
        ("opus-4-5", 64_000),
        ("opus-4.5", 64_000),
        ("opus-4", 32_000), // Opus 4 / 4.1
        ("sonnet-4-6", 128_000),
        ("sonnet-4.6", 128_000),
        ("sonnet-4", 64_000), // Sonnet 4 / 4.5
        ("haiku-4", 64_000),
    ];

    /// Cap applied to models absent from [`MODEL_OUTPUT_CAPS`](Self::MODEL_OUTPUT_CAPS).
    ///
    /// Deliberately conservative: forwarding an operator-raised ceiling unclamped
    /// 400s whenever it exceeds the model's real limit (a terminal error), while
    /// clamping low only reduces the output budget. It does mean a newly released
    /// model under-budgets until the table above is refreshed.
    const UNKNOWN_MODEL_OUTPUT_CAP: u32 = 32_000;

    /// Documented maximum output tokens for `model`.
    ///
    /// Always returns a value, so the configured ceiling is clamped on every
    /// path: an operator-raised `llm_max_completion_tokens` can never be
    /// forwarded above a model's real cap and 400 the request.
    fn model_max_output_tokens(model: &str) -> u32 {
        let m = model.to_ascii_lowercase();
        match Self::MODEL_OUTPUT_CAPS
            .iter()
            .find(|(pattern, _)| m.contains(*pattern))
        {
            Some((_, cap)) => *cap,
            None => {
                // An unlisted model falls back to the conservative cap, which
                // under-budgets a model that actually supports more until
                // MODEL_OUTPUT_CAPS is refreshed. Surface it at debug level so the
                // under-budgeting is diagnosable rather than silent (no per-request
                // warn spam, but visible when tracing the LLM path).
                debug!(
                    model,
                    fallback_cap = Self::UNKNOWN_MODEL_OUTPUT_CAP,
                    "Anthropic model not in MODEL_OUTPUT_CAPS; using conservative output cap",
                );
                Self::UNKNOWN_MODEL_OUTPUT_CAP
            }
        }
    }

    /// The `max_tokens` to send: `min(caller value, configured ceiling, model cap)`.
    ///
    /// The configured ceiling (`llm_max_completion_tokens`) is an upper bound on
    /// *every* path, not only when the caller passes `None`, so a caller cannot
    /// silently bypass a lower operator-configured ceiling (an operator setting
    /// 4096 to cap cost must not still get 8192). Python treats
    /// `llm_max_completion_tokens` as the effective ceiling on all paths. The
    /// model cap is applied last so Anthropic never 400s on
    /// `max_tokens > model limit`.
    ///
    /// A caller who passes no budget of their own — `None`, which is also what
    /// `GenerationOptions::default()` now leaves in `max_tokens` (SDK-581) —
    /// takes the configured ceiling directly. Before SDK-581 the default carried
    /// `Some(16384)`, which clamped such callers to 16384 even when the operator
    /// had configured something larger; taking the ceiling is what this doc
    /// already claimed to do.
    // PARITY GAP (tracked, not fixed here): this still resolves an absent caller
    // budget to `self.max_completion_tokens`, so cognify's
    // `extraction_options()` — which passes `max_tokens: None` to mean "use the
    // model's full budget" — is clamped to the 16384 default ceiling. With
    // claude-sonnet-4-5 (64000 cap) that reproduces the Bedrock incident exactly:
    // extraction truncates at 16384, `effective_output_cap` equals the same
    // number so the truncation ladder has nothing to raise into, and
    // `RollbackScope::WholeRun` discards the run. Anthropic REQUIRES max_tokens
    // so it cannot simply be omitted the way Bedrock's now is — the fix is to
    // resolve an absent caller budget to the model cap instead of the ceiling,
    // which is a behaviour change worth its own change and its own tests.
    fn effective_max_tokens(&self, opts: &GenerationOptions) -> u32 {
        let requested = opts.max_tokens.map_or(self.max_completion_tokens, |v| {
            v.min(self.max_completion_tokens)
        });
        // Floor at 1: Anthropic requires max_tokens >= 1 and 400s on 0, so a
        // misconfigured `llm_max_completion_tokens=0` (the plain u32 parse accepts
        // it) must not hard-fail every call.
        requested
            .min(Self::model_max_output_tokens(&self.model))
            .max(1)
    }

    /// Split messages into the top-level `system` string and the `user`/
    /// `assistant` message list. Anthropic has no `system` role inside
    /// `messages`, so all system messages are concatenated into `system`.
    fn split_messages(messages: &[Message]) -> (String, Vec<Value>) {
        let mut system_parts: Vec<&str> = Vec::new();
        let mut converted: Vec<Value> = Vec::new();
        for m in messages {
            let role = match m.role {
                MessageRole::System => {
                    system_parts.push(m.content.as_str());
                    continue;
                }
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
            };
            converted.push(json!({ "role": role, "content": m.content }));
        }
        (system_parts.join("\n\n"), converted)
    }

    /// Prepare a schemars-generated schema for use as an Anthropic tool
    /// `input_schema`: drop the `$schema` meta key, which Anthropic does not
    /// expect on a tool schema.
    fn sanitize_tool_schema(schema: &Value) -> Value {
        let mut out = schema.clone();
        if let Some(obj) = out.as_object_mut() {
            obj.remove("$schema");
        }
        out
    }

    /// POST `request_body` to `/messages`, unbounded by any aggregate budget.
    ///
    /// The plain-completion entry point; the structured-output loop goes through
    /// [`call_api_before`](Self::call_api_before) so its re-asks share one
    /// deadline.
    async fn call_api(&self, request_body: &Value) -> LlmResult<AnthropicResponse> {
        self.call_api_before(request_body, None).await
    }

    /// POST `request_body` to `/messages` with the standard headers and a
    /// transient-retry loop with exponential backoff.
    ///
    /// `deadline` is the caller's aggregate budget as an absolute instant, so it
    /// already counts every wait this call has made and every earlier attempt in
    /// the same logical call. `None` leaves the ladder unbounded.
    #[instrument(
        name = "llm.api_call",
        level = "info",
        skip(self, request_body, deadline),
        fields(
            url = tracing::field::Empty,
            cognee.llm.model = self.model.as_str(),
            cognee.llm.provider = "anthropic",
        ),
    )]
    async fn call_api_before(
        &self,
        request_body: &Value,
        deadline: Option<Instant>,
    ) -> LlmResult<AnthropicResponse> {
        let url = format!("{}/messages", self.base_url);
        tracing::Span::current().record("url", url.as_str());
        let debug_enabled = self.debug_requests;
        if debug_enabled {
            let pretty = serde_json::to_string_pretty(request_body)
                .unwrap_or_else(|_| request_body.to_string());
            eprintln!("\n[COGNEE_DEBUG_LLM_REQUEST] POST {url}\n{pretty}\n");
        }

        let mut last_error = LlmError::NetworkError("No attempt made".to_string());

        let budget = self.retry_budget();
        let pacer = self.pacer();
        // Wall clock for the whole call: what the retry logs report, and the
        // base the retry floor is measured off once the in-flight queue waits
        // below are subtracted.
        let started = Instant::now();
        // Time this call has spent queued for an in-flight permit, subtracted
        // from the elapsed time handed to `RetryBudget::is_exhausted`.
        //
        // That predicate is `attempts >= min_attempts && elapsed >= min_elapsed`,
        // so a *larger* elapsed can only exhaust the budget earlier, and
        // `min_elapsed` (`LLM_NETWORK_RETRIES` / `LLM_MIN_RETRY_SECONDS`) is a
        // "keep retrying for at least this long" resilience guarantee rather
        // than a deadline. Charging queue time against the floor would only ever
        // cut the ladder short: with a 240s floor, a call that spent 300s
        // waiting for a permit would stop after its second attempt having done
        // no real retrying. `deadline` is the mechanism that bounds total time;
        // this floor is not.
        let mut queued_for_permit = Duration::ZERO;
        let mut retry_after: Option<Duration> = None;
        let mut attempt: u32 = 0;

        loop {
            debug!(attempt, "Anthropic API attempt");
            if attempt > 0 {
                // Shared jittered backoff (equal jitter, issue #19): a batch of
                // concurrent requests that all 429 at once must not retry in
                // lockstep and re-trip the limit. Same helper the OpenAI adapter uses.
                let backoff = crate::retry::retry_backoff(attempt);
                // A usable hint replaces the backoff outright, including when it
                // asks for less: the provider knows when its window resets.
                let mut delay = retry_after.take().unwrap_or(backoff);
                // The caller's aggregate budget outranks the retry ladder. Give
                // up rather than start an attempt that cannot finish inside it,
                // and never sleep past it — a 128s backoff against 5s of
                // remaining budget would otherwise blow the ceiling on its own.
                if let Some(deadline) = deadline {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(LlmError::Timeout(format!(
                            "Anthropic request abandoned after {:.0}s with {attempt} attempt(s): \
                             the call's aggregate budget (LLM_REQUEST_DEADLINE_SECONDS) was spent \
                             mid-retry; last error: {last_error}",
                            started.elapsed().as_secs_f64(),
                        )));
                    }
                    delay = delay.min(remaining);
                }
                warn!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    error = %last_error,
                    "Anthropic request failed, retrying",
                );
                tokio::time::sleep(delay).await;
            }

            // How long this attempt may spend waiting to be dispatched — see
            // `crate::retry::dispatch_budget`, and the OpenAI adapter for the
            // same three bounded waits in the same order.
            let dispatch_budget =
                || crate::retry::dispatch_budget(attempt, deadline, Instant::now());

            // Inside the loop — see the OpenAI adapter and `cognee_utils::pacing`
            // for why admission is per attempt. This one runs before the queue
            // below because it is the only admission that can pace a caller
            // without an in-flight permit in hand.
            let paced_before_queue = match pacer.as_deref() {
                Some(pacer) => match pacer.admit_within(dispatch_budget()).await {
                    Some(paced) => paced,
                    None => {
                        return Err(crate::retry::dispatch_budget_spent(
                            "Anthropic",
                            started.elapsed(),
                            attempt,
                            &last_error,
                        ));
                    }
                },
                None => false,
            };

            // See the identical acquisition in the OpenAI adapter: transport-level
            // concurrency ceiling, taken *after* admission and released at the end
            // of the iteration so a permit only ever covers a live socket.
            let permit_queue_started = Instant::now();
            let _in_flight =
                match crate::in_flight::acquire_in_flight_within(dispatch_budget()).await {
                    Ok(permit) => permit,
                    Err(_) => {
                        return Err(crate::retry::dispatch_budget_spent(
                            "Anthropic",
                            started.elapsed(),
                            attempt,
                            &last_error,
                        ));
                    }
                };
            queued_for_permit += permit_queue_started.elapsed();

            // Re-gate immediately before the send: an episode can open while this
            // caller sits in the queue, and without this every caller that
            // cleared the fast path together would still fire one unpaced send at
            // a provider that has just reported overload. Skipped when the
            // admission above already paced this attempt, so an attempt never
            // spends two tokens. See the OpenAI adapter for the full rationale.
            if !paced_before_queue
                && let Some(pacer) = pacer.as_deref()
                && pacer.admit_within(dispatch_budget()).await.is_none()
            {
                return Err(crate::retry::dispatch_budget_spent(
                    "Anthropic",
                    started.elapsed(),
                    attempt,
                    &last_error,
                ));
            }

            attempt += 1;

            let response = match self
                .client
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", &self.anthropic_version)
                .header("content-type", "application/json")
                .json(request_body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    if e.is_timeout()
                        && let Some(pacer) = pacer.as_deref()
                    {
                        pacer.record_overload("timeout");
                    }
                    last_error = LlmError::NetworkError(e.to_string());
                    if budget
                        .is_exhausted(attempt, started.elapsed().saturating_sub(queued_for_permit))
                    {
                        break;
                    }
                    continue;
                }
            };

            let status = response.status();
            if !status.is_success() {
                let code = status.as_u16();
                let hint = crate::retry::retry_after_hint(response.headers());
                if let Some(reason) = crate::retry::overload_reason(code)
                    && let Some(pacer) = pacer.as_deref()
                {
                    pacer.record_overload(reason);
                }

                let error_body = response
                    .text()
                    .await
                    .unwrap_or_else(|_| "Unknown error".to_string());

                // Anthropic reports an exhausted prepaid balance as a 429; no
                // wait can fix it. Same classification as Python's terminal
                // quota patterns.
                let quota_exhausted =
                    code == 429 && crate::retry::is_quota_or_billing_error(&error_body);

                let err = match code {
                    401 => LlmError::AuthenticationError(error_body),
                    402 => LlmError::PaymentRequired(error_body),
                    429 if quota_exhausted => LlmError::PaymentRequired(error_body),
                    429 => LlmError::RateLimitExceeded(error_body),
                    400 => LlmError::InvalidResponse(format!("Bad request: {error_body}")),
                    404 => LlmError::ModelNotFound(error_body),
                    _ => LlmError::ApiError(format!("HTTP {status}: {error_body}")),
                };
                // Non-retryable: bad request, auth, billing, unknown model, or
                // quota exhaustion. 402 mirrors Python, whose retry policy also
                // excludes LLMPaymentRequiredError: retrying a billing failure
                // can never succeed, it just burns the budget.
                if matches!(code, 400..=402 | 404) || quota_exhausted {
                    return Err(err);
                }
                retry_after = hint;
                last_error = err;
                if budget.is_exhausted(attempt, started.elapsed().saturating_sub(queued_for_permit))
                {
                    break;
                }
                continue;
            }

            let body = response.text().await.map_err(|e| {
                LlmError::DeserializationError(format!("Failed to read response body: {e}"))
            })?;
            if debug_enabled {
                eprintln!("\n[COGNEE_DEBUG_LLM_RESPONSE] POST {url}\n{body}\n");
            }
            return serde_json::from_str::<AnthropicResponse>(&body).map_err(|e| {
                LlmError::DeserializationError(format!(
                    "Failed to parse response: {e}. Raw body: {body}"
                ))
            });
        }

        Err(LlmError::MaxRetriesExceeded(format!(
            "Anthropic request failed after {} attempt(s) over {:.1}s: {}",
            attempt,
            started.elapsed().as_secs_f64(),
            last_error
        )))
    }

    /// Build the base request body shared by completion and structured output.
    fn base_request(&self, messages: &[Message], opts: &GenerationOptions) -> Value {
        let (system, converted) = Self::split_messages(messages);
        // Anthropic requires at least one user/assistant message. When the caller
        // passes only system messages, hoisting leaves `converted` empty and the
        // API 400s on an empty `messages` array. Fold the system text into a
        // single user turn instead (the OpenAI backend tolerates system-only
        // input), so the public methods don't hard-fail on it.
        let (system, converted) = if converted.is_empty() && !system.is_empty() {
            (
                String::new(),
                vec![json!({ "role": "user", "content": system })],
            )
        } else {
            (system, converted)
        };
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.effective_max_tokens(opts),
            "messages": converted,
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if let Some(temp) = opts.temperature {
            body["temperature"] = json!(temp);
        }
        // Merge LLM_ARGS (Python `{**self.llm_args, **kwargs}`): the explicit keys
        // above always win, so extra_args only fills gaps (e.g. `top_p`). Scoped
        // to the chat/structured path — the vision request builds its own body.
        if let Some(obj) = body.as_object_mut() {
            for (k, v) in &self.extra_args {
                obj.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        body
    }

    /// Append a corrective instruction to the last user turn so the next attempt
    /// carries the failure reason. Thin wrapper over the shared
    /// [`crate::schema::append_corrective_instruction`] naming the forced tool as
    /// Anthropic addresses it (`tool_use`). `tool_name` is the tool the request
    /// forces.
    fn append_corrective_instruction(body: &mut Value, reason: Option<&str>, tool_name: &str) {
        crate::schema::append_corrective_instruction(body, reason, tool_name, "tool");
    }

    /// Shared structured-output loop with instructor-style corrective retries.
    ///
    /// A present-but-unusable tool input (fails `validator`, or was truncated at
    /// `max_tokens` so the object is incomplete) is re-asked with the reason in
    /// context, rather than returned as `Ok` — which would abort the caller at
    /// deserialization. Terminal provider errors short-circuit instead of burning
    /// the retry budget.
    async fn structured_output_impl(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        options: Option<GenerationOptions>,
        validator: Option<StructuredOutputValidator<'_>>,
    ) -> LlmResult<Value> {
        let opts = self.resolve_options(options);
        let mut body = self.base_request(&messages, &opts);
        let tool_name = crate::schema::schema_name(json_schema);
        body["tools"] = json!([{
            "name": tool_name,
            "description": "Return the extracted data in the required schema.",
            "input_schema": Self::sanitize_tool_schema(json_schema),
        }]);
        // Force the model to call exactly this tool, so its `input` is the answer.
        body["tool_choice"] = json!({ "type": "tool", "name": tool_name });

        let mut last_error =
            LlmError::InvalidResponse("No structured-output attempt made".to_string());
        // Set only by the truncation branch, so the retry log can distinguish an
        // expensive truncation loop from a routine corrective re-ask.
        let mut truncation_retry = false;

        // Start of the aggregate budget. Every re-ask and transport retry below
        // is measured against this one instant, because the thing that needs
        // bounding is the *logical* call: no individual HTTP request in a
        // 45-minute extraction was itself slow.
        let call_started = Instant::now();
        // Absolute form of the budget, threaded into every transport call below
        // so the retry ladder inside an attempt is bounded by it too, not just
        // the gaps between attempts.
        let call_deadline = self.request_deadline.map(|d| call_started + d);

        for attempt in 0..self.structured_output_retries {
            if attempt > 0 {
                // Back off between corrective re-asks. `call_api`'s ladder only
                // covers transport retries inside a single attempt, so without
                // this the outer loop would re-ask immediately (Python waits
                // between structured retries via `wait_exponential_jitter`).
                let mut delay = crate::retry::retry_backoff(attempt as u32);
                // Never sleep past the aggregate budget: a 128s backoff against
                // 5s of remaining budget would blow the ceiling on its own. The
                // check below then abandons rather than paying for a re-ask the
                // budget can no longer cover.
                if let Some(deadline) = call_deadline {
                    delay = delay.min(deadline.saturating_duration_since(Instant::now()));
                }
                // `warn` only for a truncation re-ask: that one costs a full
                // generation plus this backoff, and a loop of them is what makes a
                // cognify stall for minutes with nothing at the default INFO level
                // to explain it. A validator- or parse-driven repair is routine —
                // this loop runs once per chunk — so those stay at `debug`.
                // No provider payload is rendered in either: the adapter's error
                // variants can embed a raw response body.
                if truncation_retry {
                    warn!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        max_tokens = body["max_tokens"].as_u64().unwrap_or(0),
                        "retrying Anthropic structured output after a truncated answer",
                    );
                } else {
                    debug!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        "retrying Anthropic structured output",
                    );
                }
                tokio::time::sleep(delay).await;
            }
            // Aggregate budget check at the head of the attempt — after the
            // backoff above, so a sleep that consumed the rest of the budget
            // aborts here rather than buying one more full generation, and
            // placed inside the loop rather than only between modes so a long
            // transport ladder inside one attempt is bounded too.
            if let Some(e) = self.deadline_exceeded(call_started, "another re-ask") {
                return Err(e);
            }
            // Cleared per attempt: the flag describes the attempt that just
            // failed, so leaving it latched would label a later validator-driven
            // re-ask as a truncation.
            truncation_retry = false;

            match self.call_api_before(&body, call_deadline).await {
                Ok(response) => {
                    // `stop_reason == "max_tokens"` means the answer was cut off
                    // mid-flight, and it is classified *before* the tool input is
                    // inspected because a cut-off answer arrives in one of two
                    // disguises and neither is self-describing: usually a present
                    // but incomplete `tool_use.input`, and sometimes no
                    // `tool_use` block at all, when the budget was spent on
                    // thinking or text before the tool call began. Testing
                    // truncation only on a *present* input let the second disguise
                    // fall through to the "did not contain the forced tool_use
                    // block" arm, which re-asks at the SAME max_tokens — and so
                    // truncates at the same point every attempt until
                    // MaxRetriesExceeded, a full generation plus a backoff each
                    // time.
                    if response.stop_reason.as_deref() == Some("max_tokens") {
                        truncation_retry = true;
                        // Match the Python reference (instructor), which rejects a
                        // length-truncated structured response outright — before
                        // validation — rather than returning a partial object: a
                        // shallow top-level check cannot tell a complete object that
                        // finished at the budget from one whose nested list/string
                        // was cut off. Re-asking with the SAME budget would truncate
                        // again at the same point, so raise it toward the effective
                        // output budget for the next attempt. That budget is the
                        // model cap bounded by the configured
                        // `llm_max_completion_tokens` ceiling: `effective_max_tokens`
                        // documents the ceiling as an upper bound on *every* path, so
                        // the retry must not exceed it — matching the Python
                        // reference, which caps every path at
                        // `llm_max_completion_tokens` and never raises the budget on
                        // truncation. If we are already at that effective cap a larger
                        // budget is not allowed, so fail terminally rather than re-ask
                        // until MaxRetriesExceeded (a truncation under a binding cost
                        // ceiling is unrecoverable by design).
                        let effective_cap = Self::model_max_output_tokens(&self.model)
                            .min(self.max_completion_tokens)
                            .max(1);
                        let current = body["max_tokens"].as_u64().unwrap_or(0) as u32;
                        if current >= effective_cap {
                            return Err(LlmError::InvalidResponse(format!(
                                "Anthropic structured output was truncated at the effective \
                                 {effective_cap}-token output budget (the lesser of the \
                                 llm_max_completion_tokens ceiling and the model cap) and \
                                 cannot be completed within that budget"
                            )));
                        }
                        body["max_tokens"] = json!(effective_cap);
                        let reason = "the previous answer was cut off at max_tokens before \
                                      the object was complete";
                        last_error = LlmError::InvalidResponse(format!(
                            "Anthropic structured output truncated: {reason}"
                        ));
                        Self::append_corrective_instruction(&mut body, Some(reason), tool_name);
                        // Explicit, because the tool-input match below must stay
                        // unreachable for a truncated response however complete
                        // the partial object happens to look.
                        continue;
                    }

                    match response.tool_input(tool_name) {
                        Some(input) => match validator.map(|v| v(&input)) {
                            None | Some(Ok(())) => return Ok(input),
                            Some(Err(reason)) => {
                                last_error = LlmError::InvalidResponse(format!(
                                    "Anthropic tool input failed validation: {reason}"
                                ));
                                Self::append_corrective_instruction(
                                    &mut body,
                                    Some(&reason),
                                    tool_name,
                                );
                            }
                        },
                        None => {
                            last_error = LlmError::InvalidResponse(
                                "Anthropic response did not contain the forced tool_use block"
                                    .to_string(),
                            );
                            Self::append_corrective_instruction(&mut body, None, tool_name);
                        }
                    }
                }
                // Terminal: retrying cannot fix auth / billing / unknown-model,
                // and `call_api` has already exhausted its own transport ladder
                // when it returns MaxRetriesExceeded — re-entering it would
                // restart backoff at attempt 0 and hammer a failing endpoint. A
                // 400 stays retryable (Python's tenacity excludes only
                // 401/402/404), which is also the "model rejected the schema"
                // repair case.
                Err(
                    e @ (LlmError::AuthenticationError(_)
                    | LlmError::PaymentRequired(_)
                    | LlmError::ModelNotFound(_)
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
                // A retryable error reaching here is a raw API 400 (InvalidResponse):
                // 429/5xx/network all exhaust inside `call_api` to the terminal
                // MaxRetriesExceeded above. Retrying 400 is Python-faithful
                // (tenacity excludes only 401/402/404), but re-POSTing an identical
                // body just fails the same way — so append the reason so the next
                // attempt differs, the way instructor always reasks with changed
                // content.
                Err(e) => {
                    Self::append_corrective_instruction(
                        &mut body,
                        Some(&e.to_string()),
                        tool_name,
                    );
                    last_error = e;
                }
            }
        }

        Err(LlmError::MaxRetriesExceeded(format!(
            "Anthropic structured output failed after {} attempt(s): {}",
            self.structured_output_retries, last_error
        )))
    }
}

#[async_trait]
impl Llm for AnthropicAdapter {
    async fn generate(
        &self,
        messages: Vec<Message>,
        options: Option<GenerationOptions>,
    ) -> LlmResult<GenerationResponse> {
        let opts = self.resolve_options(options);
        let mut body = self.base_request(&messages, &opts);
        if let Some(stop) = opts.stop.as_ref()
            && !stop.is_empty()
        {
            body["stop_sequences"] = json!(stop);
        }

        let response = self.call_api(&body).await?;
        Ok(GenerationResponse {
            content: response.text(),
            model: response.model,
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
        // schema-aware validator (shared with the OpenAI adapter): a tool input
        // that omits a required field drives a corrective retry instead of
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

    fn supports_function_calling(&self) -> bool {
        true
    }

    fn supports_vision(&self) -> bool {
        true
    }

    fn max_context_length(&self) -> u32 {
        // Claude 3+ models all support at least a 200k-token context window.
        200_000
    }

    /// The configured ceiling clamped by the model's documented output cap —
    /// the same `min` [`effective_max_tokens`](Self::effective_max_tokens)
    /// applies per request, and Python's `min(model_max, user_max)` in
    /// `get_max_chunk_tokens()`.
    fn max_completion_tokens(&self) -> u32 {
        self.max_completion_tokens
            .min(Self::model_max_output_tokens(&self.model))
    }

    /// Describe an image via the Messages API. Claude 3+/4 are vision-capable, so
    /// (unlike ollama/mistral/gemini) this is a real override rather than the
    /// trait's `FeatureNotSupported` default — otherwise a dataset containing an
    /// image would abort the whole cognify run under `LLM_PROVIDER=anthropic`.
    async fn transcribe_image(
        &self,
        image_bytes: &[u8],
        mime_type: &str,
        options: Option<GenerationOptions>,
    ) -> LlmResult<String> {
        use base64::Engine as _;

        if !mime_type.starts_with("image/") {
            return Err(LlmError::InvalidResponse(format!(
                "Expected image/* MIME type, got: {mime_type}"
            )));
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(image_bytes);
        // Clamp to the model's documented output cap, like the chat path's
        // `effective_max_tokens`. A caller supplying a large max_tokens (16384,
        // say) on a model whose cap is lower (e.g. Claude 3.5 at 8192) would
        // otherwise 400 the vision request. Floored at 1 so a zero never 400s
        // either. A caller who sets nothing keeps the 300-token vision default.
        let max_tokens = options
            .as_ref()
            .and_then(|o| o.max_tokens)
            .unwrap_or(300)
            .min(Self::model_max_output_tokens(&self.model))
            .max(1);

        // Anthropic vision uses a base64 `image` content block (not OpenAI's
        // `image_url`). Built directly, not via `base_request`, so `LLM_ARGS` do
        // not bleed into the description request (matching the OpenAI adapter).
        let request_body = json!({
            "model": self.model,
            "max_tokens": max_tokens,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "What's in this image?" },
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": mime_type,
                            "data": b64,
                        }
                    }
                ]
            }],
        });

        let response = self.call_api(&request_body).await?;
        Ok(response.text())
    }
}

/// Parsed Anthropic Messages response. `content` is kept as raw blocks so both
/// `text` and `tool_use` block types are handled without an exhaustive enum.
#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    #[serde(default)]
    model: String,
    #[serde(default)]
    content: Vec<Value>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<AnthropicUsage>,
}

impl AnthropicResponse {
    /// Concatenate the text of every `text` content block.
    fn text(&self) -> String {
        self.content
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("")
    }

    /// Return the `input` of the first `tool_use` block named `tool_name`.
    fn tool_input(&self, tool_name: &str) -> Option<Value> {
        self.content.iter().find_map(|b| {
            let is_tool = b.get("type").and_then(Value::as_str) == Some("tool_use")
                && b.get("name").and_then(Value::as_str) == Some(tool_name);
            is_tool.then(|| b.get("input").cloned()).flatten()
        })
    }
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
}

impl From<AnthropicUsage> for TokenUsage {
    fn from(u: AnthropicUsage) -> Self {
        TokenUsage {
            prompt_tokens: u.input_tokens,
            completion_tokens: u.output_tokens,
            total_tokens: u.input_tokens.saturating_add(u.output_tokens),
        }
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

    #[test]
    fn new_strips_anthropic_prefix_and_normalizes_base_url() {
        let adapter = AnthropicAdapter::new(
            "anthropic/claude-3-5-sonnet-20241022",
            "sk-ant-test",
            Some("https://api.anthropic.com/v1/".to_string()),
        )
        .expect("adapter should build");
        assert_eq!(adapter.model(), "claude-3-5-sonnet-20241022");
        assert_eq!(adapter.base_url, "https://api.anthropic.com/v1");
    }

    #[test]
    fn max_tokens_is_clamped_to_the_model_output_cap() {
        // Claude 3.5 Sonnet caps output at 8192.
        let sonnet = AnthropicAdapter::new("claude-3-5-sonnet-20241022", "k", None).unwrap();

        // Default options carry no budget since SDK-581, so this resolves to the
        // configured ceiling (16384) and must then clamp to 8192 (the model cap),
        // not send 16384 (which 400s) nor a hard 4096.
        assert_eq!(
            sonnet.effective_max_tokens(&GenerationOptions::default()),
            8192
        );
        // An explicit "use the budget" (max_tokens: None) also resolves to the
        // clamped ceiling, not a truncating 4096.
        let unset = GenerationOptions {
            max_tokens: None,
            ..Default::default()
        };
        assert_eq!(sonnet.effective_max_tokens(&unset), 8192);

        // Claude 3 (opus/sonnet/haiku) caps at 4096.
        let opus3 = AnthropicAdapter::new("claude-3-opus-20240229", "k", None).unwrap();
        assert_eq!(
            opus3.effective_max_tokens(&GenerationOptions::default()),
            4096
        );

        // Claude Sonnet 4 caps at 64k, so the default 16384 ceiling passes under it.
        let sonnet4 = AnthropicAdapter::new("claude-sonnet-4-20250514", "k", None).unwrap();
        assert_eq!(
            sonnet4.effective_max_tokens(&GenerationOptions::default()),
            16384
        );
        // A ceiling raised above a model's cap must clamp, not 400. Claude Opus 4
        // caps at 32k: a 40k ceiling clamps to 32k (the regression for the 4.x
        // family — an unclamped passthrough here 400s every request).
        let opus4 = AnthropicAdapter::new("claude-opus-4-20250514", "k", None)
            .unwrap()
            .with_max_completion_tokens(40_000);
        assert_eq!(opus4.effective_max_tokens(&unset), 32_000);
        // Claude Sonnet 4 caps at 64k, so a 40k ceiling is honoured under it.
        let sonnet4_hi = AnthropicAdapter::new("claude-sonnet-4-20250514", "k", None)
            .unwrap()
            .with_max_completion_tokens(40_000);
        assert_eq!(sonnet4_hi.effective_max_tokens(&unset), 40_000);
        // An unknown / future model clamps to the conservative 32k floor.
        let unknown = AnthropicAdapter::new("claude-something-future", "k", None)
            .unwrap()
            .with_max_completion_tokens(40_000);
        assert_eq!(unknown.effective_max_tokens(&unset), 32_000);

        // An explicit ceiling below the model cap is honoured (min wins).
        let capped = AnthropicAdapter::new("claude-3-5-sonnet-20241022", "k", None)
            .unwrap()
            .with_max_completion_tokens(2000);
        assert_eq!(capped.effective_max_tokens(&unset), 2000);
        // ...and it is an upper bound on the default-options path too, not only
        // when the caller passes None. Since SDK-581
        // GenerationOptions::default() carries no budget either, so both
        // spellings take the configured ceiling and neither can bypass it.
        assert_eq!(
            capped.effective_max_tokens(&GenerationOptions::default()),
            2000
        );
    }

    #[test]
    fn model_caps_table_is_ordered_so_broad_patterns_do_not_shadow_narrow_ones() {
        // The table is substring-matched in order, so `claude-3` must not shadow
        // `claude-3-5`/`claude-3-7`, and `opus-4`/`sonnet-4` must not shadow their
        // point releases. This pins that ordering.
        assert_eq!(
            AnthropicAdapter::model_max_output_tokens("claude-3-opus-20240229"),
            4_096
        );
        assert_eq!(
            AnthropicAdapter::model_max_output_tokens("claude-3-5-sonnet-20241022"),
            8_192
        );
        // 3.7 Sonnet supports 64K extended output, not the 3.5 8192.
        assert_eq!(
            AnthropicAdapter::model_max_output_tokens("claude-3-7-sonnet-latest"),
            64_000
        );
        assert_eq!(
            AnthropicAdapter::model_max_output_tokens("claude-opus-4-20250514"),
            32_000
        );
        assert_eq!(
            AnthropicAdapter::model_max_output_tokens("claude-opus-4-5-20251101"),
            64_000
        );
        assert_eq!(
            AnthropicAdapter::model_max_output_tokens("claude-sonnet-4-20250514"),
            64_000
        );
        assert_eq!(
            AnthropicAdapter::model_max_output_tokens("claude-sonnet-4-6-latest"),
            128_000
        );
        // Unknown / future models fall back to the conservative cap.
        assert_eq!(
            AnthropicAdapter::model_max_output_tokens("claude-something-future"),
            AnthropicAdapter::UNKNOWN_MODEL_OUTPUT_CAP
        );
    }

    #[test]
    fn base_request_folds_system_only_into_a_user_turn() {
        // A system-only message list must not send Anthropic an empty `messages`
        // array (a terminal 400); the system text becomes a single user turn.
        let adapter = AnthropicAdapter::new("claude-3-5-sonnet-20241022", "k", None).unwrap();
        let body = adapter.base_request(
            &[Message::system("be terse")],
            &GenerationOptions::default(),
        );
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages.len(),
            1,
            "system-only input must not send empty messages"
        );
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "be terse");
        assert!(
            body.get("system").is_none(),
            "system text was folded into the user turn, so no top-level system field"
        );
    }

    #[test]
    fn extra_args_fill_gaps_but_explicit_keys_win() {
        let extra = json!({ "top_p": 0.5, "max_tokens": 99 });
        let adapter = AnthropicAdapter::new("claude-3-5-sonnet-20241022", "k", None)
            .unwrap()
            .with_extra_args(extra.as_object().unwrap().clone());
        let body = adapter.base_request(&[Message::user("hi")], &GenerationOptions::default());
        // `top_p` is not set by the adapter, so LLM_ARGS fills that gap.
        assert_eq!(body["top_p"], json!(0.5));
        // `max_tokens` IS set by the adapter, so the explicit value wins over
        // LLM_ARGS (Python `{**llm_args, **kwargs}`).
        assert_ne!(body["max_tokens"], json!(99));
    }

    #[test]
    fn effective_max_tokens_floors_at_one() {
        let unset = GenerationOptions {
            max_tokens: None,
            ..Default::default()
        };
        let zeroed = AnthropicAdapter::new("claude-3-5-sonnet-20241022", "k", None)
            .unwrap()
            .with_max_completion_tokens(0);
        assert_eq!(zeroed.effective_max_tokens(&unset), 1);
    }

    #[test]
    fn corrective_instruction_appends_user_turn_when_last_is_assistant() {
        // A no-op here would silently drop the correction; a new user turn is added.
        let mut body = json!({ "messages": [{ "role": "assistant", "content": "prior" }] });
        AnthropicAdapter::append_corrective_instruction(
            &mut body,
            Some("missing field `x`"),
            "Person",
        );
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "a new user turn must carry the correction");
        assert_eq!(msgs[1]["role"], "user");
        assert!(
            msgs[1]["content"]
                .as_str()
                .unwrap()
                .contains("missing field `x`")
        );
    }

    #[tokio::test]
    async fn transcribe_image_rejects_non_image_mime() {
        let adapter = AnthropicAdapter::new("claude-3-5-sonnet-20241022", "k", None).unwrap();
        let err = adapter
            .transcribe_image(b"not an image", "text/plain", None)
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::InvalidResponse(_)));
    }

    #[test]
    fn split_messages_hoists_system_and_maps_roles() {
        let (system, converted) = AnthropicAdapter::split_messages(&[
            Message::system("be terse"),
            Message::user("hello"),
            Message::assistant("hi"),
            Message::system("and helpful"),
        ]);
        assert_eq!(system, "be terse\n\nand helpful");
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0]["role"], "user");
        assert_eq!(converted[0]["content"], "hello");
        assert_eq!(converted[1]["role"], "assistant");
    }

    #[test]
    fn sanitize_tool_schema_drops_schema_meta_key() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": { "name": { "type": "string" } },
            "required": ["name"]
        });
        let out = AnthropicAdapter::sanitize_tool_schema(&schema);
        assert!(out.get("$schema").is_none());
        assert_eq!(out["type"], "object");
        assert_eq!(out["required"], json!(["name"]));
    }

    #[test]
    fn response_extracts_text_blocks() {
        let response: AnthropicResponse = serde_json::from_value(json!({
            "model": "claude-3-5-sonnet-20241022",
            "content": [
                { "type": "text", "text": "Hello " },
                { "type": "text", "text": "world" }
            ],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 10, "output_tokens": 3 }
        }))
        .unwrap();
        assert_eq!(response.text(), "Hello world");
        let usage = TokenUsage::from(response.usage.unwrap());
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 3);
        assert_eq!(usage.total_tokens, 13);
    }

    #[test]
    fn response_extracts_forced_tool_input() {
        let response: AnthropicResponse = serde_json::from_value(json!({
            "model": "claude-3-5-sonnet-20241022",
            "content": [
                { "type": "text", "text": "ignored preamble" },
                {
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": crate::schema::FALLBACK_SCHEMA_NAME,
                    "input": { "name": "Ada", "age": 36 }
                }
            ],
            "stop_reason": "tool_use"
        }))
        .unwrap();
        let input = response
            .tool_input(crate::schema::FALLBACK_SCHEMA_NAME)
            .unwrap();
        assert_eq!(input["name"], "Ada");
        assert_eq!(input["age"], 36);
        assert!(response.tool_input("other_tool").is_none());
    }
}
