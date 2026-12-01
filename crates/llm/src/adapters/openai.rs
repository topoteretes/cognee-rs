//! OpenAI API adapter with structured-output support.
//!
//! By default this adapter asks for structured output with constrained
//! decoding, `response_format: {"type": "json_schema", …, "strict": true}`,
//! using JSON schemas derived from Rust types. When an endpoint refuses that
//! shape or answers it unusably, it falls back to a cascade: OpenAI tool
//! calling (`tools` + `tool_choice`), then legacy function calling, then JSON
//! mode, for older OpenAI-compatible servers. See
//! [`crate::types::StructuredOutputMode`] and [`JsonSchemaMemo`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cognee_utils::pacing::{Pacer, llm_pacer};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{debug, instrument, warn};

#[allow(unused_imports)]
use cognee_utils::tracing_keys::{COGNEE_LLM_MODEL, COGNEE_LLM_PROVIDER};

use crate::error::{LlmError, LlmResult};
use crate::llm_trait::{Llm, StructuredOutputValidator};
use crate::token_sink::DeltaSink;
use crate::transcriber::{Transcriber, TranscriptionOutput, validate_audio_format};
use crate::types::{
    GenerationOptions, GenerationResponse, Message, MessageRole, StructuredOutputMode, TokenUsage,
};

/// OpenAI API adapter.
///
/// Supports structured output generation via (in fallback order):
/// - Tool calling (`tools` + forced `tool_choice`) — the primary path, matching
///   Python cognee's instructor/litellm `Mode.TOOLS`
/// - Legacy function calling (`functions` + `function_call`)
/// - JSON mode (response_format with type: "json_object")
///
/// # Example
/// ```ignore
/// use cognee_llm::adapters::OpenAIAdapter;
/// use cognee_llm::Llm;
///
/// let adapter = OpenAIAdapter::new(
///     "gpt-4-turbo-preview",
///     "sk-...",
///     None, // Use default base URL
/// )?;
///
/// let result: MyStruct = adapter.create_structured_output(
///     "Extract information from this text",
///     "You are a helpful assistant",
///     None,
/// ).await?;
/// ```
/// Per-mode memory of whether a structured-output cascade mode is worth sending
/// to one endpoint.
///
/// The cascade (tool calling -> legacy `functions`/`function_call` -> JSON mode)
/// exists because OpenAI-compatible servers differ in what they accept, but it
/// was stateless per call: nothing remembered that an endpoint had never once
/// answered a given mode. A server started without a tool-call parser -- vLLM
/// without `--enable-auto-tool-choice --tool-call-parser` -- answers 200 with
/// the text in `message.content` and populates neither `tool_calls` nor
/// `function_call`, so the first two modes can never produce anything and every
/// structured call re-paid their whole retry ladder. Measured on one such
/// deployment: zero tool calls in 11,890 responses, 4.14 API calls per
/// extraction against 1.09 on an endpoint with a parser, with ~71% of output
/// tokens and cost producing nothing.
///
/// The counter tracks "is this mode worth sending", not "does the server
/// implement it". The distinction matters: an endpoint with no parser that
/// echoes usable JSON in `content` is answered by mode 1 on its first attempt,
/// so mode 1 is the *cheapest* path there and must not be skipped.
///
/// A mode counts against itself only when it ran out of attempts **and** every
/// response that arrived carried no native payload — no `tool_calls` /
/// `function_call` at all, or one whose `arguments` was blank. Two things clear
/// the count:
///
/// - **The mode answered the call.** Whether the payload came from the native
///   field or from `content` is irrelevant — the mode did its job.
/// - **A native payload arrived**, even if it then failed to parse or validate.
///   This is a deliberate false-positive guard rather than a claim about the
///   server: a model that occasionally returns malformed JSON would otherwise
///   accumulate misses and get its mode disabled for
///   [`Self::RE_PROBE_INTERVAL`] calls, and JSON mode sends only a
///   `schema_to_example` template rather than the real schema, so a wrong skip
///   costs extraction quality. Malformed output is the corrective-retry
///   ladder's job, not the probe's.
///
/// **Known limitation.** That second rule means an endpoint whose native field
/// arrives non-blank but *never* parses is not caught: it clears the count on
/// every call, the mode never trips, and the full cascade is re-paid — the same
/// waste profile as a missing parser, from a different cause. Catching it would
/// mean counting parse failures as misses, which reintroduces the false-positive
/// above. Left uncaught deliberately; the corrective-retry ladder and the
/// `ValidationMiss` short-circuit are the mechanisms aimed at bad payloads.
///
/// Python needs no equivalent: it pins one instructor mode per provider from a
/// static table (`instructor_modes.py`) and stays there, overridable by
/// `llm_instructor_mode` on its `instructor` framework. The cascade is Rust-only, so bounding it is bounding
/// our own mechanism rather than diverging from Python.
///
/// The memory is deliberately **not** permanent. Once tripped it still lets one
/// call in every [`Self::RE_PROBE_INTERVAL`] try the mode, so an endpoint that
/// gains a parser (a redeploy behind a stable URL) recovers on its own and a
/// run of bad responses cannot disable a mode for the life of the process.
#[derive(Debug)]
struct ModeProbe {
    /// Structured calls in a row in which this mode ran to exhaustion and every
    /// response that arrived carried no native payload. Reset by any call the
    /// mode answered, and by any non-blank native payload.
    consecutive_misses: AtomicU32,
    /// Calls that have skipped this mode since the last attempt at it. Drives
    /// the periodic re-probe.
    skipped_since_probe: AtomicU32,
}

impl ModeProbe {
    /// Consecutive misses before a mode is treated as not worth sending.
    ///
    /// Three rather than one: a single miss is far more likely to be a bad
    /// response than a missing parser, and being wrong in the cautious
    /// direction costs only two extra cascades.
    const MISS_THRESHOLD: u32 = 3;

    /// Calls skipped between re-probes once tripped. At 64 the residual waste
    /// is ~1.6% of calls, against the ~71% an unbounded cascade burns.
    const RE_PROBE_INTERVAL: u32 = 64;

    fn new() -> Self {
        Self {
            consecutive_misses: AtomicU32::new(0),
            skipped_since_probe: AtomicU32::new(0),
        }
    }

    /// Whether this call should attempt the mode.
    ///
    /// `Relaxed` throughout: the counters are a heuristic, and the worst a
    /// racing pair of calls can do is probe once more or once less than
    /// intended.
    fn should_try(&self) -> bool {
        if self.consecutive_misses.load(Ordering::Relaxed) < Self::MISS_THRESHOLD {
            return true;
        }
        if self.skipped_since_probe.fetch_add(1, Ordering::Relaxed) >= Self::RE_PROBE_INTERVAL {
            self.skipped_since_probe.store(0, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Record that the mode is worth sending: it either answered the call, or a
    /// non-blank native payload arrived even though that payload was unusable.
    /// Clears any accumulated suspicion.
    fn record_useful(&self) {
        self.consecutive_misses.store(0, Ordering::Relaxed);
        self.skipped_since_probe.store(0, Ordering::Relaxed);
    }

    /// Record that the mode ran out of attempts having produced nothing usable,
    /// on responses that actually arrived. Returns the new consecutive count so
    /// the caller can log what was observed rather than the constant.
    fn record_useless(&self) -> u32 {
        self.consecutive_misses.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Consecutive misses observed so far, for logging.
    fn misses(&self) -> u32 {
        self.consecutive_misses.load(Ordering::Relaxed)
    }
}

/// Cascade-mode memory for one endpoint.
///
/// Tool calling and legacy `functions` are tracked **separately**: both need a
/// server-side parser, but they are different parsers, and the cascade exists
/// precisely because a server may accept one and not the other. Collapsing them
/// into one counter would skip legacy mode on a server that supports only
/// legacy. JSON mode has no probe -- it is the terminal fallback and the only
/// mode that needs no server-side parsing, so there is nothing to fall back to
/// if it were skipped.
#[derive(Debug)]
struct CascadeProbe {
    tools: ModeProbe,
    legacy: ModeProbe,
}

impl CascadeProbe {
    fn new() -> Self {
        Self {
            tools: ModeProbe::new(),
            legacy: ModeProbe::new(),
        }
    }
}

/// How much constrained decoding this endpoint has been observed to accept for
/// **one particular schema**.
///
/// Reachable under [`StructuredOutputMode::Auto`] (the default) and its alias
/// [`StructuredOutputMode::JsonSchema`], and only ever
/// moves in one direction (a demotion is never undone for the life of the
/// adapter). Mirrors what litellm's `litellm_native` adapter caches per
/// `(model, response_model)`: it tries `strict: true` first and remembers the
/// demotion rather than re-discovering it on every call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum JsonSchemaSupport {
    /// Never sent for this schema. Behaves like [`Self::Strict`] on the wire,
    /// but is tracked separately because it is the only state in which a probe
    /// has to be *coordinated* — see [`JsonSchemaMemo::try_begin_probe`].
    #[default]
    Unknown,
    /// Strict constrained decoding, observed to be **accepted**: send the
    /// strict-transformed schema with `"strict": true`.
    ///
    /// Recorded on any 2xx answer to the strict request, usable or not. What
    /// the ladder tracks is whether the endpoint takes the request *shape*; a
    /// truncated, empty or invalid answer is about that one generation. Leaving
    /// the level undiscovered over it would send the calls parked behind the
    /// probe (see [`MemoState::probing`]) back into discovery: one of them would
    /// re-probe, and the rest — already past their one wait — would take the
    /// cascade, which is exactly what fails on a `json_schema`-only endpoint.
    ///
    /// The flip side: an endpoint that answers 2xx but never usefully stays
    /// `Strict`, so every call pays one unusable constrained generation before
    /// its cascade. A serial caller already paid that before, since the level
    /// never settled; what is new is that concurrent callers pay it too. No
    /// such endpoint is known, so there is no "accepted but useless" demotion.
    Strict,
    /// `strict` was refused and the demoted rung has not been tried yet.
    ///
    /// Distinct from [`Self::NonStrict`] because discovery is still *in
    /// progress* here, and that is what the probe reservation keys off. Folding
    /// the two together reopened the race the reservation exists to close: the
    /// probe's owner records its demotion while still holding the reservation,
    /// so a concurrent caller arriving in that window would see a settled state,
    /// decide it needed no reservation, and send a duplicate non-strict probe.
    NonStrictPending,
    /// `strict` was refused, and the non-strict envelope was accepted (any
    /// 2xx, as for [`Self::Strict`]). Send the same `response_format:
    /// json_schema` envelope without `strict`, carrying the shallow schema the
    /// tool-calling path uses.
    ///
    /// Both knobs move together on purpose. The only MEASURED evidence about
    /// this endpoint class is Baseten's, where the recursive all-required
    /// rewrite 501s *with or without* `strict: true` — so a demotion that kept
    /// the strict schema and dropped only the keyword would be a request nobody
    /// has ever seen accepted. This step exists for the gateways that reject the
    /// `strict` keyword itself (older Azure api-versions, some vLLM builds)
    /// while handling an ordinary JSON-schema response format fine.
    NonStrict,
    /// The `response_format: json_schema` envelope itself was refused. Skip the
    /// mode for this schema and go straight to the `tools` → `functions` →
    /// `json` cascade.
    Unsupported,
}

impl JsonSchemaSupport {
    /// Whether what this endpoint accepts for this schema is still being worked
    /// out — i.e. the next constrained request would be a *probe* rather than a
    /// known-good shape, and so needs a reservation.
    ///
    /// True for both incomplete states, which is what makes one reservation
    /// cover the whole ladder: `Unknown` before the first rung and
    /// `NonStrictPending` between the two. The settled states need no
    /// reservation — `Strict` and `NonStrict` are shapes the endpoint has
    /// accepted (a 2xx; see [`Self::Strict`]) and should go out concurrently at
    /// full rate, and `Unsupported` sends nothing.
    const fn is_discovering(self) -> bool {
        matches!(self, Self::Unknown | Self::NonStrictPending)
    }
}

/// Per-schema memory of the constrained-decoding demotion ladder.
///
/// Keyed on [`crate::schema::schema_fingerprint`] rather than held as one flag
/// per endpoint, because the two rejections this has to survive have different
/// scopes and collapsing them would get one of them wrong. Baseten refuses
/// constrained decoding *at all*, so every schema demotes and the endpoint pays
/// one probe per distinct schema per process — cognify uses a handful. A
/// provider that refuses only a *particular* schema (grammar too deep, a
/// recursive `$ref`, too many enum members) demotes just that one and keeps
/// constrained decoding for the rest, which an endpoint-wide flag would have
/// thrown away.
///
/// Shared across clones, like [`CascadeProbe`]: the memory describes the
/// endpoint, not a handle on it.
#[derive(Debug, Default)]
struct JsonSchemaMemo {
    /// Both maps live under **one** lock, deliberately.
    ///
    /// They were separate, and reading the level and then reserving was two
    /// acquisitions with a gap between them: a caller could read a settled
    /// `Strict`, be descheduled while another caller recorded
    /// `NonStrictPending` and took the reservation, then re-read
    /// `NonStrictPending` and send a second, unreserved probe. Deciding the rung
    /// needs the level and the reservation to move together, so they share a
    /// lock and [`JsonSchemaMemo::begin_rung`] is the only way in.
    state: Mutex<MemoState>,
}

#[derive(Debug, Default)]
struct MemoState {
    levels: HashMap<u64, JsonSchemaSupport>,
    /// Fingerprints whose probe is on the wire right now, each with a receiver
    /// that resolves when that probe ends.
    ///
    /// Without this the "one probe per schema" above is only true of a serial
    /// caller. Cognify extracts chunks concurrently through one shared adapter
    /// with one shared schema, so every task in the first wave would read
    /// `Unknown`, and a refusing endpoint would take a burst of rejections —
    /// two per task, since each would also walk its own ladder — instead of one.
    ///
    /// A task that finds a probe already in flight **waits for it** and then
    /// re-decides from what the probe recorded. It used to skip the mode and go
    /// straight to the cascade, on the theory that the cascade is where it would
    /// end up anyway if the probe failed, and that the only cost of a
    /// *succeeding* probe was the first wave missing constrained decoding once.
    /// That holds only where the cascade works. An endpoint that accepts
    /// `json_schema` and refuses every cascade shape — LM Studio answers a
    /// forced `tool_choice` and `json_object` with 400s (cognee-rs#510) — failed
    /// every call that arrived during the probe, though the probe succeeded.
    ///
    /// The receiver never carries a value: the sender lives in the owner's
    /// [`ProbeGuard`], so the probe ending *is* the sender being dropped, on
    /// every exit path including a panic or a cancelled future. A waiter
    /// therefore cannot be left hanging by an owner that forgot to signal.
    probing: HashMap<u64, tokio::sync::watch::Receiver<()>>,
}

/// What a caller should do for one rung of the ladder, decided atomically.
enum RungDecision {
    /// Send this rung. `strict` picks the form; the guard, when present, is this
    /// call's discovery reservation and must be held until the ladder is done.
    Send {
        strict: bool,
        guard: Option<ProbeGuard>,
    },
    /// Another call is discovering this schema. The receiver resolves (with a
    /// `RecvError`, since nothing is ever sent) when that probe ends, after
    /// which the caller asks again.
    Deferred(tokio::sync::watch::Receiver<()>),
    /// The endpoint has refused constrained decoding for this schema.
    Unsupported,
}

/// Releases a discovery reservation taken by [`JsonSchemaMemo::begin_rung`].
///
/// A guard rather than a paired call because the probe's owner can leave by a
/// dozen paths — a `?`, a `return Err`, a panic, a dropped future when the
/// caller is cancelled. Any one of them leaking the reservation would disable
/// constrained decoding for that schema for the life of the process, with
/// nothing recorded to explain why.
///
/// It also owns the sender half of the probe's completion channel. `Drop::drop`
/// below removes the reservation first, and the sender is dropped right after
/// it, so a waiter woken by that drop always finds the reservation gone and the
/// probe's outcome (if any) already recorded.
struct ProbeGuard {
    memo: Arc<JsonSchemaMemo>,
    fingerprint: u64,
    _done: tokio::sync::watch::Sender<()>,
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        self.memo.end_probe(self.fingerprint);
    }
}

impl JsonSchemaMemo {
    /// Distinct schemas remembered before the map is dropped and rebuilt.
    ///
    /// The memo is keyed on caller-supplied schemas, and
    /// `create_structured_output_raw` takes an arbitrary `Value`, so a
    /// long-lived multi-tenant service on the default mode could otherwise
    /// grow it without bound. 1024 is ~200x any real workload — cognify uses a
    /// handful — so the reset below is not something a genuine deployment
    /// reaches.
    const MAX_REMEMBERED_SCHEMAS: usize = 1024;

    /// Take the lock, reading through a poisoning.
    ///
    /// A poisoned mutex here only means some other caller panicked while
    /// recording a demotion; the map is a cache of observations, so every entry
    /// in it is still true, and refusing to read it would cost a re-probe of
    /// every schema — strictly worse than the stale read. Same reasoning, and
    /// the same idiom, as `cognee_utils::pacing`'s token bucket.
    fn lock(&self) -> std::sync::MutexGuard<'_, MemoState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The level recorded for `fingerprint`. Test/logging use — the ladder goes
    /// through [`Self::begin_rung`], which also reserves.
    #[cfg(test)]
    fn level(&self, fingerprint: u64) -> JsonSchemaSupport {
        self.lock()
            .levels
            .get(&fingerprint)
            .copied()
            .unwrap_or_default()
    }

    /// Read the level and, when discovery is incomplete, reserve it — in one
    /// critical section, so no other call can change the level in between.
    ///
    /// `holding` says this call already owns the reservation from an earlier
    /// rung, in which case it keeps it rather than contending with itself.
    fn begin_rung(self: &Arc<Self>, fingerprint: u64, holding: bool) -> RungDecision {
        let mut state = self.lock();
        let level = state.levels.get(&fingerprint).copied().unwrap_or_default();
        if matches!(level, JsonSchemaSupport::Unsupported) {
            return RungDecision::Unsupported;
        }
        let mut guard = None;
        if level.is_discovering() && !holding {
            if let Some(done) = state.probing.get(&fingerprint) {
                return RungDecision::Deferred(done.clone());
            }
            let (done_tx, done_rx) = tokio::sync::watch::channel(());
            state.probing.insert(fingerprint, done_rx);
            guard = Some(ProbeGuard {
                memo: Arc::clone(self),
                fingerprint,
                _done: done_tx,
            });
        }
        RungDecision::Send {
            strict: matches!(
                level,
                JsonSchemaSupport::Unknown | JsonSchemaSupport::Strict
            ),
            guard,
        }
    }

    fn end_probe(&self, fingerprint: u64) {
        self.lock().probing.remove(&fingerprint);
    }

    /// Record what this endpoint accepts for `fingerprint`.
    ///
    /// Monotonic along [`rank`], which is what makes a racing pair of calls
    /// safe: a success recorded by a slow caller can never resurrect a mode a
    /// faster one has already seen refused, and the ladder can only ever move
    /// one way.
    fn record(&self, fingerprint: u64, level: JsonSchemaSupport) {
        let mut state = self.lock();
        // Bound the map rather than evict from it: there is no useful recency
        // signal here (every entry is equally true), and dropping the lot costs
        // only a re-probe of whatever is still in use. Skipped when the
        // fingerprint is already present, so a steady workload never triggers it.
        if state.levels.len() >= Self::MAX_REMEMBERED_SCHEMAS
            && !state.levels.contains_key(&fingerprint)
        {
            warn!(
                remembered = state.levels.len(),
                "constrained-decoding memo hit its schema cap; clearing it and re-probing. \
                 This means distinct schemas are being generated per request, which is \
                 usually a caller bug",
            );
            state.levels.clear();
        }
        let entry = state.levels.entry(fingerprint).or_insert(level);
        if rank(level) > rank(*entry) {
            *entry = level;
        }
    }
}

/// Ordering for [`JsonSchemaMemo::record`]'s monotonicity check: what is known,
/// weakest first. `Unknown` is below `Strict` so the first success sticks, and
/// `Unsupported` is above everything so a refusal is never undone.
const fn rank(level: JsonSchemaSupport) -> u8 {
    match level {
        JsonSchemaSupport::Unknown => 0,
        JsonSchemaSupport::Strict => 1,
        JsonSchemaSupport::NonStrictPending => 2,
        JsonSchemaSupport::NonStrict => 3,
        JsonSchemaSupport::Unsupported => 4,
    }
}

/// Whether `error` is the endpoint refusing the **shape** of the request, as
/// opposed to failing to answer it.
///
/// Only these two refusals demote the constrained-decoding ladder. Everything
/// else — a 429, a 5xx that is not 501, a network error, a deadline — says
/// nothing about whether the endpoint can parse a `response_format:
/// json_schema` body, and treating it as though it did would disable
/// constrained decoding for the life of the process over one bad minute.
///
/// Both arms are produced by `send_chat_request_before`'s status mapping a few
/// hundred lines above; `openai_json_schema_mode.rs` pins the 400 spelling so a
/// reformat there cannot silently switch this off.
///
/// **A 400 only counts when its body names the thing being refused.** An
/// earlier revision took every 400, on the argument that the constrained request
/// differs from the cascade's only in `response_format`, so a 400 from anything
/// else fails every mode and loses that call regardless. That argument covers
/// the failing call and misses the ones after it: a demotion is recorded against
/// the *schema*, monotonically, for the life of the process. One oversized chunk
/// answered `400 context_length_exceeded` in a long-lived server would therefore
/// strip constrained decoding from every later extraction — smaller chunks that
/// would have succeeded — which is a silent quality regression, not a lost call.
///
/// So an unrecognised 400 falls through to the cascade for that call and leaves
/// the memo alone. The residual cost is the opposite failure: a server that
/// refuses the shape with a body naming none of these tokens is re-probed on
/// every call instead of once. That is the narrower risk of the two — the known
/// refuser in this fleet answers **501**, which is typed and needs no prose
/// matching at all.
fn is_request_shape_rejection(error: &LlmError) -> bool {
    match error {
        // 501 Not Implemented.
        LlmError::FeatureNotSupported(_) => true,
        // 400 Bad Request. The prefix is what the status mapping writes; the
        // variant alone is too broad, since it is also how a malformed *response*
        // surfaces.
        LlmError::InvalidResponse(message) => {
            message.starts_with("Bad request:") && names_the_refused_shape(message)
        }
        _ => false,
    }
}

/// Whether a provider's 400 body points at the constrained-output request shape.
///
/// A deliberately small vocabulary: the parameter, its two spellings, the
/// keyword, and the word `schema` itself. `schema` is safe to include even
/// though it is generic, because this is only ever consulted for a request whose
/// sole distinguishing feature *is* a schema.
fn names_the_refused_shape(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "response_format",
        "responseformat",
        "json_schema",
        "schema",
        "strict",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// A constrained-decoding answer the endpoint **accepted** but that could not
/// be used — empty, not JSON, or failing the caller's validation — kept so the
/// call can come back to `json_schema` if the cascade cannot serve it either.
///
/// Such an answer leaves the mode for the cascade at once, so that a model which
/// cannot use the shape costs one request rather than the retry budget. That
/// assumes the cascade works. On an endpoint that accepts `json_schema` and
/// refuses every cascade shape (LM Studio: a forced `tool_choice` and
/// `json_object` are 400s), a single fumbled generation used to fail the call,
/// although the endpoint had just shown it takes the shape. See
/// [`OpenAIAdapter::structured_output_impl`].
struct UnusableConstrainedAnswer {
    /// The constrained request as last sent, *before* any corrective
    /// instruction — each re-ask appends its own to a fresh copy.
    request: Value,
    /// Why the answer was unusable, carried into the first re-ask.
    reason: String,
    /// What is left of `structured_output_retries` after the attempts the
    /// constrained loop spent.
    attempts_left: usize,
    call_started: Instant,
    call_deadline: Option<Instant>,
    caller_max_tokens: Option<u32>,
}

/// Whether the cascade's failure says the endpoint refused the cascade's
/// request shapes, as opposed to the model failing to answer within them.
///
/// Only then is coming back to `json_schema` worth it: after the cascade has
/// spent its own retry budget on bad answers, another round of constrained
/// re-asks would only add requests. The two arms are the transport layer's
/// mapping of 400 and 501, which are terminal there, so they surface as the
/// cascade's own error. Broader than [`is_request_shape_rejection`] on purpose:
/// the cascade's requests differ from the accepted constrained one only in how
/// they ask for structure, and refusals of `tool_choice` or `json_object` need
/// not use any of the words that function matches.
fn cascade_refused_by_endpoint(error: &LlmError) -> bool {
    match error {
        LlmError::FeatureNotSupported(_) => true,
        LlmError::InvalidResponse(message) => message.starts_with("Bad request:"),
        _ => false,
    }
}

#[derive(Clone)]
pub struct OpenAIAdapter {
    model: String,
    api_key: String,
    base_url: String,
    /// When `Some`, the adapter targets Azure OpenAI: requests authenticate with
    /// the `api-key` header (not `Authorization: Bearer`) and carry an
    /// `?api-version=<v>` query parameter. `None` is the standard OpenAI path.
    api_version: Option<String>,
    client: Client,
    structured_output_retries: usize,
    /// Minimum number of HTTP attempts before the request is allowed to fail.
    ///
    /// This is a *floor*, not a cap — see [`Self::retry_budget`].
    network_retries: usize,
    /// Minimum elapsed time before the request is allowed to fail. Paired with
    /// `network_retries` to form Python's dual-floor stop condition.
    retry_min_elapsed: Duration,
    /// Dispatch pacer. `None` leaves the adapter unpaced, which is what a plain
    /// library user without a component factory gets.
    pacer: Option<Arc<Pacer>>,
    /// Model name for audio transcription (e.g. `"whisper-1"`).
    transcription_model: String,
    /// Model for image description; `None` uses `model`.
    vision_model: Option<String>,
    /// Dump every request/response body to stderr (`llm.debug_requests`).
    debug_requests: bool,
    /// Resolved `llm.answer_streaming` setting (Python `llm_answer_streaming`):
    /// lets an answer call stream its text deltas into a token sink
    /// ([`Llm::generate_streaming`]).
    streaming: bool,
    /// Extra request parameters merged into every chat-completion request body,
    /// mirroring Python cognee's `LLM_ARGS` / `llm_config.llm_args`, which the
    /// litellm adapter merges into each call as `{**self.llm_args, **kwargs}`
    /// (see `openai/adapter.py`). Keys already present on the built request body
    /// (the explicit "kwargs", e.g. `model`, `messages`, an options-supplied
    /// `max_tokens`) win, so these only ever *fill gaps*. The canonical use is
    /// `{"max_tokens": 16384}` to lift a provider's small default output cap that
    /// would otherwise truncate a dense graph-extraction tool call mid-JSON.
    /// Empty by default (Python default `llm_args = {}`) — a no-op.
    extra_args: serde_json::Map<String, Value>,
    /// Default output-token ceiling applied to a plain-completion
    /// ([`generate`](Self::generate)) request when the caller passes **no**
    /// [`GenerationOptions`] at all. Lowered from
    /// `Settings.llm_max_completion_tokens` (`setLlmMaxCompletionTokens`) by the
    /// component factory so config actually governs the `max_tokens` the
    /// search/completion retrievers emit (issue #67).
    ///
    /// This is a *global* completion ceiling, not an answer-length knob: it
    /// applies to every option-less `generate` call — the user-facing
    /// `recall`/`search` answer **and** the internal machine generations that
    /// share that path (NL→Cypher query synthesis, the feeling-lucky retriever
    /// selector, graph-summary intermediates). That is deliberate: its primary
    /// purpose is to stay under a provider's hard `max_tokens` limit (e.g. Groq
    /// rejects `> 8192`), which requires *all* of those calls to respect it —
    /// leaving any uncapped would still emit the 16384 default and 400 on such a
    /// provider. Set it high enough to satisfy the largest internal generation.
    ///
    /// Scope and precedence:
    /// - Only the *fully option-less* `generate` path is filled from this
    ///   default. A caller that passes explicit `GenerationOptions` keeps full
    ///   control of `max_tokens` (including `None` = no cap), so the config
    ///   default never overrides an explicit choice.
    /// - Structured-output extraction (`structured_output_impl`) deliberately
    ///   ignores this *configured* default and substitutes
    ///   [`Self::DEFAULT_MAX_COMPLETION_TOKENS`] for option-less calls: a lower
    ///   cap there would truncate tool-call JSON mid-object, so lowering the
    ///   completion ceiling never silently breaks internal structured calls
    ///   (e.g. session turn analysis). Callers wanting NO cap pass explicit
    ///   `max_tokens: None` (as cognify's extraction paths do).
    ///
    ///   That cap used to arrive from [`GenerationOptions::default`] via
    ///   `unwrap_or_default()`; since SDK-581 the default leaves `max_tokens` as
    ///   `None` and the value is named here instead.
    ///
    /// `None` means "send no default cap". Defaults to
    /// [`Some(DEFAULT_MAX_COMPLETION_TOKENS)`](Self::DEFAULT_MAX_COMPLETION_TOKENS),
    /// matching the historical [`GenerationOptions::default`] cap so an adapter
    /// built without config behaves exactly as before.
    default_max_tokens: Option<u32>,
    /// Temperature of an option-less call ([`generate`](Self::generate) and
    /// structured output), replacing [`GenerationOptions::default`]'s `0.0` (the configured
    /// `llm_temperature`, see [`with_default_temperature`](Self::with_default_temperature)).
    default_temperature: Option<f32>,
    /// Whether this adapter's `(model, base_url)` pair is an OpenAI reasoning
    /// model that needs the reasoning parameter shape. Computed once at
    /// construction (both inputs are fixed there) so the per-request build path
    /// does not re-parse `base_url` on every `is_reasoning_model()` call. See
    /// [`compute_reasoning_model`].
    reasoning_model: bool,
    /// Wall-clock ceiling on **one logical structured-output call** - spanning
    /// every cascade mode, every corrective re-ask, and every transport retry
    /// inside them. `None` leaves the call unbounded.
    ///
    /// Why a separate bound is needed: the reqwest client timeout is per-**HTTP
    /// request**, and nothing composed it into an aggregate. A structured
    /// extraction runs up to three modes (tools, legacy functions, JSON), each
    /// `structured_output_retries` deep, each attempt carrying its own
    /// [`RetryBudget`](crate::retry) whose *time floor* keeps retrying for
    /// `min_retry_elapsed` before it is allowed to give up. Multiplied out, the
    /// designed worst case runs over an hour, which is how a call can burn 45
    /// minutes against an operator's expectation of a 900s cap.
    ///
    /// Enforced in two places, which together cover the whole call: at the head
    /// of each cascade attempt, and inside the transport retry ladder, which
    /// refuses to start a further attempt once the budget is spent and clamps its
    /// backoff sleep to what remains.
    ///
    /// It bounds *starting* work rather than cancelling it, so a request already
    /// on the wire when the budget expires still runs to its own timeout: the
    /// effective ceiling is `request_deadline + request_timeout`, both
    /// configurable. Cancelling mid-flight would need the whole call wrapped in
    /// `tokio::time::timeout`, which would abandon a response the provider has
    /// already been paid for.
    request_deadline: Option<Duration>,
    /// Which cascade modes have proved worth sending to this endpoint.
    ///
    /// Shared across clones so the memory belongs to the endpoint, not to a
    /// particular handle on it. See [`CascadeProbe`] for why the cascade needs
    /// this at all.
    cascade_probe: Arc<CascadeProbe>,
    /// Which structured-output shapes this endpoint is allowed to be sent.
    ///
    /// [`StructuredOutputMode::Auto`] — the default — and its alias
    /// [`JsonSchema`](StructuredOutputMode::JsonSchema) try constrained
    /// decoding first and demote back into the cascade when the endpoint
    /// refuses the shape, so every mode below stays reachable and exhaustion
    /// is not terminal. The cascade leans on
    /// [`cascade_probe`](Self::cascade_probe) to stop paying for a mode that
    /// never answers. [`Tools`](StructuredOutputMode::Tools),
    /// [`Functions`](StructuredOutputMode::Functions) and
    /// [`Json`](StructuredOutputMode::Json) each pin one mode: the others are
    /// never sent at all, and exhausting the pinned one is terminal.
    ///
    /// The probe and the pin solve the same problem from opposite ends. The
    /// probe *learns* an endpoint's shape at the cost of a miss threshold per
    /// process and a periodic re-probe forever; the pin is told, so it costs
    /// nothing and never re-probes. Both are kept because only the probe helps
    /// an operator who does not know what their gateway speaks.
    structured_output_mode: StructuredOutputMode,
    /// How far constrained decoding has been demoted, per schema.
    ///
    /// Only consulted under [`StructuredOutputMode::JsonSchema`]. Shared across
    /// clones for the same reason as [`cascade_probe`](Self::cascade_probe).
    json_schema_memo: Arc<JsonSchemaMemo>,
}

/// Whether `model` is an OpenAI reasoning family (`gpt-5*`, `o1*`, `o3*`, `o4*`)
/// served from a host that requires the reasoning parameter shape.
///
/// Detection is name-based and host-agnostic for remote hosts, so it fires on
/// both official OpenAI and Azure deployments (`*.openai.azure.com`) of these
/// models, which both require the reasoning parameter shape. (A host gate on
/// `api.openai.com` used to leave Azure o-series/gpt-5 deployments sending
/// `max_tokens`+`temperature`, which Azure 400s on every call.) It is suppressed
/// only for a local host (see [`is_local_base_url`]) — loopback, or Ollama's
/// default port on a private-network address — which keeps accepting the legacy
/// parameters even when a served model name collides with a reasoning prefix.
///
/// A self-hosted gateway on a private network but a non-Ollama port (e.g. a LAN
/// vLLM at `http://192.168.1.5:8000`) is treated as remote and gets the
/// reasoning shape; such a host is often a proxy to real OpenAI, where that
/// shape is correct. A deployment that needs the opposite can point the model at
/// a loopback bind or use Ollama's port.
fn compute_reasoning_model(model: &str, base_url: &str) -> bool {
    if is_local_base_url(base_url) {
        return false;
    }
    // Name-based detection on the request-body model, plus a fallback on the
    // Azure deployment segment: Azure ignores the body model (the deployment in
    // the URL routes the request), and the config docs tell operators the model
    // is inert, so an o-series/gpt-5 deployment named after its model would
    // otherwise go undetected and 400 on `max_tokens`+`temperature`.
    is_reasoning_model_name(model)
        || azure_deployment_name(base_url).is_some_and(|d| is_reasoning_model_name(&d))
}

/// Whether a model name belongs to an OpenAI reasoning family (`gpt-5*`, `o1*`,
/// `o3*`, `o4*`), case-insensitively.
fn is_reasoning_model_name(model: &str) -> bool {
    let m = model.to_lowercase();
    m.starts_with("gpt-5") || m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4")
}

/// Extract the Azure deployment name from a deployment-style base URL
/// (`https://<resource>.openai.azure.com/openai/deployments/<deployment>`) — the
/// path segment immediately following a `deployments` segment. Returns `None`
/// for any URL without that shape, so it is a no-op for standard OpenAI /
/// OpenAI-compatible endpoints.
///
/// Gated on the Azure host (`*.openai.azure.com`): only Azure encodes the model
/// in a `deployments/<name>` segment, so a non-Azure gateway whose path happens
/// to contain a `deployments` route segment (e.g.
/// `https://gw.example.com/deployments/o3-router/v1`) is NOT misclassified as a
/// reasoning model.
fn azure_deployment_name(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    if !host.to_ascii_lowercase().ends_with(".openai.azure.com") {
        return None;
    }
    let mut segments = url.path_segments()?;
    while let Some(seg) = segments.next() {
        if seg.eq_ignore_ascii_case("deployments") {
            return segments
                .next()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }
    None
}

/// Heuristic for a local / non-OpenAI-compatible host that does not accept the
/// reasoning-model parameter shape.
///
/// Matches on the parsed host authority, not a substring scan of the whole URL,
/// so a genuinely remote endpoint whose URL merely contains `localhost` as a
/// subdomain (`o3.localhost.example.com`) or `127.0.0.1` in a path/query is not
/// misclassified as local. Local means either:
/// - a loopback host (`localhost`, `127.0.0.0/8`, `::1`), any port; or
/// - Ollama's default port `11434` on a private-network host (loopback or an
///   RFC-1918 / link-local address). The port shortcut is gated on a private
///   host so a genuinely remote endpoint that merely listens on `11434`
///   (`https://gateway.example.com:11434`) is not classified local and still
///   gets the reasoning shape for a real o-series/gpt-5 model.
fn is_local_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        // An unparseable base_url can't be classified as local; treat it as
        // remote so a reasoning model still gets the correct parameter shape.
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    // url keeps brackets on IPv6 literals; strip them so `[::1]` parses as `::1`.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        // A named remote host (not the `localhost` label) is not local.
        return false;
    };
    if ip.is_loopback() {
        return true;
    }
    let is_private = match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        // Unique-local (`fc00::/7`) detection is not stable on IpAddr; loopback
        // (handled above) covers the realistic local-IPv6 case.
        std::net::IpAddr::V6(_) => false,
    };
    is_private && url.port() == Some(11434)
}

impl OpenAIAdapter {
    /// Default OpenAI API base URL
    pub const DEFAULT_BASE_URL: &'static str = "https://api.openai.com/v1";
    /// Default retry attempts for structured output parsing paths.
    ///
    /// Python parity: instructor's `acreate_structured_output` retries up to
    /// `MAX_RETRIES = 5` times on a parse/validation failure. We match that
    /// count so transient malformed responses get the same number of repair
    /// chances before the cognify pipeline gives up.
    pub const DEFAULT_STRUCTURED_OUTPUT_RETRIES: usize = 5;
    /// Default retry attempts for transient network/server errors.
    pub const DEFAULT_NETWORK_RETRIES: usize = 3;
    /// Default minimum time a transient failure is retried for before the call
    /// is allowed to fail.
    ///
    /// Python parity: `LLM_MIN_RETRY_SECONDS = 240` in `retry_config.py`. The
    /// attempt count alone gives up in seconds, long before a provider's
    /// rate-limit window resets; the time floor is what actually carries a call
    /// through an overload episode.
    pub const DEFAULT_MIN_RETRY_ELAPSED: Duration = Duration::from_secs(240);
    /// Default output-token cap applied to option-less calls, and the cap the
    /// structured-output path substitutes for them. Mirrors Python cognee's
    /// `llm_max_completion_tokens` default (`config.py`). Overridden per-adapter
    /// via [`with_default_max_tokens`](Self::with_default_max_tokens).
    ///
    /// Aliases the crate-wide [`crate::DEFAULT_MAX_COMPLETION_TOKENS`] so it
    /// moves in lockstep with the Anthropic and Bedrock adapters, which already
    /// do. It was a bare `16384` literal until SDK-581, which is a drift the
    /// crate-wide doc claimed could not happen: raising the shared constant moved
    /// those two adapters and left the OpenAI structured-output cap behind.
    pub const DEFAULT_MAX_COMPLETION_TOKENS: u32 = crate::DEFAULT_MAX_COMPLETION_TOKENS;
    /// Default per-HTTP-request timeout. Unchanged from the value that used to be
    /// hardcoded in `new`, so an adapter built without config behaves as before.
    pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
    /// Default audio transcription model.
    pub const DEFAULT_TRANSCRIPTION_MODEL: &'static str = "whisper-1";
    /// Default TCP connect timeout.
    ///
    /// `reqwest` applies none by default, so before this a black-holed connect -
    /// a stopped local Ollama, a wedged gateway - consumed the entire
    /// [request timeout](Self::DEFAULT_REQUEST_TIMEOUT) doing nothing. A connect
    /// either completes in well under ten seconds or is not going to.
    pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
    /// Default aggregate ceiling for one logical structured-output call.
    ///
    /// Chosen to sit above the legitimate retry envelope and below the
    /// pathological one. That envelope is
    /// `structured_output_retries x min_retry_seconds`: each attempt runs a
    /// transport ladder that honours the time floor before it may give up. At
    /// the defaults (3 x 240s) that is 12 minutes of *deliberate* waiting, which
    /// a call surviving a provider rate-limit window genuinely needs; the
    /// unbounded worst case ran past an hour.
    ///
    /// That 720s envelope is also the one Python actually has:
    /// `_MAX_VALIDATION_RETRIES = 3` nested over `stop_after_attempt(2) &
    /// stop_after_delay(240)` (`retry_config.py`), whose `&` keeps each
    /// transport ladder going until *both* floors are met. The three-mode
    /// cascade is deliberately **not** a factor — see the ladder computed in
    /// `cognee_components::builtins::llm`, which warns when a configured
    /// deadline does not fit inside it, for why it is not a per-call multiplier.
    ///
    /// # Why 1200 and not that 720
    ///
    /// This clock starts at the head of the logical call and **includes** time
    /// spent paced and queued for an in-flight permit — deliberately, since that
    /// is time the caller is blocked, and unlike the retry *floor*, which
    /// subtracts `queued_for_permit` precisely because it is a resilience
    /// guarantee rather than a bound.
    ///
    /// So the budget has to cover the ladder *plus* the wait in front of it, and
    /// the wait has a known worst case:
    /// [`OVERLOAD_COOLDOWN`](cognee_utils::pacing::OVERLOAD_COOLDOWN) paces
    /// dispatch for 900s after a provider 429/503. A 720s budget is spent before
    /// a single such episode closes, so every call queued behind one would abort
    /// after its first dispatch — converting the paced recovery the pacer exists
    /// to perform into hard failures, which is the same "turn the rate-limit
    /// survival off by the side door" failure the guard-rail warning exists to
    /// catch, arriving through the default rather than through a misconfiguration.
    ///
    /// 1200s clears that cooldown with the 720s ladder still fitting inside, and
    /// stays well under the 1800s this was before the ladder was corrected. Keep
    /// it above `OVERLOAD_COOLDOWN` if you change it.
    pub const DEFAULT_REQUEST_DEADLINE: Duration = Duration::from_secs(1200);

    /// Create a new OpenAI adapter.
    ///
    /// # Arguments
    /// * `model` - Model identifier (e.g., "gpt-4", "gpt-3.5-turbo")
    /// * `api_key` - OpenAI API key
    /// * `base_url` - Optional custom base URL (defaults to OpenAI's API)
    ///
    /// # Returns
    /// A new OpenAI adapter instance
    pub fn new(
        model: impl Into<String>,
        api_key: impl Into<String>,
        base_url: Option<String>,
    ) -> LlmResult<Self> {
        let client =
            Self::build_http_client(Self::DEFAULT_REQUEST_TIMEOUT, Self::DEFAULT_CONNECT_TIMEOUT)?;

        let transcription_model = Self::DEFAULT_TRANSCRIPTION_MODEL.to_string();

        // The model is used verbatim on the wire. litellm-style provider prefix
        // stripping (`openai/`, `baseten/`, …) is owned by
        // `build_openai_compatible_adapter`, which has the provider/endpoint
        // context needed to strip correctly (and to leave `custom` slugs
        // untouched). Stripping here as well would wrongly mangle real slugs
        // that legitimately contain a slash (e.g. Baseten's `openai/gpt-oss-120b`).
        let model: String = model.into();

        // Normalise a trailing slash so request URLs built as
        // `{base_url}/chat/completions` never produce a double slash. The
        // Gemini OpenAI-compat base ends in `/v1beta/openai/`, and a
        // user-supplied endpoint may too; both would otherwise 404.
        let base_url = base_url
            .map(|u| u.trim_end_matches('/').to_string())
            .unwrap_or_else(|| Self::DEFAULT_BASE_URL.to_string());

        // Both `model` and `base_url` are fixed for the adapter's lifetime, so
        // classify once here instead of re-parsing `base_url` on every request.
        let reasoning_model = compute_reasoning_model(&model, &base_url);

        Ok(Self {
            model,
            api_key: api_key.into(),
            base_url,
            api_version: None,
            client,
            structured_output_retries: Self::DEFAULT_STRUCTURED_OUTPUT_RETRIES,
            network_retries: Self::DEFAULT_NETWORK_RETRIES,
            retry_min_elapsed: Self::DEFAULT_MIN_RETRY_ELAPSED,
            pacer: None,
            transcription_model,
            vision_model: None,
            debug_requests: false,
            streaming: false,
            extra_args: serde_json::Map::new(),
            default_max_tokens: Some(Self::DEFAULT_MAX_COMPLETION_TOKENS),
            default_temperature: None,
            reasoning_model,
            // Off unless configured, so constructing an adapter directly (tests,
            // embedders, downstream users of the crate) keeps the historical
            // unbounded behaviour. The component factory opts in from settings.
            request_deadline: None,
            cascade_probe: Arc::new(CascadeProbe::new()),
            json_schema_memo: Arc::new(JsonSchemaMemo::default()),
            // Cascade by default, so an adapter built without config behaves
            // exactly as it did before this knob existed.
            structured_output_mode: StructuredOutputMode::default(),
        })
    }

    /// Set extra request parameters merged into every chat-completion request,
    /// mirroring Python cognee's `LLM_ARGS` / `llm_config.llm_args`.
    ///
    /// Merge semantics match Python's `{**self.llm_args, **kwargs}`: an entry is
    /// only applied when the request body does not already carry that key, so
    /// explicitly-set parameters (model, messages, an options-supplied
    /// `max_tokens`, …) always win. See the [`extra_args`](Self::extra_args)
    /// field docs for the primary use case (lifting a provider output cap).
    pub fn with_extra_args(mut self, args: serde_json::Map<String, Value>) -> Self {
        self.extra_args = args;
        self
    }

    /// Set the output-token cap applied to an option-less
    /// [`generate`](Self::generate) call, lowered from
    /// `Settings.llm_max_completion_tokens` (`setLlmMaxCompletionTokens`). See
    /// the [`default_max_tokens`](Self::default_max_tokens) field docs for scope
    /// and precedence.
    ///
    /// A `Some(0)` is treated as "no cap" (`None`): `0` is meaningless as an
    /// output cap and providers reject `max_tokens: 0` with HTTP 400, so a
    /// stray `setLlmMaxCompletionTokens(0)` must not break `recall`/`search`.
    pub fn with_default_max_tokens(mut self, value: Option<u32>) -> Self {
        self.default_max_tokens = value.filter(|&v| v > 0);
        self
    }

    /// Set the temperature of an option-less call ([`generate`](Self::generate)
    /// and structured output), lowered from `llm_temperature`. `None` keeps
    /// [`GenerationOptions::default`]'s. A caller's own options win; calls
    /// whose options carry no temperature get the configured one through
    /// [`with_extra_args`](Self::with_extra_args) instead (`LLM_ARGS`, which
    /// the factory folds it into). Reasoning models never receive one.
    pub fn with_default_temperature(mut self, temperature: Option<f32>) -> Self {
        self.default_temperature = temperature;
        self
    }

    /// Override reasoning-model auto-detection (see [`compute_reasoning_model`]).
    /// `Some(true)` forces the reasoning parameter shape (`max_completion_tokens`,
    /// suppressed `temperature`/`top_p`/penalties), `Some(false)` forces the
    /// legacy shape (`max_tokens` + sampling params), and `None` leaves the
    /// name/host auto-detection untouched.
    ///
    /// Wired from `LLM_REASONING` (`auto` | `always` | `never`) so an operator can
    /// correct a misclassified endpoint — e.g. a remote OpenAI-compatible gateway
    /// serving a reasoning-*named* model that nonetheless only accepts the legacy
    /// parameters (`LLM_REASONING=never`), or a proxy that hides the reasoning
    /// nature of its model behind an opaque alias (`LLM_REASONING=always`).
    pub fn with_reasoning_override(mut self, force: Option<bool>) -> Self {
        if let Some(force) = force {
            self.reasoning_model = force;
        }
        self
    }

    /// Choose the structured-output request shape.
    ///
    /// Wired from `LLM_STRUCTURED_OUTPUT_MODE` (`auto` | `json_schema` | `tools`
    /// | `functions` | `json`). It is not an alias of Python's
    /// `llm_instructor_mode`. See [`StructuredOutputMode`] for why, for what
    /// each value sends, and [`structured_output_mode`](Self::structured_output_mode) for
    /// why this exists alongside the miss probe.
    ///
    /// `tools`, `functions` and `json` each **pin** one shape and disable the
    /// cascade. The default, `auto`, and its alias `json_schema` **prefer**
    /// constrained decoding and demote out of it, leaving the cascade behind
    /// it, so an endpoint whose shape the operator does not know still gets
    /// the behaviour that discovers it.
    pub fn with_structured_output_mode(mut self, mode: StructuredOutputMode) -> Self {
        self.structured_output_mode = mode;
        self
    }

    /// Resolve caller options for the plain-completion ([`generate`](Self::generate))
    /// path. When the caller passes no options at all, the config-derived
    /// [`default_max_tokens`](Self::default_max_tokens) becomes the output cap
    /// (every other field takes [`GenerationOptions::default`]); when the caller
    /// passes explicit options they are honoured verbatim, so an explicit
    /// `max_tokens` (including `None` = no cap) always wins over config. This
    /// applies the configured completion ceiling to every option-less
    /// `generate` call while leaving explicit callers (and, separately,
    /// structured extraction) alone.
    fn resolve_options(&self, options: Option<GenerationOptions>) -> GenerationOptions {
        options.unwrap_or_else(|| self.option_less_defaults(self.default_max_tokens))
    }

    /// The options of an option-less call, [`generate`](Self::generate) and
    /// structured output alike: [`GenerationOptions::default`] with the
    /// configured [`default_temperature`](Self::default_temperature) and the
    /// given output cap (the two paths cap differently, see
    /// [`resolve_options`](Self::resolve_options) and `structured_output_impl`).
    fn option_less_defaults(&self, max_tokens: Option<u32>) -> GenerationOptions {
        let defaults = GenerationOptions::default();
        GenerationOptions {
            max_tokens,
            temperature: self.default_temperature.or(defaults.temperature),
            ..defaults
        }
    }

    /// Merge [`extra_args`](Self::extra_args) into a request body, filling only
    /// keys that are not already present (explicit params win — Python parity).
    fn apply_extra_args(&self, body: &mut Value) {
        if self.extra_args.is_empty() {
            return;
        }
        // Reasoning models (`gpt-5*`/`o1*`/`o3*`/`o4*`, detected by name/host —
        // NOT gated on api.openai.com, so this covers Azure o-series deployments
        // and remote gateways too) constrain the request body two ways:
        //   1. they require `max_completion_tokens` and reject `max_tokens`, and
        //   2. they reject `temperature`/`top_p`/`frequency_penalty`/
        //      `presence_penalty`.
        // The request builder already honours both (writes `max_completion_tokens`
        // via `write_max_tokens` and omits the sampling params for reasoning
        // models), so an `LLM_ARGS` value must not re-introduce a rejected key
        // here: fold a bare `max_tokens` into `max_completion_tokens`, drop the
        // suppressed sampling params, and only fill gaps for everything else
        // (matching Python's `{**self.llm_args, **kwargs}`).
        let reasoning = self.is_reasoning_model();
        if let Some(obj) = body.as_object_mut() {
            for (key, value) in &self.extra_args {
                if reasoning {
                    if key == "max_tokens" {
                        obj.entry("max_completion_tokens")
                            .or_insert_with(|| value.clone());
                        continue;
                    }
                    if matches!(
                        key.as_str(),
                        "temperature" | "top_p" | "frequency_penalty" | "presence_penalty"
                    ) {
                        // Suppressed for reasoning models; re-adding 400s the call.
                        continue;
                    }
                }
                obj.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }

    /// Configure retry attempts for structured output extraction.
    ///
    /// Values lower than 1 are coerced to 1.
    pub fn with_structured_output_retries(mut self, retries: u32) -> Self {
        let retries = usize::try_from(retries).unwrap_or(usize::MAX);
        self.structured_output_retries = retries.max(1);
        self
    }

    /// Configure the minimum attempts for transient network and server errors
    /// (HTTP 429, 5xx).
    ///
    /// Each retry uses exponential backoff starting at 8 s, doubling up to
    /// 128 s. Note this is a floor: the call also keeps retrying until
    /// [`with_min_retry_elapsed`](Self::with_min_retry_elapsed) is satisfied.
    pub fn with_network_retries(mut self, retries: u32) -> Self {
        self.network_retries = usize::try_from(retries).unwrap_or(usize::MAX);
        self
    }

    /// Configure the minimum time transient failures are retried for.
    ///
    /// [`Duration::ZERO`] reduces the stop condition to a plain attempt cap.
    /// Build the HTTP client used for every request.
    ///
    /// Kept as one place so `new` and
    /// [`with_http_timeouts`](Self::with_http_timeouts) cannot drift in which
    /// timeouts they set.
    fn build_http_client(
        request_timeout: Duration,
        connect_timeout: Duration,
    ) -> LlmResult<Client> {
        let mut builder = Client::builder();
        // `0` means "no limit" for both, matching curl and the `0` escape hatch
        // on the aggregate deadline. Handled explicitly because the alternative
        // is actively dangerous: `reqwest` given `Duration::ZERO` times every
        // request out instantly, so an operator generalising "0 disables it"
        // from `LLM_REQUEST_DEADLINE_SECONDS` to its two neighbours would stop
        // all LLM traffic rather than lift a bound. The in-flight semaphore
        // treats its own `0` explicitly for the same class of reason.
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

    /// Override the per-request and TCP-connect timeouts.
    ///
    /// Rebuilds the client, which is why this is a builder rather than a setter:
    /// it is only sound before any request is in flight. On the (TLS-init-only)
    /// failure path the existing client is kept and a warning logged, so a
    /// misconfigured timeout degrades to the defaults rather than failing
    /// component construction.
    pub fn with_http_timeouts(
        mut self,
        request_timeout: Duration,
        connect_timeout: Duration,
    ) -> Self {
        match Self::build_http_client(request_timeout, connect_timeout) {
            Ok(client) => self.client = client,
            Err(e) => warn!(
                error = %e,
                "failed to rebuild the LLM HTTP client with configured timeouts; keeping defaults",
            ),
        }
        self
    }

    /// Set the aggregate ceiling for one logical structured-output call.
    ///
    /// `None` disables it. See the `request_deadline` field for what it does and
    /// does not bound.
    pub fn with_request_deadline(mut self, deadline: Option<Duration>) -> Self {
        self.request_deadline = deadline;
        self
    }

    /// The deadline error for a call that started at `started`, if the budget is
    /// set and already spent.
    ///
    /// Returns the error rather than a bool so the message can name the budget,
    /// the elapsed time and the stage that was about to be entered - without
    /// that, an aggregate cut is indistinguishable from a provider timeout in a
    /// log.
    fn deadline_exceeded(&self, started: Instant, next_stage: &str) -> Option<LlmError> {
        let deadline = self.request_deadline?;
        let elapsed = started.elapsed();
        if elapsed < deadline {
            return None;
        }
        Some(LlmError::Timeout(format!(
            "structured output exceeded its {}s aggregate budget \
             (LLM_REQUEST_DEADLINE_SECONDS) after {:.0}s, before {next_stage}; raise the \
             budget, or lower LLM_MAX_RETRIES / LLM_MIN_RETRY_SECONDS so the retry \
             ladder fits inside it",
            deadline.as_secs(),
            elapsed.as_secs_f64(),
        )))
    }

    pub fn with_min_retry_elapsed(mut self, min_elapsed: Duration) -> Self {
        self.retry_min_elapsed = min_elapsed;
        self
    }

    /// Attach a dispatch pacer, overriding the process-wide one.
    pub fn with_pacer(mut self, pacer: Arc<Pacer>) -> Self {
        self.pacer = Some(pacer);
        self
    }

    /// The stop condition for this adapter's transient-failure retries.
    fn retry_budget(&self) -> crate::retry::RetryBudget {
        crate::retry::RetryBudget::new(
            u32::try_from(self.network_retries).unwrap_or(u32::MAX),
            self.retry_min_elapsed,
        )
    }

    /// The pacer governing this adapter: an explicitly attached one, else the
    /// process-wide one if a factory installed it, else unpaced.
    fn pacer(&self) -> Option<Arc<Pacer>> {
        self.pacer.clone().or_else(llm_pacer)
    }

    /// Configure the model used for audio transcription (default: `"whisper-1"`).
    ///
    /// A blank `model` means "unset" and keeps the current one, the way
    /// [`with_vision_model`](Self::with_vision_model) treats an empty model:
    /// config files written before the setting was wired carry
    /// `"transcription_model": ""`, and sending `model=""` makes the provider
    /// reject every transcription.
    pub fn with_transcription_model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        if !model.trim().is_empty() {
            self.transcription_model = model;
        }
        self
    }

    /// Model used for image description (`llm.openai_compatible.vision_model`).
    /// `None` or empty uses the chat model.
    #[must_use]
    pub fn with_vision_model(mut self, model: Option<String>) -> Self {
        self.vision_model = model;
        self
    }

    /// Dump every request and response body to stderr (`llm.debug_requests`).
    #[must_use]
    pub fn with_debug_requests(mut self, enabled: bool) -> Self {
        self.debug_requests = enabled;
        self
    }

    /// Allow answer calls to stream their text deltas (`llm.answer_streaming`).
    #[must_use]
    pub fn with_streaming(mut self, enabled: bool) -> Self {
        self.streaming = enabled;
        self
    }

    /// Build the authorization header value
    fn auth_header(&self) -> String {
        format!("Bearer {}", self.api_key)
    }

    /// Enable Azure OpenAI mode by setting the API version. An empty/whitespace
    /// value is treated as unset (stays on the standard OpenAI path). In Azure
    /// mode the `base_url` is expected to be the deployment endpoint
    /// (`https://<resource>.openai.azure.com/openai/deployments/<deployment>`),
    /// so `{base_url}/chat/completions?api-version=<v>` is the Azure request URL.
    pub fn with_api_version(mut self, api_version: impl Into<String>) -> Self {
        let v = api_version.into();
        let trimmed = v.trim();
        // Store trimmed: `endpoint_url` interpolates this raw, so trailing
        // whitespace would percent-encode to `?api-version=...%20` and Azure
        // 400s every request. (Matches the embedding path's api-version handling.)
        self.api_version = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
        // The api-version is part of the endpoint's identity, and both memories
        // below describe *an endpoint*: which request shapes it answers, and how
        // far constrained decoding had to be demoted for each schema. They are
        // shared across clones on purpose, so retargeting one clone at a
        // different Azure api-version would otherwise let it inherit — and keep
        // writing into — observations made against the other one. That matters
        // most for `json_schema_memo`, whose whole non-strict rung exists
        // because api-versions differ on `strict`: a demotion observed on an
        // older version would silently disable constrained decoding on a newer
        // one. Starting fresh is always safe; the worst case is re-discovering
        // what was already known.
        self.cascade_probe = Arc::new(CascadeProbe::new());
        self.json_schema_memo = Arc::new(JsonSchemaMemo::default());
        self
    }

    /// Build a request URL for `path`, appending `api-version=<v>` in Azure mode.
    ///
    /// `path` is appended to the base URL's **path segments**, not by raw string
    /// concatenation. This matters when `base_url` already carries a query — e.g.
    /// an Azure portal endpoint copied with a trailing `?api-version=...`: a naive
    /// `{base_url}/{path}` would splice `chat/completions` into the *query* value
    /// (`?api-version=…/chat/completions`), leaving the request path without
    /// `/chat/completions` so every request 404s. Building on the parsed path
    /// keeps the existing query and the route segment separate.
    ///
    /// The api-version is then added through `Url::query_pairs_mut`, so the query
    /// separator is chosen correctly even if `base_url` already carries a query
    /// (no malformed double-`?`) and the value is percent-encoded rather than
    /// interpolated raw. Any `api-version` already present on `base_url` (e.g. a
    /// copied Azure portal "Target URI") is dropped first so the request never
    /// carries duplicate/conflicting `api-version` params — the configured
    /// `LLM_API_VERSION` wins, and other query params are preserved. If `base_url`
    /// does not parse as a URL we fall back to a manual append that still picks
    /// `?` vs `&` from the existing query, so the api-version is never silently
    /// dropped (Azure 400s without it).
    fn endpoint_url(&self, path: &str) -> String {
        if let Ok(mut url) = reqwest::Url::parse(&self.base_url) {
            if let Ok(mut segments) = url.path_segments_mut() {
                // Drop a trailing empty segment (a base_url ending in `/`) before
                // extending so we never emit `//`. The constructor trims one
                // trailing slash, but a bare-host base_url (`https://x.com`) still
                // parses with a single empty segment.
                segments
                    .pop_if_empty()
                    .extend(path.split('/').filter(|s| !s.is_empty()));
            }
            // A cannot-be-a-base URL (e.g. `mailto:`) has no path segments; that
            // never happens for the http(s) endpoints we accept, so leave it.
            if let Some(v) = &self.api_version {
                // Preserve every existing query pair EXCEPT a stray `api-version`,
                // then append the configured one, so a base_url that already
                // carries `api-version=...` yields exactly one (the configured
                // value wins) rather than a duplicate Azure may reject.
                let preserved: Vec<(String, String)> = url
                    .query_pairs()
                    .filter(|(k, _)| k != "api-version")
                    .map(|(k, val)| (k.into_owned(), val.into_owned()))
                    .collect();
                url.query_pairs_mut()
                    .clear()
                    .extend_pairs(preserved)
                    .append_pair("api-version", v);
            }
            return url.into();
        }
        // base_url did not parse as a URL: fall back to a raw append that still
        // chooses `?` vs `&` so the api-version is never silently dropped.
        let base = format!("{}/{path}", self.base_url);
        match &self.api_version {
            Some(v) => {
                let sep = if base.contains('?') { '&' } else { '?' };
                format!("{base}{sep}api-version={v}")
            }
            None => base,
        }
    }

    /// Apply the provider's auth header: `api-key` for Azure, `Authorization:
    /// Bearer` for standard OpenAI / OpenAI-compatible endpoints.
    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_version {
            Some(_) => req.header("api-key", &self.api_key),
            None => req.header("Authorization", self.auth_header()),
        }
    }

    /// Whether to request non-thinking mode for local Qwen OpenAI-compatible endpoints.
    fn should_disable_thinking(&self) -> bool {
        self.model.to_lowercase().starts_with("qwen") && !self.base_url.contains("api.openai.com")
    }

    /// True for OpenAI reasoning-model families (`gpt-5*`, `o1*`, `o3*`, `o4*`)
    /// that reject `temperature`/`top_p`/`frequency_penalty`/`presence_penalty`
    /// overrides and require `max_completion_tokens` in place of `max_tokens`.
    ///
    /// Returns the value classified once at construction (see
    /// [`compute_reasoning_model`]); no per-call URL parsing.
    fn is_reasoning_model(&self) -> bool {
        self.reasoning_model
    }

    /// Insert `max_tokens` (or `max_completion_tokens` on reasoning models) into a
    /// request body if `value` is `Some`.
    fn write_max_tokens(&self, body: &mut Value, value: Option<u32>) {
        if let Some(v) = value {
            let key = if self.is_reasoning_model() {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body[key] = json!(v);
        }
    }

    /// `finish_reason` values meaning the answer was cut off at the output budget
    /// rather than finishing on its own.
    ///
    /// OpenAI and vLLM report `length`. Some OpenAI-compatible gateways front an
    /// Anthropic backend and echo its `max_tokens` spelling instead, so both are
    /// treated as truncation.
    fn is_length_truncated(choice: &OpenAIChoice) -> bool {
        matches!(
            choice.finish_reason.as_deref(),
            Some("length") | Some("max_tokens")
        )
    }

    /// The output budget that will actually reach the provider, or `0` when the
    /// request carries no cap and none can be inferred.
    ///
    /// Reading the body alone is not enough. [`apply_extra_args`](Self::apply_extra_args)
    /// merges `LLM_ARGS` inside `call_api`, *after* this request is built, and it
    /// only fills keys that are absent — so a body with no cap is not uncapped, it
    /// may still carry an `LLM_ARGS` budget on the wire. Writing a key here would
    /// suppress that value; a raise computed from the body alone could therefore
    /// *lower* the budget that just truncated, and re-truncate at a smaller one.
    ///
    /// `0` means genuinely unknown — the provider's own default applies. That is
    /// the common case on the structured-output path, because the cognify call
    /// sites deliberately pass `max_tokens: None` for Python parity (Baseten then
    /// defaults to 4096). Reporting it as `0` is what lets the first truncation
    /// replace that silent default with an explicit ceiling.
    fn effective_output_budget(&self, body: &Value) -> u32 {
        let key = if self.is_reasoning_model() {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        if let Some(explicit) = body[key].as_u64() {
            return explicit as u32;
        }
        // Absent from the body: `apply_extra_args` may still supply one. It folds
        // a bare `max_tokens` into `max_completion_tokens` for reasoning models,
        // so accept either spelling there.
        let from_extra_args = if self.is_reasoning_model() {
            self.extra_args
                .get("max_completion_tokens")
                .or_else(|| self.extra_args.get("max_tokens"))
        } else {
            self.extra_args.get(key)
        };
        from_extra_args.and_then(|v| v.as_u64()).unwrap_or(0) as u32
    }

    /// React to a length-truncated structured-output attempt by raising the
    /// request's output budget, or fail terminally when it cannot be raised.
    ///
    /// Re-asking at the budget that just truncated would truncate at the same
    /// point, so the next attempt is sent at the configured
    /// `llm_max_completion_tokens` ceiling. Returns the reason to carry into the
    /// corrective instruction, and the new budget so later cascade modes inherit
    /// it (they rebuild their bodies from `opts` and would otherwise drop back to
    /// the budget that already failed).
    ///
    /// Two cases are terminal rather than raised:
    ///
    /// - **The caller set `max_tokens` itself.** Overriding it would silently bill
    ///   a much larger completion than was asked for — the HTTP `custom-prompt`
    ///   route forwards client-supplied budgets straight into structured output,
    ///   so a client requesting 200 tokens could be re-issued at the ceiling.
    ///   A deliberate budget is treated as a constraint, not a suggestion.
    /// - **The ceiling is no higher than the budget that just truncated.** Raising
    ///   is impossible and falling through to another request *mode* cannot help,
    ///   because the legacy and JSON-mode requests carry the same budget and
    ///   truncate identically.
    ///
    /// `observed_completion_tokens` is `usage.completion_tokens` from the
    /// truncated response, and it is what makes the second test sound when the
    /// request carried no cap of its own (SDK-581). There,
    /// [`effective_output_budget`](Self::effective_output_budget) reports `0`
    /// meaning "unknown, the provider's own default applied" — and `0` is not
    /// smaller than the ceiling in any useful sense. Comparing the ceiling against
    /// `0` therefore always looked like headroom, so the response to a truncation
    /// was to write the ceiling over a provider default that may well have been
    /// *larger*, shrinking the budget and re-truncating, while the reason string
    /// still announced a raise. The tokens the provider actually spent before
    /// cutting the answer off are a lower bound on the budget it applied, so they
    /// stand in for the unknown.
    ///
    /// When the provider reports no usage the bound is unavailable and the old
    /// behaviour stands — write the ceiling and try — but the reason string then
    /// says only what was sent, because there is nothing to claim an increase
    /// against.
    ///
    /// **Known gap.** That fallback is the unfixed case: with no cap on the
    /// request and no usage in the response, nothing here can tell whether the
    /// ceiling is larger than the provider default it is about to overwrite, so
    /// the shrink-and-re-truncate is still reachable. `usage` is optional in the
    /// response because OpenAI-compatible servers (llama.cpp, older Ollama, some
    /// gateways) omit it, so which behaviour applies is chosen by the provider
    /// rather than by configuration. Closing it needs a budget the request can
    /// state rather than infer — see SDK-538, which changes which layer supplies
    /// the cap this reads.
    ///
    /// Mirrors the Anthropic adapter, which has rejected a `stop_reason ==
    /// "max_tokens"` response since it shipped, with one deliberate difference:
    /// Anthropic raises over a caller-supplied budget, this does not.
    fn raise_budget_after_truncation(
        &self,
        body: &mut Value,
        mode: &str,
        caller_requested: Option<u32>,
        observed_completion_tokens: Option<u32>,
    ) -> LlmResult<(String, u32)> {
        let current = self.effective_output_budget(body);
        let ceiling = self.max_completion_tokens().max(1);

        if let Some(requested) = caller_requested {
            return Err(LlmError::InvalidResponse(format!(
                "{mode} structured output was truncated at the caller-requested \
                 {requested}-token output budget before the JSON object was complete. An \
                 explicit max_tokens is not raised automatically; request a larger one"
            )));
        }

        // The budget that actually truncated, as far as it can be known: the cap
        // on the request if it carried one, otherwise the tokens the provider
        // spent before cutting off. `0` means neither is available.
        let truncated_at = current.max(observed_completion_tokens.unwrap_or(0));

        if ceiling <= truncated_at {
            // Name the budget that actually truncated, not the ceiling — they
            // differ whenever an option-less call sends the structured-output
            // default while a lower ceiling is configured, and pointing at the
            // ceiling there sends the operator to raise a setting that changes
            // nothing.
            let what = if current > 0 {
                format!("its {current}-token output budget")
            } else {
                // No cap of our own: `truncated_at` came from the response, so it
                // describes the provider's default rather than a configured value.
                format!("the provider's default output budget, after {truncated_at} tokens")
            };
            return Err(LlmError::InvalidResponse(format!(
                "{mode} structured output was truncated at {what} before the JSON object was \
                 complete, and the configured ceiling (llm_max_completion_tokens = {ceiling}) \
                 is no higher, so the budget cannot be raised automatically. Raise \
                 LLM_MAX_COMPLETION_TOKENS above {truncated_at}, or set a larger cap with \
                 LLM_ARGS='{{\"max_tokens\": N}}' (CLI and SDK only — the HTTP server does not \
                 read LLM_ARGS)"
            )));
        }

        self.write_max_tokens(body, Some(ceiling));
        // Only claim a raise against a budget that is actually known. On the
        // no-cap path with no usage reported, `truncated_at` is 0 and the previous
        // budget is whatever the provider chose — asserting an increase over it
        // would be unverifiable, and the number quoted was never the budget that
        // truncated. Say what was sent instead.
        let reason = if truncated_at > 0 {
            let previous = if current > 0 {
                format!("{current}-token")
            } else {
                format!("{truncated_at}-token provider-default")
            };
            format!(
                "the previous answer was cut off at the {previous} output budget before the \
                 JSON object was complete; the budget has been raised to {ceiling}"
            )
        } else {
            format!(
                "the previous answer was cut off at the provider's default output budget \
                 before the JSON object was complete; this attempt asks for {ceiling}"
            )
        };
        Ok((reason, ceiling))
    }

    /// Call the OpenAI chat completions API, retrying on transient network/server errors.
    ///
    /// Retries up to `self.network_retries` times with exponential backoff (1 s, 2 s, 4 s …
    /// capped at 30 s) on:
    /// - Network-level failures (connection refused, timeout, etc.)
    /// - HTTP 429 (rate limit exceeded), unless the body reads as quota/billing
    ///   exhaustion, which no wait can fix
    /// - HTTP 5xx (server errors) **except 501**
    ///
    /// Errors on HTTP 400, 401, 402, 404 and 501 are returned immediately
    /// without retrying. 501 is the odd one in that list and is load-bearing:
    /// HTTP defines it as the server lacking the capability, and the
    /// structured-output demotion ladder needs to *see* it — retried, it would
    /// arrive as `MaxRetriesExceeded`, which that cascade treats as fatal.
    async fn call_api(&self, request_body: Value) -> LlmResult<OpenAIResponse> {
        self.call_api_before(request_body, None).await
    }

    /// Send a chat request with no aggregate deadline.
    ///
    /// Delegates to the instrumented
    /// [`send_chat_request_before`](Self::send_chat_request_before) so both entry
    /// points produce exactly one `llm.api_call` span. The attribute deliberately
    /// lives on the callee rather than here: the structured-output and chat paths
    /// reach the transport through `call_api_before`, never through this wrapper,
    /// so instrumenting the wrapper would drop the span on every call that
    /// matters.
    async fn send_chat_request(&self, request_body: Value) -> LlmResult<OpenAIResponse> {
        self.send_chat_request_before(request_body, None).await
    }

    /// [`call_api`](Self::call_api) with an absolute ceiling on when the
    /// transport retry ladder may still start another attempt.
    ///
    /// Structured output passes its aggregate budget down here so the ladder is
    /// covered too. Without it the cascade guards bound only the *gaps* between
    /// attempts, while the ladder inside one attempt kept retrying — with its own
    /// `min_retry_elapsed` floor and 8-128s backoff — past a spent budget.
    async fn call_api_before(
        &self,
        mut request_body: Value,
        deadline: Option<Instant>,
    ) -> LlmResult<OpenAIResponse> {
        // Merge configured `LLM_ARGS` (Python `llm_config.llm_args`) into every
        // chat-completion / structured-output request. Only fills keys the request
        // does not already set, so explicit parameters win — Python's
        // `{**self.llm_args, **kwargs}`. Scoped to the chat/structured paths: the
        // transcription (vision) path calls `send_chat_request` directly so a
        // graph-extraction `LLM_ARGS` (e.g. a large `max_tokens`) never leaks into
        // an image-description request.
        self.apply_extra_args(&mut request_body);
        self.send_chat_request_before(request_body, deadline).await
    }

    /// Perform the actual chat-completions HTTP POST, retrying on transient
    /// network/server errors. Does *not* merge [`extra_args`](Self::extra_args) —
    /// callers that want the `LLM_ARGS` merge go through [`call_api`](Self::call_api).
    #[instrument(
        name = "llm.api_call",
        level = "info",
        skip(self, request_body, deadline),
        fields(
            url = tracing::field::Empty,
            cognee.llm.model = self.model.as_str(),
            cognee.llm.provider = "openai",
        ),
    )]
    async fn send_chat_request_before(
        &self,
        request_body: Value,
        deadline: Option<Instant>,
    ) -> LlmResult<OpenAIResponse> {
        self.send_chat_request_inner(request_body, deadline, None)
            .await
    }

    /// The streaming twin of
    /// [`send_chat_request_before`](Self::send_chat_request_before): the same
    /// `llm.api_call` span, so a streamed answer is traced like a blocking one.
    #[instrument(
        name = "llm.api_call",
        level = "info",
        skip(self, request_body, sink),
        fields(
            url = tracing::field::Empty,
            cognee.llm.model = self.model.as_str(),
            cognee.llm.provider = "openai",
        ),
    )]
    async fn send_chat_request_streaming(
        &self,
        request_body: Value,
        sink: &dyn DeltaSink,
    ) -> LlmResult<OpenAIResponse> {
        self.send_chat_request_inner(request_body, None, Some(sink))
            .await
    }

    /// The chat-completions transport shared by the blocking and the streaming
    /// path. With `stream` set the request is a `stream: true` one and the
    /// success body is consumed as SSE, each content delta pushed into the sink;
    /// the result is folded into the same [`OpenAIResponse`] a blocking call
    /// yields, so the retry ladder, status mapping and pacing are shared.
    async fn send_chat_request_inner(
        &self,
        request_body: Value,
        deadline: Option<Instant>,
        stream: Option<&dyn DeltaSink>,
    ) -> LlmResult<OpenAIResponse> {
        let url = self.endpoint_url("chat/completions");
        tracing::Span::current().record("url", url.as_str());
        let debug_enabled = self.debug_requests;
        // Whether this is a constrained-decoding request; decides what a 501
        // means (see the status mapping below).
        let constrained = request_body
            .pointer("/response_format/type")
            .and_then(Value::as_str)
            == Some("json_schema");

        if debug_enabled {
            let pretty_request = serde_json::to_string_pretty(&request_body)
                .unwrap_or_else(|_| request_body.to_string());
            eprintln!("\n[COGNEE_DEBUG_LLM_REQUEST] POST {url}\n{pretty_request}\n");
        }

        let mut last_error = LlmError::NetworkError("No attempt made".to_string());
        let budget = self.retry_budget();
        let pacer = self.pacer();
        // Wall clock for the whole call, started before the loop and so before
        // both the pacer's admission wait and the in-flight queue below. It is
        // what the logs and the deadline errors report, and time queued is time
        // the caller is blocked, so it must include the waits.
        //
        // The retry *floor* is measured off it minus `queued_for_permit` — see
        // there. `deadline` needs no clock of its own: it arrives as an absolute
        // `Instant` fixed by the caller, so it already counts every wait.
        let started = Instant::now();
        // Time this call has spent queued for an in-flight permit, subtracted
        // from the elapsed time handed to `RetryBudget::is_exhausted`.
        //
        // That predicate is `attempts >= min_attempts && elapsed >= min_elapsed`,
        // so a *larger* elapsed can only exhaust the budget earlier, and
        // `min_elapsed` (`LLM_MIN_RETRY_SECONDS`) is a "keep retrying for at
        // least this long" resilience guarantee rather than a deadline. Charging
        // queue time against it silently weakens it: with `LLM_NETWORK_RETRIES=2` and
        // a 240s floor, a call that spent 300s waiting for a permit would stop
        // after its second attempt with no actual retrying done at all. The
        // aggregate deadline above is the mechanism that bounds total time; this
        // floor is not.
        let mut queued_for_permit = Duration::ZERO;
        // `Retry-After` from the previous attempt. A usable hint replaces the
        // computed backoff outright — including when it asks for less, since the
        // provider knows when its own window resets. See `retry::retry_after_hint`
        // for which hints count as usable.
        let mut retry_after: Option<Duration> = None;
        let mut attempt: u32 = 0;

        loop {
            debug!(attempt, "LLM API attempt");
            if attempt > 0 {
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
                            "LLM request abandoned after {:.0}s with {attempt} attempt(s): the \
                             call's aggregate budget (LLM_REQUEST_DEADLINE_SECONDS) was spent \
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
                    "LLM request failed, retrying",
                );
                tokio::time::sleep(delay).await;
            }

            // How long this attempt may spend waiting to be dispatched. `None`
            // on the first attempt and when no deadline is set; otherwise
            // whatever is left of the budget, which may legitimately be zero —
            // see `crate::retry::dispatch_budget`.
            let dispatch_budget =
                || crate::retry::dispatch_budget(attempt, deadline, Instant::now());

            // Admission sits INSIDE the retry loop, so an overload episode
            // opened by any concurrent request throttles the remaining attempts
            // of calls already in flight. This mirrors Python entering the
            // limiter context manager inside tenacity.
            //
            // This first admission is the one that can pace a caller *without*
            // an in-flight permit in hand, which is why it comes before the
            // queue below: parking in the bucket while holding a permit idles
            // the pool during exactly the episode the pacer is draining. Its
            // return value records whether it actually cost a token — the second
            // admission after the queue reads it.
            //
            // Bounded by what is left of the aggregate budget: the bucket can
            // hold a caller for a whole overload cooldown, and doing that on an
            // attempt with no budget left overshoots the documented ceiling
            // before a socket is even opened. `admit_within` refuses instead of
            // pacing past the budget, and releases the token it did not spend.
            let paced_before_queue = match pacer.as_deref() {
                Some(pacer) => match pacer.admit_within(dispatch_budget()).await {
                    Some(paced) => paced,
                    None => {
                        return Err(crate::retry::dispatch_budget_spent(
                            "LLM",
                            started.elapsed(),
                            attempt,
                            &last_error,
                        ));
                    }
                },
                None => false,
            };

            // Transport-level concurrency ceiling, the analogue of the
            // connection-pool bound every Python HTTP client sets (see
            // `crate::in_flight`). Acquired *after* the pacer has admitted this
            // attempt and dropped at the end of the iteration, so a permit
            // covers only the window in which a socket actually exists. Taking
            // it before `admit()` would let requests parked in a 900s cooldown
            // hold permits they are not using, so the semaphore would count
            // sleepers as sockets and stall every other caller in the process.
            // A retry re-queues for a permit, which is correct: it opens a new
            // socket, so it is a new claim on the ceiling.
            let permit_queue_started = Instant::now();
            let _in_flight =
                match crate::in_flight::acquire_in_flight_within(dispatch_budget()).await {
                    Ok(permit) => permit,
                    Err(_) => {
                        return Err(crate::retry::dispatch_budget_spent(
                            "LLM",
                            started.elapsed(),
                            attempt,
                            &last_error,
                        ));
                    }
                };
            queued_for_permit += permit_queue_started.elapsed();

            // The pacer's contract is admission *immediately before the send*
            // (`cognee_utils::pacing` module docs) and the queue above breaks it.
            // Pacing is off by default, so N callers clear `admit()` on the fast
            // path in one go and then pile up on the semaphore; the first reply
            // is a 429, `record_overload` opens the 900s episode — and every
            // caller already past the pacer still fires one unpaced send at a
            // provider that has just said it is overloaded. That burst is what
            // opened the episode, and the queue would let it through again.
            //
            // Skipped when the admission above actually paced this attempt: that
            // caller has spent its token, and a second one would both halve the
            // configured rate during an episode and park it in the bucket with a
            // permit in hand — the failure the ordering above exists to avoid.
            // So an attempt costs exactly one token, and the only wait ever held
            // under a permit is the one no ordering can remove: an episode that
            // opened while this caller sat in the queue.
            if !paced_before_queue
                && let Some(pacer) = pacer.as_deref()
                && pacer.admit_within(dispatch_budget()).await.is_none()
            {
                return Err(crate::retry::dispatch_budget_spent(
                    "LLM",
                    started.elapsed(),
                    attempt,
                    &last_error,
                ));
            }

            attempt += 1;
            if let Some(sink) = stream {
                sink.begin_attempt();
            }

            let response = match self
                .apply_auth(self.client.post(&url))
                .header("Content-Type", "application/json")
                .json(&request_body)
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
                // Read the hint before the body is consumed.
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

                // A 429 carrying quota/billing wording is terminal, not a rate
                // limit: no wait makes an exhausted balance succeed. Python
                // classifies these the same way via `is_quota_or_billing_error`.
                let quota_exhausted =
                    code == 429 && crate::retry::is_quota_or_billing_error(&error_body);

                let err = match code {
                    401 => LlmError::AuthenticationError(error_body),
                    402 => LlmError::PaymentRequired(error_body),
                    404 => LlmError::ModelNotFound(error_body),
                    429 if quota_exhausted => LlmError::PaymentRequired(error_body),
                    429 => LlmError::RateLimitExceeded(error_body),
                    400 => LlmError::InvalidResponse(format!("Bad request: {error_body}")),
                    // 501 on a constrained-decoding request (`response_format:
                    // json_schema`) is the endpoint refusing that request
                    // shape — what Baseten's gpt-oss-120b answers to every such
                    // request. Typed rather than folded into `ApiError` so the
                    // structured-output demotion ladder can recognise "this
                    // endpoint will not accept this request shape" without
                    // pattern-matching on a formatted string, and terminal
                    // below so that ladder can fire.
                    501 if constrained => LlmError::FeatureNotSupported(error_body),
                    // Any other 501 is a failed answer, not a refused shape:
                    // Baseten returns the very same `{"error":"Error making
                    // prediction"}` when a tool-call, function or JSON-mode
                    // request — shapes it serves — fails mid-generation, and the
                    // same request succeeds when re-sent (SDK-938, where this
                    // was killing whole cassette recordings). Retried like any
                    // other 5xx, as Python does: its terminal set has no 501.
                    _ => LlmError::ApiError(format!("HTTP {status}: {error_body}")),
                };

                // Non-retryable: bad request, auth, billing (402), unknown model
                // (404), quota exhaustion, and a 501 on a constrained request.
                // The first five mirror Python's terminal set in
                // `should_retry_llm_exception`; retrying any of them only burns
                // the budget a recoverable error will need. The constrained 501
                // is a Rust-only addition: it is a refused request shape, which
                // no wait changes, and it matters that it is terminal — a
                // retried 501 arrives as `MaxRetriesExceeded`, which the
                // structured-output cascade treats as fatal, so the json_schema
                // demotion could never fire and the mode would fail the call
                // instead of falling back. Every other 501 is retried (above).
                if matches!(code, 400..=402 | 404)
                    || (code == 501 && constrained)
                    || quota_exhausted
                {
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

            if let Some(sink) = stream {
                let streamed = Self::consume_sse(response, sink).await;
                if debug_enabled {
                    match &streamed {
                        Ok(folded) => eprintln!(
                            "\n[COGNEE_DEBUG_LLM_RESPONSE] POST {url} (streamed)\n{folded:?}\n"
                        ),
                        Err(failure) => eprintln!(
                            "\n[COGNEE_DEBUG_LLM_RESPONSE] POST {url} (stream failed)\n{}\n",
                            failure.error
                        ),
                    }
                }
                match streamed {
                    Ok(folded) => return Ok(folded),
                    Err(failure) => {
                        // A body read that timed out is the same overload signal
                        // as a send that timed out (above): Python's stream is
                        // iterated inside the rate limiter for exactly this.
                        if failure.timed_out
                            && let Some(pacer) = pacer.as_deref()
                        {
                            pacer.record_overload("timeout");
                        }
                        // A failure mid-stream retries the whole call, as Python's
                        // tenacity does; `begin_attempt` then emits `reset`.
                        last_error = failure.error;
                        if budget.is_exhausted(
                            attempt,
                            started.elapsed().saturating_sub(queued_for_permit),
                        ) {
                            break;
                        }
                        continue;
                    }
                }
            }

            let response_body = response.text().await.map_err(|e| {
                LlmError::DeserializationError(format!("Failed to read response body: {e}"))
            })?;

            if debug_enabled {
                eprintln!("\n[COGNEE_DEBUG_LLM_RESPONSE] POST {url}\n{response_body}\n");
            }

            return serde_json::from_str::<OpenAIResponse>(&response_body).map_err(|e| {
                LlmError::DeserializationError(format!(
                    "Failed to parse response: {e}. Raw body: {response_body}"
                ))
            });
        }

        Err(LlmError::MaxRetriesExceeded(format!(
            "LLM request failed after {} attempt(s) over {:.1}s: {}",
            attempt,
            started.elapsed().as_secs_f64(),
            last_error
        )))
    }

    /// The chat-completions request body for a plain-text generation, shared by
    /// the blocking and the streaming path so the two cannot drift.
    fn build_generate_request(
        &self,
        messages: &[Message],
        options: Option<GenerationOptions>,
    ) -> Value {
        let opts = self.resolve_options(options);

        let mut request_body = json!({
            "model": self.model,
            "messages": Self::convert_messages(messages),
        });

        // Add optional parameters. Reasoning models (gpt-5*/o1*/o3*/o4*)
        // reject sampling overrides and only accept `max_completion_tokens`.
        if !self.is_reasoning_model() {
            if let Some(temp) = opts.temperature {
                request_body["temperature"] = json!(temp);
            }
            if let Some(top_p) = opts.top_p {
                request_body["top_p"] = json!(top_p);
            }
            if let Some(freq_penalty) = opts.frequency_penalty {
                request_body["frequency_penalty"] = json!(freq_penalty);
            }
            if let Some(pres_penalty) = opts.presence_penalty {
                request_body["presence_penalty"] = json!(pres_penalty);
            }
        }
        self.write_max_tokens(&mut request_body, opts.max_tokens);
        if let Some(stop) = opts.stop
            && !stop.is_empty()
        {
            request_body["stop"] = json!(stop);
        }

        if self.should_disable_thinking() {
            request_body["think"] = json!(false);
            request_body["reasoning"] = json!({"effort": "none"});
        }

        request_body
    }

    /// Fold a chat response into a [`GenerationResponse`] (first choice).
    fn generation_response(response: OpenAIResponse) -> LlmResult<GenerationResponse> {
        let choice = response
            .choices
            .first()
            .ok_or_else(|| LlmError::InvalidResponse("No choices in response".to_string()))?;

        Ok(GenerationResponse {
            content: choice.message.content.clone().unwrap_or_default(),
            model: response.model,
            finish_reason: choice.finish_reason.clone(),
            usage: response.usage.map(|u| TokenUsage {
                prompt_tokens: u.prompt_tokens,
                completion_tokens: u.completion_tokens,
                total_tokens: u.total_tokens,
            }),
        })
    }

    /// Read a `stream: true` chat-completions body, pushing each `delta.content`
    /// string into `sink`, and fold it into one [`OpenAIResponse`].
    ///
    /// Mirrors Python's `stream_text_completion` (litellm over the OpenAI SDK's
    /// `AsyncStream`): chunks with no `choices` (the trailing usage chunk) and
    /// chunks without a text delta are skipped, and an empty answer is
    /// returned, never raised (the blocking path also yields `""`).
    ///
    /// Failures, all retried by the caller like any mid-stream failure:
    /// - an in-stream `data: {"error": ...}` chunk (the SDK raises `APIError`),
    ///   and a `finish_reason: "error"` chunk (litellm raises on it);
    /// - a body that ends with neither `[DONE]` nor any `finish_reason`. The
    ///   SDK accepts a clean close without `[DONE]`, and so does this when a
    ///   choice finished; but a stream that never finished is a truncated
    ///   answer, and the recall SSE `final` event is authoritative, so it must
    ///   not carry a partial answer as if it were whole (deliberate deviation).
    ///
    /// A provider that ignores `stream: true` answers a JSON body. Python's SDK
    /// finds no `data:` lines in it and returns `""`; here a non-SSE
    /// `Content-Type` is parsed as the blocking JSON response instead, and its
    /// answer is pushed to `sink` as a single delta so the consumer still sees
    /// the text it will receive in `final`.
    async fn consume_sse(
        response: reqwest::Response,
        sink: &dyn DeltaSink,
    ) -> Result<OpenAIResponse, StreamFailure> {
        use futures_util::StreamExt;

        let is_event_stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_none_or(|value| {
                value
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
            });
        if !is_event_stream {
            let body = response.text().await.map_err(StreamFailure::transport)?;
            let folded = parse_unstreamed_body(&body)?;
            if let Some(content) = folded
                .choices
                .first()
                .and_then(|choice| choice.message.content.as_deref())
                .filter(|content| !content.is_empty())
            {
                sink.delta(content);
            }
            return Ok(folded);
        }

        let mut parser = SseFold::default();
        let mut bytes = response.bytes_stream();
        while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(StreamFailure::transport)?;
            parser.feed(&chunk, sink);
            if parser.done || parser.error.is_some() {
                break;
            }
        }
        parser.finish(sink);
        if let Some(error) = parser.error.take() {
            return Err(StreamFailure::from(LlmError::ApiError(format!(
                "LLM stream reported an error: {error}"
            ))));
        }
        if !parser.done && parser.finish_reason.is_none() {
            return Err(StreamFailure::from(LlmError::NetworkError(
                "LLM stream ended before the answer finished (no [DONE], no finish_reason)"
                    .to_string(),
            )));
        }
        Ok(parser.into_response())
    }

    /// Convert our Message type to OpenAI's format
    fn convert_messages(messages: &[Message]) -> Vec<Value> {
        messages
            .iter()
            .map(|msg| {
                json!({
                    "role": match msg.role {
                        MessageRole::System => "system",
                        MessageRole::User => "user",
                        MessageRole::Assistant => "assistant",
                    },
                    "content": msg.content
                })
            })
            .collect()
    }

    /// Convert JSON Schema to an example JSON with placeholder values
    /// This is clearer for LLMs than showing the full schema
    fn schema_to_example(schema: &Value) -> String {
        fn create_example(value: &Value, definitions: Option<&Value>) -> Value {
            match value {
                Value::Object(obj) => {
                    // Handle $ref references
                    if let Some(ref_str) = obj.get("$ref").and_then(|v| v.as_str())
                        && let Some(def_name) = ref_str
                            .strip_prefix("#/$defs/")
                            .or_else(|| ref_str.strip_prefix("#/definitions/"))
                        && let Some(defs) = definitions
                        && let Some(def) = defs.get(def_name)
                    {
                        return create_example(def, definitions);
                    }

                    // Get the type of this field
                    let type_val = obj.get("type");

                    // Handle arrays
                    if let Some(Value::String(t)) = type_val
                        && t == "array"
                    {
                        if let Some(items) = obj.get("items") {
                            // Return array with one example item
                            return json!([create_example(items, definitions)]);
                        }
                        return json!([]);
                    }

                    // Handle objects with properties
                    if let Some(props) = obj.get("properties")
                        && let Value::Object(props_obj) = props
                    {
                        let mut result = serde_json::Map::new();
                        for (key, val) in props_obj {
                            result.insert(key.clone(), create_example(val, definitions));
                        }
                        return Value::Object(result);
                    }

                    // Handle primitive types
                    if let Some(Value::String(t)) = type_val {
                        return match t.as_str() {
                            "string" => json!("example"),
                            "number" | "integer" => json!(0),
                            "boolean" => json!(false),
                            _ => json!(null),
                        };
                    }

                    // Handle union types (e.g., ["string", "null"])
                    if let Some(Value::Array(types)) = type_val {
                        for t in types {
                            if let Value::String(type_str) = t
                                && type_str != "null"
                            {
                                return match type_str.as_str() {
                                    "string" => json!("example"),
                                    "number" | "integer" => json!(0),
                                    "boolean" => json!(false),
                                    _ => json!(null),
                                };
                            }
                        }
                    }

                    json!(null)
                }
                _ => value.clone(),
            }
        }

        let definitions = schema.get("$defs").or_else(|| schema.get("definitions"));
        let example = create_example(schema, definitions);

        serde_json::to_string_pretty(&example).unwrap_or_else(|_| "{}".to_string())
    }

    /// Recompute the schema's top-level `required` array to list every property
    /// whose subschema carries no literal `"default"` key — a port of
    /// instructor's `generate_openai_schema` (`instructor/processing/schema.py`),
    /// which cognee's Python side relies on for its default `Mode.TOOLS` path.
    ///
    /// Why this matters: Python's pydantic emits no schema `"default"` for
    /// `default_factory` fields, so instructor's rewrite re-adds them to
    /// `required`, which is what makes the model reliably populate fields like
    /// `KnowledgeGraph.edges` on the *non-strict* tool-calling path. Rust/schemars
    /// already derives an equivalent `required` from the absence of
    /// `#[serde(default)]`, so for a correctly-derived schema this is a no-op; it
    /// exists to guarantee that parity holds for every response model. Unlike
    /// instructor, which sorts `required`, the list keeps property order, as
    /// Pydantic's own schema does.
    ///
    /// Deliberately shallow: only the top-level `required` is recomputed. It does
    /// NOT recurse into `$defs`, set `additionalProperties:false`, or add
    /// `strict:true` — those drive grammar-constrained decoding and make Baseten's
    /// gpt-oss-120b return HTTP 501 (see the note in `structured_output_impl`).
    /// The mild top-level rewrite is verified to be accepted by Baseten.
    fn recompute_top_level_required(schema: &Value) -> Value {
        let mut schema = schema.clone();
        let Some(props) = schema.get("properties").and_then(Value::as_object) else {
            return schema;
        };
        let required: Vec<String> = props
            .iter()
            .filter(|(_, subschema)| subschema.get("default").is_none())
            .map(|(name, _)| name.clone())
            .collect();
        if let Some(obj) = schema.as_object_mut() {
            if required.is_empty() {
                obj.remove("required");
            } else {
                obj.insert("required".to_string(), json!(required));
            }
        }
        schema
    }

    /// Append a corrective instruction so the next attempt carries the failure
    /// reason. Thin wrapper over the shared
    /// [`crate::schema::append_corrective_instruction`] naming the forced tool as
    /// OpenAI addresses it (a `function` call). `name` is the one the request
    /// declared, from [`crate::schema::schema_name`].
    fn append_corrective_instruction(request: &mut Value, reason: Option<&str>, name: &str) {
        crate::schema::append_corrective_instruction(request, reason, name, "function");
    }

    /// The constrained-decoding counterpart of
    /// [`Self::append_corrective_instruction`].
    ///
    /// A `response_format: json_schema` request carries no tool and no function,
    /// so the shared "call the `extract_structured_data` function again"
    /// directive names something the model cannot see. This reuses the shared
    /// failure preamble — [`crate::schema::corrective_reason_detail`], so the
    /// "why the last attempt failed" wording stays identical across providers
    /// and modes — and states the directive the request can actually satisfy.
    ///
    /// Append semantics match the shared helper: extend the last user turn when
    /// there is one, otherwise push a new one, so the correction is never
    /// silently dropped onto an assistant turn.
    fn append_json_corrective_instruction(request: &mut Value, reason: Option<&str>) {
        let detail = crate::schema::corrective_reason_detail(reason);
        let instruction = format!(
            "{detail}Reply with ONE complete JSON object that fills in every required field, \
             strictly matching the schema. No extra text."
        );
        let Some(messages) = request["messages"].as_array_mut() else {
            return;
        };
        match messages.last_mut() {
            Some(last) if last["role"] == "user" => {
                let original = last["content"].as_str().unwrap_or("").to_string();
                last["content"] = json!(format!("{original}\n\n{instruction}"));
            }
            _ => messages.push(json!({ "role": "user", "content": instruction })),
        }
    }
}

#[async_trait]
impl Llm for OpenAIAdapter {
    async fn generate(
        &self,
        messages: Vec<Message>,
        options: Option<GenerationOptions>,
    ) -> LlmResult<GenerationResponse> {
        let request_body = self.build_generate_request(&messages, options);
        let response = self.call_api(request_body).await?;
        Self::generation_response(response)
    }

    async fn generate_streaming(
        &self,
        messages: Vec<Message>,
        options: Option<GenerationOptions>,
        sink: &dyn DeltaSink,
    ) -> LlmResult<GenerationResponse> {
        let mut request_body = self.build_generate_request(&messages, options);
        // `LLM_ARGS` first, exactly as the blocking path (`call_api`) merges it.
        self.apply_extra_args(&mut request_body);
        // Then the stream keys win over anything `LLM_ARGS` carried. A caller's
        // `stream_options` is merged rather than replaced, and `include_usage` is
        // forced: without it an OpenAI-compatible stream carries no usage block,
        // so any accounting that reads it would see streamed answers as free
        // (Python `stream_completion.py:55-61`).
        request_body["stream"] = json!(true);
        let mut stream_options = request_body
            .get("stream_options")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        stream_options.insert("include_usage".to_string(), json!(true));
        request_body["stream_options"] = Value::Object(stream_options);
        let response = self.send_chat_request_streaming(request_body, sink).await?;
        Self::generation_response(response)
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        options: Option<GenerationOptions>,
    ) -> LlmResult<Value> {
        // The type-erased raw path has no Rust type to deserialize into, but it
        // must still enforce the schema's required fields (summarization's
        // custom-schema path and the HTTP structured endpoints rely on this — e.g.
        // `summarize_one` needs the `summary` field present). Synthesise a
        // schema-aware validator so an omitted required field drives the same
        // corrective retry a typed caller gets, matching instructor.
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

    fn model(&self) -> &str {
        &self.model
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn streaming_enabled(&self) -> bool {
        self.streaming
    }

    fn supports_function_calling(&self) -> bool {
        true
    }

    fn max_context_length(&self) -> u32 {
        // Input-token limits for OpenAI model families, most specific prefix
        // first. Hardcoded because the API has nowhere to ask: the `/v1/models`
        // object carries only `id`, `created`, `object` and `owned_by`. The
        // numbers are litellm's `max_input_tokens`
        // (`model_prices_and_context_window.json`), the table Python cognee
        // reads its model limits from.
        //
        // The input limit, not the total window: gpt-5's 400k window is 272k
        // in + 128k out, and a prompt sized against the total is rejected.
        //
        // The hybrid retriever budgets its context against this number, so an
        // under-report trims the context of a model that could have read it
        // all: every current family must be listed before the `gpt-4` catch-all.
        let model = self.model.to_lowercase();
        match model.as_str() {
            m if m.starts_with("gpt-5") => 272_000,
            m if m.starts_with("gpt-4.1") => 1_047_576,
            m if m.starts_with("gpt-4o") => 128_000,
            m if m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") => 200_000,
            m if m.starts_with("gpt-4-turbo") => 128_000,
            m if m.starts_with("gpt-4-32k") => 32_768,
            m if m.starts_with("gpt-4") => 8_192,
            m if m.starts_with("gpt-3.5-turbo-16k") => 16_384,
            m if m.starts_with("gpt-3.5-turbo") => 4_096,
            _ => 4_096, // Conservative default
        }
    }

    /// The configured completion ceiling
    /// ([`default_max_tokens`](Self::default_max_tokens), lowered from
    /// `Settings.llm_max_completion_tokens`). `None` there means "send no default
    /// cap", which carries no size information for chunk sizing, so it falls back
    /// to the shared default.
    fn max_completion_tokens(&self) -> u32 {
        self.default_max_tokens
            .unwrap_or(Self::DEFAULT_MAX_COMPLETION_TOKENS)
    }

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
        let data_uri = format!("data:{mime_type};base64,{b64}");

        let vision_model = self
            .vision_model
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.model.clone());

        let max_tokens = options.as_ref().and_then(|o| o.max_tokens).unwrap_or(300);

        let mut request_body = json!({
            "model": vision_model,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "What's in this image?" },
                    { "type": "image_url", "image_url": { "url": data_uri } }
                ]
            }],
        });
        self.write_max_tokens(&mut request_body, Some(max_tokens));

        // Deliberately use `send_chat_request` (not `call_api`): `LLM_ARGS`
        // (`extra_args`) are scoped to chat/structured extraction and must not
        // bleed into the image-description request.
        let response = self.send_chat_request(request_body).await?;

        let choice = response.choices.first().ok_or_else(|| {
            LlmError::InvalidResponse("No choices in vision response".to_string())
        })?;

        choice.message.content.clone().ok_or_else(|| {
            LlmError::InvalidResponse("Vision response contained no content".to_string())
        })
    }

    fn supports_vision(&self) -> bool {
        let m = self.model.to_lowercase();
        m.contains("gpt-4")
            || m.contains("gpt-5")
            || m.contains("vision")
            || m.contains("o1")
            || m.contains("o3")
            || m.contains("o4")
            || m.contains("llava")
            || m.contains("moondream")
            || m.contains("llama-3.2-vision")
            || m.contains("gemma3")
    }
}

impl OpenAIAdapter {
    /// Shared implementation backing both the plain and the validated
    /// structured-output trait methods.
    ///
    /// Runs [`Self::structured_output_once`], and when that fails after a
    /// constrained-decoding answer was accepted but unusable *and* the cascade
    /// was refused by the endpoint, re-asks `json_schema` with a corrective
    /// instruction inside what is left of the retry budget (cognee-rs#510).
    /// The order is deliberate: the cascade still gets the first turn after a
    /// fumble, so an endpoint where it works pays exactly what it did before;
    /// only an endpoint that just refused it pays for the re-ask. Python reaches
    /// the same place by a different road — its native path falls back to a
    /// `json_object` request, LM Studio refuses that, and tenacity re-sends the
    /// whole call after a backoff, with no feedback about what was wrong.
    async fn structured_output_impl(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        options: Option<GenerationOptions>,
        validator: Option<StructuredOutputValidator<'_>>,
    ) -> LlmResult<Value> {
        let mut unusable = None;
        let cascade_error = match self
            .structured_output_once(messages, json_schema, options, validator, &mut unusable)
            .await
        {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        match unusable {
            Some(unusable)
                if unusable.attempts_left > 0 && cascade_refused_by_endpoint(&cascade_error) =>
            {
                self.reask_constrained(unusable, validator, cascade_error)
                    .await
            }
            _ => Err(cascade_error),
        }
    }

    /// The corrective `json_schema` re-asks behind [`Self::structured_output_impl`].
    ///
    /// Same answer handling as the constrained loop in
    /// [`Self::structured_output_once`], except that an unusable answer is
    /// re-asked here rather than handed to the cascade, which has already
    /// failed. A refusal is final: re-asking the same content gets the same
    /// refusal.
    async fn reask_constrained(
        &self,
        mut unusable: UnusableConstrainedAnswer,
        validator: Option<StructuredOutputValidator<'_>>,
        cascade_error: LlmError,
    ) -> LlmResult<Value> {
        warn!(
            error_kind = cascade_error.log_kind(),
            attempts = unusable.attempts_left,
            "the endpoint refused the tools/functions/json cascade after accepting a \
             constrained-decoding request whose answer was unusable; re-asking with \
             json_schema",
        );
        let mut reason = unusable.reason;
        for attempt in 0..unusable.attempts_left {
            if let Some(e) = self.deadline_exceeded(
                unusable.call_started,
                "a corrective constrained-decoding re-ask",
            ) {
                return Err(e);
            }
            let mut request = unusable.request.clone();
            Self::append_json_corrective_instruction(&mut request, Some(&reason));
            if !self.is_reasoning_model() {
                request["temperature"] = json!(0.0);
            }
            let response = self
                .call_api_before(request, unusable.call_deadline)
                .await?;
            let choice = response.choices.first().ok_or_else(|| {
                LlmError::InvalidResponse("No choices in constrained-decoding response".to_string())
            })?;
            if Self::is_length_truncated(choice) {
                let (why, _) = self.raise_budget_after_truncation(
                    &mut unusable.request,
                    "Constrained-decoding",
                    unusable.caller_max_tokens,
                    response.usage.as_ref().map(|u| u.completion_tokens),
                )?;
                debug!(attempt, %why, "corrective re-ask truncated; raising the budget");
                reason = why;
                continue;
            }
            if choice
                .message
                .refusal
                .as_deref()
                .is_some_and(|r| !r.trim().is_empty())
            {
                return Err(LlmError::InvalidResponse(format!(
                    "the model refused a corrective constrained-decoding re-ask, after the \
                     endpoint refused the tools/functions/json cascade: {cascade_error}"
                )));
            }
            let content = choice.message.content.as_deref().unwrap_or("");
            reason = match Self::usable_constrained_answer(content, validator) {
                Ok(parsed) => return Ok(parsed),
                Err(why) => why,
            };
            debug!(attempt, %reason, "corrective constrained-decoding re-ask still unusable");
        }
        Err(LlmError::DeserializationError(format!(
            "constrained-decoding answers stayed unusable after {} corrective re-ask(s) \
             (last: {reason}), and the endpoint refused the tools/functions/json cascade: \
             {cascade_error}",
            unusable.attempts_left,
        )))
    }

    /// Parse and validate a constrained-decoding answer: the value, or why it
    /// cannot be used, phrased for a corrective instruction.
    fn usable_constrained_answer(
        content: &str,
        validator: Option<StructuredOutputValidator<'_>>,
    ) -> Result<Value, String> {
        if content.trim().is_empty() {
            return Err("the response was empty".to_string());
        }
        let parsed: Value = serde_json::from_str(content)
            .map_err(|e| format!("the response was not valid JSON ({e})"))?;
        if let Some(reason) = validator.and_then(|v| v(&parsed).err()) {
            return Err(reason);
        }
        Ok(parsed)
    }

    /// One pass through the modes: constrained decoding, then the cascade.
    ///
    /// `unusable` is set when a constrained-decoding answer was accepted but
    /// could not be used, so [`Self::structured_output_impl`] can come back to
    /// the mode if the cascade is refused.
    ///
    /// When `validator` is `Some`, a response that parses as JSON but fails it
    /// (e.g. the model returned a well-formed object that omits a required
    /// field) is treated as a *retryable miss* — exactly like a malformed or
    /// empty payload — and re-asked with a corrective instruction carrying the
    /// validation error. This threads the caller's typed validation into the
    /// existing repair loop (the mechanism instructor uses for parity) without
    /// introducing a second, multiplying retry loop: total attempts stay bounded
    /// by `structured_output_retries` because validation reuses the same loop.
    async fn structured_output_once(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        options: Option<GenerationOptions>,
        validator: Option<StructuredOutputValidator<'_>>,
        unusable: &mut Option<UnusableConstrainedAnswer>,
    ) -> LlmResult<Value> {
        // Start of the aggregate budget. Every mode, re-ask and transport retry
        // below is measured against this one instant, because the thing that
        // needs bounding is the *logical* call: no individual HTTP request in a
        // 45-minute extraction was itself slow.
        let call_started = Instant::now();
        // Absolute form of the budget, threaded into every transport call below
        // so the retry ladder inside an attempt is bounded by it too, not just
        // the gaps between attempts.
        let call_deadline = self.request_deadline.map(|d| call_started + d);

        // Blank = empty or whitespace-only. Kept separate from JSON *validity*
        // so a non-empty-but-invalid payload can surface a clear error instead
        // of being lumped together with "no output" (which should retry / fall
        // back to a different mode).
        let is_blank = |raw: &str| raw.trim().is_empty();

        let parse_json =
            |raw: &str| -> Result<Value, serde_json::Error> { serde_json::from_str(raw) };

        // Returns `Some(reason)` when a parsed value fails the caller's typed
        // validation (missing required field, wrong type, …), `None` otherwise
        // (including when no validator was supplied).
        let validation_error =
            |parsed: &Value| -> Option<String> { validator.and_then(|v| v(parsed).err()) };

        // A budget the caller *chose*. Only this is a deliberate constraint that
        // must not be raised on truncation.
        //
        // `GenerationOptions::default()` leaves `max_tokens` as `None` precisely
        // so this stays unambiguous (SDK-581): while the default carried
        // `Some(16384)`, a caller writing `..Default::default()` was
        // indistinguishable from one who had picked 16384 deliberately, and the
        // recovery path below refused to raise a number nobody chose.
        let caller_max_tokens = options.as_ref().and_then(|o| o.max_tokens);

        // Structured extraction intentionally does NOT inherit the config
        // `default_max_tokens` (the global completion ceiling applied to
        // `generate`): an option-less call keeps the historical 16384. Applying
        // the *configured* ceiling here risks truncating the tool-call JSON
        // mid-object, so a user lowering the answer ceiling never silently breaks
        // internal structured calls (e.g. session turn analysis). Callers that want
        // NO cap at all pass explicit `max_tokens: None` (as cognify's extraction
        // paths do).
        //
        // Spelled out rather than left to `unwrap_or_default()`, which supplied
        // this same 16384 only as a side effect of the old `Default`. The cap is
        // wanted here and not in `Default`, so it belongs here.
        //
        // The temperature, unlike the cap, is the configured one
        // (`LLM_TEMPERATURE`): the request body carries it explicitly, so
        // `extra_args` could not fill it in afterwards.
        let opts = options.unwrap_or_else(|| {
            self.option_less_defaults(Some(Self::DEFAULT_MAX_COMPLETION_TOKENS))
        });
        // Align the advertised `required` array with what instructor sends on its
        // default TOOLS path (every non-default property is required). See
        // `recompute_top_level_required`. This is the shallow, Baseten-safe
        // rewrite — NOT the all-required/strict transform warned about below.
        let schema = Self::recompute_top_level_required(json_schema);

        // Which shapes this call is allowed to send. Read once, before the first
        // of them: `json_schema` below needs it too, not just the cascade.
        let mode_pin = self.structured_output_mode;

        // A budget raised after a truncation, carried into every later mode.
        // Without this the later modes rebuild their bodies from `opts` and drop
        // straight back to the budget that already truncated — which, with
        // `LLM_MAX_RETRIES=1`, turns this fix back into the cascade it exists to
        // prevent.
        let mut raised_budget: Option<u32> = None;
        // Set whenever a truncation was detected and the budget raised. If every
        // mode still runs out of attempts afterwards, this is what the caller
        // hears about — the generic "retries exhausted" message would otherwise
        // bury the one fact that explains the failure and says how to fix it.
        let mut truncation_seen: Option<String> = None;

        // ------------------------------------------------------------------
        // Mode 0 (the default's first try): constrained decoding.
        //
        // `response_format: {"type": "json_schema", "json_schema": {"strict":
        // true, "schema": …}}`. Sent under `auto` and its alias `json_schema`;
        // the three pins skip it. An unusable answer leaves the mode for the
        // cascade at once rather than re-asking, so a model that cannot use
        // the shape costs one request, not the retry budget.
        //
        // Structurally this is the JSON-mode loop, not the tool-calling one: the
        // answer arrives in `message.content` as a plain JSON document, so there
        // is no native payload to look for and no miss probe to feed. What it
        // adds is the demotion ladder — the whole reason the mode is safe to
        // turn on across a heterogeneous fleet. See [`JsonSchemaMemo`].
        // ------------------------------------------------------------------
        if mode_pin.allows_json_schema() {
            // Computed here rather than above the `if` so the three cascade
            // pins, which never consult the memo, do not pay a recursive hash
            // of the schema on every call.
            let fingerprint = crate::schema::schema_fingerprint(json_schema);
            // Reason carried into the next attempt's corrective instruction, so
            // a retry is never a byte-identical re-send. Separate from the
            // cascade's `last_reason` below: a constrained-decoding failure says
            // nothing useful to a tool-calling re-ask, and threading it there
            // would open the fallback with an accusation about a request the
            // model never saw.
            let mut js_last_reason: Option<String> = None;
            // The discovery reservation, taken lazily at the top of each rung
            // and released by `Drop` on every exit from this block.
            let mut probe_guard: Option<ProbeGuard> = None;
            // Whether this call has already sat out one probe by another call.
            // It waits for at most one: if that probe ended without recording
            // anything (a network error, a deadline, a cancelled owner), the
            // first caller back takes the reservation, and queueing behind
            // *that* as well would turn a wave of concurrent calls into a chain
            // of serial generations. The second deferral takes the cascade,
            // which is what every deferral did before cognee-rs#510.
            let mut waited_for_probe = false;
            // A schema whose root is not an object cannot go in a
            // `response_format.json_schema` at all — OpenAI and the compatible
            // servers require an object root. Two HTTP routes ask for a bare
            // `{"type": "string"}` (`routers::llm::string_response_schema`), and
            // without this they would spend both rungs of the ladder on a
            // request that is invalid by construction before reaching the
            // cascade. Checked rather than demoted so the memo records nothing:
            // there is no endpoint behaviour here to remember.
            //
            // The root must *declare* itself an object. Inferring it from the
            // presence of `properties` was tempting — `validate_summary_schema`
            // (`crates/cognify/src/config.rs`) deliberately accepts a custom
            // schema with the type omitted — but `properties` without `type` does
            // not assert the instance is an object, the strict rewrite preserves
            // that omission, and the probe would be rejected anyway. Synthesising
            // the type instead would silently narrow a schema the caller wrote,
            // which is the mistake `close_object_node` exists to avoid.
            let object_root = crate::schema::declares_object_root(json_schema);
            if !object_root {
                debug!(
                    "schema root is not an object, so it cannot travel in a json_schema \
                     response format; using the tools/functions/json cascade",
                );
            }

            if object_root {
                // One iteration per rung, at most three (strict, non-strict, then
                // the `Unsupported` exit). `loop` rather than a bounded `for`
                // because the ladder advances where the rejection is seen, and
                // `JsonSchemaMemo::record` is monotonic, so it terminates.
                'levels: loop {
                    // Read the level and reserve the discovery in one critical
                    // section. Re-decided every rung rather than once before the
                    // loop, which covers two cases a pre-loop check misses: the
                    // owner records `NonStrictPending` while still holding the
                    // reservation, so a caller arriving between the rungs is kept
                    // out; and a demotion *away from a settled state* — an Azure
                    // api-version rollover, a gateway upgrade — is coordinated
                    // too, where a pre-loop check let every concurrent caller
                    // walk the whole ladder itself.
                    //
                    // A settled level takes no reservation at all, so the steady
                    // state runs at full concurrency.
                    let strict = match self
                        .json_schema_memo
                        .begin_rung(fingerprint, probe_guard.is_some())
                    {
                        RungDecision::Send { strict, guard } => {
                            if guard.is_some() {
                                probe_guard = guard;
                            }
                            strict
                        }
                        RungDecision::Deferred(mut probe_done) => {
                            if waited_for_probe {
                                debug!(
                                    "another call is probing constrained decoding for this \
                                     schema and this call already waited for one probe; \
                                     using the cascade for this one",
                                );
                                break 'levels;
                            }
                            waited_for_probe = true;
                            debug!(
                                "another call is probing constrained decoding for this \
                                 schema; waiting for its outcome",
                            );
                            // Nothing is ever sent, so this resolves only when the
                            // owner's guard drops the sender: `Err` is the signal.
                            let probe_ended = probe_done.changed();
                            match call_deadline {
                                // The wait counts against this call's own budget,
                                // like any other wait inside it. Running out takes
                                // the cascade, whose head-of-attempt budget check
                                // then reports the timeout.
                                Some(deadline) => {
                                    if tokio::time::timeout_at(
                                        tokio::time::Instant::from_std(deadline),
                                        probe_ended,
                                    )
                                    .await
                                    .is_err()
                                    {
                                        debug!(
                                            "call deadline reached while waiting for another \
                                             call's constrained-decoding probe; using the \
                                             cascade",
                                        );
                                        break 'levels;
                                    }
                                }
                                None => {
                                    let _ = probe_ended.await;
                                }
                            }
                            continue 'levels;
                        }
                        RungDecision::Unsupported => {
                            debug!(
                                "endpoint has refused constrained decoding for this schema; \
                                 using the tools/functions/json cascade",
                            );
                            break 'levels;
                        }
                    };

                    // The strict form has to be the all-required /
                    // `additionalProperties: false` rewrite — OpenAI rejects
                    // `strict: true` outright without it. The demoted form carries
                    // the *shallow* schema instead, for the reason on
                    // [`JsonSchemaSupport::NonStrict`].
                    let mut body_schema = if strict {
                        crate::schema::strict_json_schema(json_schema)
                    } else {
                        schema.clone()
                    };
                    // `$schema` is a meta-annotation rather than a constraint, and
                    // providers disagree about whether it is even allowed inside a
                    // `response_format` — Bedrock rejects it outright. Stripped on
                    // both rungs so the demoted request is not carrying a second,
                    // unrelated reason to be refused. (`strict_json_schema` already
                    // does this; the shallow form has to be told.)
                    if let Some(object) = body_schema.as_object_mut() {
                        object.remove("$schema");
                    }
                    let mut response_format = json!({
                        "name": crate::schema::schema_name(json_schema),
                        "schema": body_schema,
                    });
                    if strict {
                        response_format["strict"] = json!(true);
                    }
                    let mut js_request = json!({
                        "model": self.model,
                        "messages": Self::convert_messages(&messages),
                        "response_format": {
                            "type": "json_schema",
                            "json_schema": response_format,
                        }
                    });
                    if !self.is_reasoning_model()
                        && let Some(temp) = opts.temperature
                    {
                        js_request["temperature"] = json!(temp);
                    }
                    self.write_max_tokens(&mut js_request, opts.max_tokens);
                    // A truncation on the previous level already established that
                    // `opts` is too small; do not repeat the failure.
                    self.write_max_tokens(&mut js_request, raised_budget);
                    if self.should_disable_thinking() {
                        js_request["think"] = json!(false);
                        js_request["reasoning"] = json!({"effort": "none"});
                    }

                    for attempt in 0..self.structured_output_retries {
                        // Aggregate budget check, at the head of the attempt for the
                        // same reason as every other mode: a long ladder inside one
                        // mode must not run past the budget either.
                        if let Some(e) = self
                            .deadline_exceeded(call_started, "another constrained-decoding attempt")
                        {
                            return Err(e);
                        }
                        let mut request_for_attempt = js_request.clone();
                        if attempt > 0 {
                            // Deliberately NOT `Self::append_corrective_instruction`,
                            // which the other three modes use: that one tells the
                            // model to "call the `extract_structured_data`
                            // function again", and a constrained request carries
                            // no tool and no function. Instructing the model to
                            // invoke something that is not in front of it is a
                            // re-ask it cannot satisfy. Same shared preamble —
                            // `corrective_reason_detail`, which exists for exactly
                            // this case (Bedrock's native `outputConfig` branch has
                            // no tool either) — with a directive that matches the
                            // request actually sent.
                            Self::append_json_corrective_instruction(
                                &mut request_for_attempt,
                                js_last_reason.as_deref(),
                            );
                            if !self.is_reasoning_model() {
                                request_for_attempt["temperature"] = json!(0.0);
                            }
                        }

                        match self
                            .call_api_before(request_for_attempt, call_deadline)
                            .await
                        {
                            Ok(response) => {
                                // The endpoint accepted the request shape, which is
                                // all the ladder tracks — record it before looking at
                                // the answer, so that an unusable one (truncated,
                                // empty, refused, invalid) still settles the level
                                // and releases every call waiting on this probe to
                                // send the same shape concurrently. See
                                // [`JsonSchemaSupport::Strict`]. A no-op on a rung
                                // already recorded.
                                self.json_schema_memo.record(
                                    fingerprint,
                                    if strict {
                                        JsonSchemaSupport::Strict
                                    } else {
                                        JsonSchemaSupport::NonStrict
                                    },
                                );
                                // …and release the reservation now, not when this
                                // call leaves the mode. Discovery is over, and a
                                // truncated answer below `continue`s this loop for
                                // a second generation with a raised budget — the
                                // waiters must not sit that out too. Should a later
                                // attempt of this call be refused after all, the
                                // next rung re-decides through `begin_rung`, which
                                // coordinates a demotion away from a settled level.
                                probe_guard = None;
                                let choice = response.choices.first().ok_or_else(|| {
                                    LlmError::InvalidResponse(
                                        "No choices in constrained-decoding response".to_string(),
                                    )
                                })?;

                                // Checked before `content` is read, as in JSON mode:
                                // a truncation that spent the budget on reasoning
                                // tokens leaves content absent and would otherwise
                                // look like an empty answer.
                                if Self::is_length_truncated(choice) {
                                    let (reason, budget) = self.raise_budget_after_truncation(
                                        &mut js_request,
                                        "Constrained-decoding",
                                        caller_max_tokens,
                                        response.usage.as_ref().map(|u| u.completion_tokens),
                                    )?;
                                    raised_budget = Some(budget);
                                    truncation_seen = Some(reason.clone());
                                    debug!(
                                        attempt,
                                        %reason,
                                        "constrained-decoding response truncated at the output \
                                         budget; re-asking with a raised budget",
                                    );
                                    js_last_reason = Some(reason);
                                    continue;
                                }

                                // A structured-outputs refusal arrives *instead of*
                                // `content`. Checked separately from an empty answer
                                // only for the warning: both leave the mode for the
                                // cascade. The refusal text is model output derived
                                // from the user's ingested documents, which this
                                // crate does not put in a log sink (see
                                // `LlmError::log_kind`), so the warning records that
                                // a refusal happened and not what it said.
                                if choice
                                    .message
                                    .refusal
                                    .as_deref()
                                    .is_some_and(|r| !is_blank(r))
                                {
                                    warn!(
                                        attempt,
                                        "model refused the constrained-decoding request; falling \
                                         back to the cascade"
                                    );
                                    break 'levels;
                                }

                                let content = choice.message.content.as_deref().unwrap_or("");
                                if is_blank(content) {
                                    debug!(
                                        attempt,
                                        "constrained-decoding response is empty; falling back \
                                         to the cascade",
                                    );
                                    *unusable = Some(UnusableConstrainedAnswer {
                                        request: js_request.clone(),
                                        reason: "the response was empty".to_string(),
                                        attempts_left: self
                                            .structured_output_retries
                                            .saturating_sub(attempt + 1),
                                        call_started,
                                        call_deadline,
                                        caller_max_tokens,
                                    });
                                    break 'levels;
                                }
                                match parse_json(content) {
                                    Ok(parsed) => {
                                        if let Some(reason) = validation_error(&parsed) {
                                            debug!(
                                                attempt,
                                                %reason,
                                                "constrained-decoding response parsed but failed \
                                                 typed validation; falling back to the cascade",
                                            );
                                            *unusable = Some(UnusableConstrainedAnswer {
                                                request: js_request.clone(),
                                                reason,
                                                attempts_left: self
                                                    .structured_output_retries
                                                    .saturating_sub(attempt + 1),
                                                call_started,
                                                call_deadline,
                                                caller_max_tokens,
                                            });
                                            break 'levels;
                                        }
                                        return Ok(parsed);
                                    }
                                    Err(e) => {
                                        debug!(
                                            attempt,
                                            "constrained-decoding response is not valid JSON; \
                                             falling back to the cascade",
                                        );
                                        *unusable = Some(UnusableConstrainedAnswer {
                                            request: js_request.clone(),
                                            reason: format!(
                                                "the response was not valid JSON ({e})"
                                            ),
                                            attempts_left: self
                                                .structured_output_retries
                                                .saturating_sub(attempt + 1),
                                            call_started,
                                            call_deadline,
                                            caller_max_tokens,
                                        });
                                        break 'levels;
                                    }
                                }
                            }
                            // Terminal for the same reason as in tool-calling mode:
                            // the transport budget is already spent, and it now has a
                            // *time* floor, so falling through would restart it from
                            // attempt 0 in the next mode.
                            Err(e @ LlmError::MaxRetriesExceeded(_)) => return Err(e),
                            // The endpoint refused the request *shape*. This is the
                            // one error class that is evidence about constrained
                            // decoding itself, so it — and only it — moves the
                            // ladder. Costs exactly one HTTP request: both 400 and
                            // 501 are terminal in the transport layer.
                            Err(e) if is_request_shape_rejection(&e) => {
                                let next = if strict {
                                    JsonSchemaSupport::NonStrictPending
                                } else {
                                    JsonSchemaSupport::Unsupported
                                };
                                warn!(
                                    error_kind = e.log_kind(),
                                    strict,
                                    "endpoint refused the constrained-decoding request shape; \
                                 demoting and remembering it for this schema",
                                );
                                self.json_schema_memo.record(fingerprint, next);
                                continue 'levels;
                            }
                            Err(e) => {
                                // Anything else (auth, rate limit, network): no
                                // evidence about the shape, so the memo is left
                                // alone and the cascade below gets its turn — it
                                // re-issues the request and surfaces any real error.
                                warn!(
                                    error_kind = e.log_kind(),
                                    "constrained-decoding request failed; falling back to the \
                                 tools/functions/JSON cascade",
                                );
                                break 'levels;
                            }
                        }
                    }

                    // Attempts exhausted with no shape rejection, which only
                    // repeated truncation can cause: every other unusable answer
                    // leaves the loop at once. Nothing to demote — that would
                    // punish the shape for the model's output — so fall through
                    // to the cascade with the memo untouched, as those exits do.
                    break 'levels;
                }
            }
        }

        // First cascade mode: OpenAI tool calling (`tools` + forced
        // `tool_choice`), reached when constrained decoding was skipped,
        // refused or unusable.
        //
        // This mirrors Python cognee's request: instructor's default `Mode.TOOLS`
        // (used by `LLMGateway.acreate_structured_output`) sends the response
        // model as a single function tool and forces the model to call it,
        // passing the schema *as-is*.
        //
        // We deliberately do NOT use `response_format: {type: json_schema,
        // strict: true}` here, and we do NOT do the *heavy* strict rewrite
        // (recursively forcing every nested field required +
        // `additionalProperties:false`). Both drive grammar-constrained decoding
        // on OpenAI-compatible backends; Baseten's gpt-oss-120b returns HTTP 501
        // "Error making prediction" on such requests (verified: even the
        // recursive all-required rewrite *without* `strict:true` reproduces the
        // 501). We DO apply the shallow top-level `required` recompute
        // (`recompute_top_level_required`) — the exact shape instructor's default
        // TOOLS mode sends, verified accepted by Baseten — so the model reliably
        // returns every non-default field (e.g. `KnowledgeGraph.edges`). The
        // required-field guarantee is further backed by retrying on a
        // malformed/incomplete/validation-failing response with a corrective
        // instruction below.
        let tool_name = crate::schema::schema_name(json_schema);
        let mut tools_request = json!({
            "model": self.model,
            "messages": Self::convert_messages(&messages),
            "tools": [{
                "type": "function",
                "function": {
                    "name": tool_name,
                    "description": "Extract structured data from the input",
                    "parameters": schema.clone()
                }
            }],
            "tool_choice": {
                "type": "function",
                "function": {"name": tool_name}
            }
        });

        if !self.is_reasoning_model()
            && let Some(temp) = opts.temperature
        {
            tools_request["temperature"] = json!(temp);
        }
        self.write_max_tokens(&mut tools_request, opts.max_tokens);
        // A truncation in constrained-decoding mode above already established
        // that `opts` is too small; inherit the raised budget rather than
        // repeating the failure, exactly as the legacy and JSON-mode bodies do
        // for a truncation seen here. `None` when mode 0 did not run or did not
        // truncate, which leaves the line inert.
        self.write_max_tokens(&mut tools_request, raised_budget);
        if self.should_disable_thinking() {
            tools_request["think"] = json!(false);
            tools_request["reasoning"] = json!({"effort": "none"});
        }

        // Retry loop. A parseable object that also satisfies the validator
        // returns immediately. A non-empty but invalid *or* validation-failing
        // payload retries with a corrective instruction carrying the failure
        // reason (instructor parity) and, once retries are exhausted, surfaces a
        // `DeserializationError` carrying the raw payload. An empty / missing
        // tool call retries and, once exhausted, falls through to the legacy
        // function-calling / JSON-mode paths below (so servers that do not
        // support tool calling still work).
        // Last outcome of the tool-calling loop, used to decide how to proceed
        // once retries are exhausted. We distinguish a *validation miss* (the
        // server clearly speaks tool calling and returns JSON, it merely omits a
        // required field) from a *parse failure* / empty output / API error,
        // because the two want different post-loop handling (see below).
        enum ToolOutcome {
            /// No usable output yet, or the request itself errored — fall through.
            NoUsableOutput,
            /// Valid JSON that failed the caller's typed/schema validation.
            ValidationMiss { reason: String, raw: String },
            /// A non-empty payload that did not parse as JSON.
            ParseFailure,
        }
        let mut outcome = ToolOutcome::NoUsableOutput;
        // Most recent failure reason, threaded into the next corrective retry.
        let mut last_reason: Option<String> = None;
        // Skip tool-calling mode entirely on an endpoint where it has
        // repeatedly produced nothing usable. Expressed as a zero-length attempt
        // range rather than a wrapping conditional so the loop body, the
        // `ValidationMiss` check after it and the budget variables above all
        // keep their existing shape: with no attempts the outcome stays
        // `NoUsableOutput`, the validation check is a no-op, and control falls
        // straight through to legacy mode. See [`CascadeProbe`].
        //
        // An operator pin overrides the probe in both directions: the probe
        // exists to *discover* an endpoint's shape, and there is nothing to
        // discover once it has been declared. A pin neither consults the
        // counters nor records misses into them (see the `record_useless` call
        // sites); a success still resets them, which is inert either way.
        //
        // Note the pinned arm is unconditionally `true` rather than deferring to
        // the probe. The probe's purpose is to stop paying for a mode when other
        // modes could answer instead; under a pin there are no others, so a
        // tripped probe would mean sending *nothing* and failing every call
        // without a request until the re-probe interval elapsed. Trying the one
        // mode the operator asked for is strictly better, and its failure is
        // reported against the pin. See [`StructuredOutputMode`].
        let try_tools = if mode_pin.is_pinned() {
            mode_pin.allows_tools()
        } else {
            self.cascade_probe.tools.should_try()
        };
        if !try_tools {
            if mode_pin.is_pinned() {
                debug!(
                    structured_output_mode = mode_pin.as_str(),
                    "tool-calling mode is disabled by configuration; skipping it",
                );
            } else {
                debug!(
                    consecutive_misses = self.cascade_probe.tools.misses(),
                    "tool-calling mode has produced nothing usable on this endpoint; skipping it",
                );
            }
        }
        // Whether the endpoint answered with a *native* tool call (`tool_calls`
        // or a legacy `function_call`), as opposed to JSON echoed in `content`.
        // Gates the `ValidationMiss` short-circuit below, which claims the
        // server "clearly speaks tool calling" — a claim only this can support.
        let mut native_tool_call = false;
        // Whether at least one response *arrived* carrying no native payload —
        // no `tool_calls`/`function_call`, or one whose `arguments` was blank.
        // This, not the absence of `native_tool_call`, is the evidence that the
        // mode is useless here: a transport error, a deadline abort or a
        // truncation says nothing about the endpoint's parser, and counting them
        // would let a brief gateway blip disable tool calling on a healthy
        // endpoint for the next `RE_PROBE_INTERVAL` calls.
        let mut tools_lacked_native_payload = false;
        let tool_attempts = if try_tools {
            self.structured_output_retries
        } else {
            0
        };
        for attempt in 0..tool_attempts {
            // Aggregate budget check. Placed at the head of the attempt rather
            // than only between modes so a long retry ladder inside one mode
            // cannot run past the budget either.
            if let Some(e) = self.deadline_exceeded(call_started, "another tool-call attempt") {
                return Err(e);
            }
            let mut request_for_attempt = tools_request.clone();
            if attempt > 0 {
                Self::append_corrective_instruction(
                    &mut request_for_attempt,
                    last_reason.as_deref(),
                    tool_name,
                );
                if !self.is_reasoning_model() {
                    request_for_attempt["temperature"] = json!(0.0);
                }
            }

            match self
                .call_api_before(request_for_attempt, call_deadline)
                .await
            {
                Ok(tools_response) => {
                    let choice = tools_response.choices.first().ok_or_else(|| {
                        LlmError::InvalidResponse("No choices in tool-call response".to_string())
                    })?;

                    // Truncation is checked before the payload is inspected,
                    // because a cut-off answer arrives in one of two disguises and
                    // neither is self-describing: usually non-blank but
                    // unparseable (which would be recorded as `ParseFailure` and
                    // fall through the *whole* cascade, re-truncating identically
                    // in legacy and JSON mode and surfacing as a bare "EOF while
                    // parsing a string"), or entirely blank when the budget was
                    // consumed by reasoning tokens.
                    if Self::is_length_truncated(choice) {
                        let (reason, budget) = self.raise_budget_after_truncation(
                            &mut tools_request,
                            "Tool-call",
                            caller_max_tokens,
                            tools_response.usage.as_ref().map(|u| u.completion_tokens),
                        )?;
                        raised_budget = Some(budget);
                        truncation_seen = Some(reason.clone());
                        debug!(
                            attempt,
                            %reason,
                            "tool-call response truncated at the output budget; re-asking with a raised budget",
                        );
                        last_reason = Some(reason);
                        outcome = ToolOutcome::NoUsableOutput;
                        continue;
                    }

                    // Prefer a modern `tool_calls[0]`, then a legacy
                    // `function_call`, then raw `content` (some servers echo the
                    // JSON directly).
                    // An empty/whitespace `arguments` string must be treated as
                    // *absent* so the `.or(content)` fallback engages — some
                    // servers emit a `tool_calls[0]` with empty arguments but put
                    // the JSON in `message.content`. Without the `filter`, the
                    // `Some("")` would shadow the real payload.
                    let non_blank = |s: &str| !s.trim().is_empty();
                    // Split out from the `content` fallback below so the two can
                    // be told apart: only these two fields prove the endpoint
                    // has a tool-call parser. The precedence and blank-filtering
                    // are unchanged.
                    let native_arguments = choice
                        .message
                        .tool_calls
                        .as_ref()
                        .and_then(|calls| calls.first())
                        .map(|c| c.function.arguments.as_str())
                        .filter(|s| non_blank(s))
                        .or_else(|| {
                            choice
                                .message
                                .function_call
                                .as_ref()
                                .map(|f| f.arguments.as_str())
                                .filter(|s| non_blank(s))
                        });
                    if native_arguments.is_some() {
                        // Recorded here rather than after the loop because the
                        // success path returns from inside it.
                        if !native_tool_call {
                            native_tool_call = true;
                            self.cascade_probe.tools.record_useful();
                        }
                    } else {
                        // A response that arrived with no usable native payload:
                        // either the field was absent, or its `arguments` was
                        // blank and the `non_blank` filter above dropped it.
                        // Only counts once the whole mode is exhausted (below).
                        tools_lacked_native_payload = true;
                    }
                    let arguments = native_arguments
                        .or(choice.message.content.as_deref())
                        .unwrap_or("");

                    if is_blank(arguments) {
                        // No usable output this attempt: retry until exhausted,
                        // then fall through to the legacy paths.
                        outcome = ToolOutcome::NoUsableOutput;
                        last_reason = None;
                        continue;
                    }

                    match parse_json(arguments) {
                        Ok(parsed) => {
                            // Valid JSON — but does it satisfy the caller's type?
                            // A missing required field is caught here and fed
                            // into the next corrective retry (instructor parity),
                            // rather than surfacing as an un-retried failure.
                            if let Some(reason) = validation_error(&parsed) {
                                debug!(
                                    attempt,
                                    structured_output_retries = self.structured_output_retries,
                                    %reason,
                                    "tool-call response parsed but failed typed validation; \
                                     retrying with corrective instruction",
                                );
                                last_reason = Some(reason.clone());
                                outcome = ToolOutcome::ValidationMiss {
                                    reason,
                                    raw: arguments.to_string(),
                                };
                                continue;
                            }
                            // Mode 1 answered the call. Worth sending again even
                            // if the payload came from `content` rather than a
                            // native tool call: on a parser-less endpoint that
                            // echoes JSON, this is the *cheapest* path — one
                            // request — and skipping it would push the call into
                            // the fallbacks, where JSON mode sends only a
                            // `schema_to_example` template rather than the real
                            // schema.
                            self.cascade_probe.tools.record_useful();
                            return Ok(parsed);
                        }
                        Err(e) => {
                            // Non-empty but invalid JSON: retry, and remember that
                            // the failure was a *parse* failure so we fall through
                            // to the legacy/JSON-mode fallbacks once exhausted.
                            last_reason = Some(e.to_string());
                            outcome = ToolOutcome::ParseFailure;
                            continue;
                        }
                    }
                }
                // Terminal: `send_chat_request` has already exhausted its own
                // transport budget when it returns MaxRetriesExceeded, and that
                // budget now has a *time* floor (LLM_MIN_RETRY_SECONDS, 240s by
                // default). Falling through would restart it from attempt 0 in
                // the legacy loop, doubling the wall-clock cost of a persistently
                // failing endpoint — 8 minutes per structured extraction, times
                // every concurrent chunk in a cognify. A server that cannot
                // answer the transport layer will not answer a different request
                // *mode* either. Mirrors the Anthropic adapter's guard.
                Err(e @ LlmError::MaxRetriesExceeded(_)) => return Err(e),
                Err(e) => {
                    // The tool-calling request itself errored (tool calling
                    // unsupported, schema rejected, transient API/network error).
                    // Fall through to the legacy/JSON-mode fallbacks — a server
                    // may reject tool calling yet answer one of those, and those
                    // loops re-issue the request and surface any real API error
                    // via `?`. Crucially we do NOT return a stale validation/parse
                    // error here [#5]; we discard the prior miss and fall through.
                    //
                    // Under a pin there is nothing to fall through *to*, and the
                    // generic pinned-exhaustion error at the end of this function
                    // would replace the one fact the operator needs — typically
                    // an HTTP 400 naming tool calling as unsupported, which is
                    // exactly the mis-pin this knob can cause. Surface it.
                    if mode_pin.is_pinned() {
                        return Err(e);
                    }
                    warn!(error = %e, "tool-call request failed; falling back to legacy function/JSON mode");
                    outcome = ToolOutcome::NoUsableOutput;
                    break;
                }
            }
        }

        // Tool-calling mode ran out of attempts having produced nothing usable,
        // on responses that actually arrived. Gated on
        // `tools_lacked_native_payload` so only that evidence counts:
        // transport errors (the `Err` arm below breaks without setting it),
        // deadline aborts and truncations (which `continue` before the check) are
        // all excluded, because none of them says anything about whether the
        // endpoint can emit a tool call.
        //
        // One such call still proves little on its own — the model may simply
        // have answered badly — so this only accumulates suspicion, and
        // `MISS_THRESHOLD` consecutive ones are needed before mode 1 is skipped.
        //
        // Skipped entirely under a pin. The counters only exist to decide whether
        // to keep sending a mode, and a pin has already decided; recording into
        // them would make the threshold `warn!` below announce that tool-calling
        // mode is being skipped "from now on" while a pinned adapter goes on
        // sending it on every single call — telling an operator debugging a bad
        // pin the opposite of what is happening.
        if try_tools && !mode_pin.is_pinned() && !native_tool_call && tools_lacked_native_payload {
            let misses = self.cascade_probe.tools.record_useless();
            if misses == ModeProbe::MISS_THRESHOLD {
                warn!(
                    consecutive_misses = misses,
                    "endpoint has answered {misses} consecutive structured calls without a tool \
                     call; skipping tool-calling mode from now on (re-probed every {} calls). If \
                     this is unexpected, the server may be missing a tool-call parser — for vLLM, \
                     start it with --enable-auto-tool-choice --tool-call-parser",
                    ModeProbe::RE_PROBE_INTERVAL,
                );
            }
        }

        // Every tool-calling attempt returned valid JSON that failed the caller's
        // typed/schema validation (e.g. persistently omits a required field). The
        // server clearly speaks tool calling and returns well-formed JSON, so the
        // legacy/JSON-mode fallbacks would only re-ask the same model; surface the
        // validation error instead (instructor parity), naming the field. This is
        // deliberately NOT done for a *parse* failure or empty output [#4], which
        // fall through below in case a different request mode succeeds.
        //
        // Gated on `native_tool_call`, which is the only thing that can support
        // the "clearly speaks tool calling" claim above. Without the gate, a
        // parser-less endpoint echoing an incomplete object in `content` takes
        // this branch and errors — until the probe trips, after which the
        // identical request is answered by JSON mode. Three failures then a
        // success, for byte-identical input, is worse than either outcome
        // consistently.
        // The `native_tool_call` gate is also satisfied by a pin: its purpose is
        // to leave a fall-through available when JSON mode might answer the same
        // request, and under a pin JSON mode never runs. Without this, a
        // parser-less endpoint echoing an incomplete object in `content` reports
        // "without a parseable response" about a response that parsed perfectly
        // and failed validation — the one error naming the missing field is the
        // useful one.
        if let ToolOutcome::ValidationMiss { reason, raw } = outcome
            && (native_tool_call || mode_pin.is_pinned())
        {
            return Err(LlmError::DeserializationError(format!(
                "Tool-call arguments failed schema validation after {} attempt(s): {reason}. Raw: {raw}",
                self.structured_output_retries
            )));
        }

        // Try legacy function calling next (older OpenAI-compatible servers)
        let mut request_body = json!({
            "model": self.model,
            "messages": Self::convert_messages(&messages),
            "functions": [{
                "name": tool_name,
                "description": "Extract structured data from the input",
                "parameters": schema.clone()
            }],
            "function_call": {"name": tool_name}
        });

        if !self.is_reasoning_model()
            && let Some(temp) = opts.temperature
        {
            request_body["temperature"] = json!(temp);
        }
        self.write_max_tokens(&mut request_body, opts.max_tokens);
        // A truncation in tool-calling mode already established that `opts` is too
        // small; inherit the raised budget rather than repeating the failure.
        self.write_max_tokens(&mut request_body, raised_budget);
        if self.should_disable_thinking() {
            request_body["think"] = json!(false);
            request_body["reasoning"] = json!({"effort": "none"});
        }

        // Reason carried into the next attempt's corrective instruction so a
        // legacy retry is not a byte-identical re-send (which just reproduces the
        // same bad output) — it appends the failure detail and drops temperature
        // to 0, exactly like the tool-calling and JSON-mode loops.
        let mut legacy_last_reason: Option<String> = None;
        // Legacy `functions` needs a server-side parser just as tool calling
        // does, so a parser-less endpoint burns this ladder too. Probed
        // separately from tool calling rather than sharing its counter, because
        // the cascade exists precisely because a server may accept one shape and
        // not the other — a shared counter would skip legacy mode on a server
        // that supports only legacy.
        // A pin bypasses the probe, for the reason given at `try_tools`.
        let try_legacy = if mode_pin.is_pinned() {
            mode_pin.allows_functions()
        } else {
            self.cascade_probe.legacy.should_try()
        };
        if !try_legacy {
            if mode_pin.is_pinned() {
                debug!(
                    structured_output_mode = mode_pin.as_str(),
                    "legacy function-call mode is disabled by configuration; skipping it",
                );
            } else {
                debug!(
                    consecutive_misses = self.cascade_probe.legacy.misses(),
                    "legacy function-call mode has produced nothing usable on this endpoint; \
                     skipping it",
                );
            }
        }
        // Same distinction as tool calling above: only a response that actually
        // arrived carrying no usable `function_call` is evidence against the
        // mode.
        let mut legacy_lacked_native_payload = false;
        let legacy_attempts = if try_legacy {
            self.structured_output_retries
        } else {
            0
        };
        for attempt in 0..legacy_attempts {
            // Aggregate budget check. Placed at the head of the attempt rather
            // than only between modes so a long retry ladder inside one mode
            // cannot run past the budget either.
            if let Some(e) =
                self.deadline_exceeded(call_started, "another legacy function-call attempt")
            {
                return Err(e);
            }
            let mut request_for_attempt = request_body.clone();
            if attempt > 0 {
                Self::append_corrective_instruction(
                    &mut request_for_attempt,
                    legacy_last_reason.as_deref(),
                    tool_name,
                );
                if !self.is_reasoning_model() {
                    request_for_attempt["temperature"] = json!(0.0);
                }
            }

            let response = self
                .call_api_before(request_for_attempt, call_deadline)
                .await?;

            let choice = response
                .choices
                .first()
                .ok_or_else(|| LlmError::InvalidResponse("No choices in response".to_string()))?;

            if Self::is_length_truncated(choice) {
                let (reason, budget) = self.raise_budget_after_truncation(
                    &mut request_body,
                    "Function-call",
                    caller_max_tokens,
                    response.usage.as_ref().map(|u| u.completion_tokens),
                )?;
                raised_budget = Some(budget);
                truncation_seen = Some(reason.clone());
                debug!(attempt, %reason, "function-call response truncated at the output budget");
                legacy_last_reason = Some(reason);
                continue;
            }

            if let Some(function_call) = &choice.message.function_call {
                // A native payload arrived — keep sending this shape regardless
                // of whether *this* one parses.
                //
                // Gated on non-blank `arguments` so the two modes agree. The
                // tools branch drops a blank-`arguments` native call before its
                // own check (the `non_blank` filter), so that shape counts
                // against tool-calling mode; without this gate an endpoint
                // emitting `function_call: {arguments: ""}` forever would clear
                // legacy's count on every call and never trip, while the
                // identical tools-shaped server would.
                if is_blank(&function_call.arguments) {
                    legacy_lacked_native_payload = true;
                } else {
                    self.cascade_probe.legacy.record_useful();
                }
                let last_attempt = attempt + 1 >= self.structured_output_retries;
                match parse_json(&function_call.arguments) {
                    Ok(parsed) => {
                        if let Some(reason) = validation_error(&parsed) {
                            // Valid JSON but fails the caller's type: retry, and
                            // surface the validation error once exhausted.
                            if last_attempt {
                                return Err(LlmError::DeserializationError(format!(
                                    "Function call arguments failed schema validation: {reason}. \
                                     Raw: {}",
                                    function_call.arguments
                                )));
                            }
                            legacy_last_reason = Some(reason);
                            continue;
                        }
                        return Ok(parsed);
                    }
                    Err(e) => {
                        if is_blank(&function_call.arguments) {
                            // Empty output: retry until exhausted, then fall
                            // through to JSON mode.
                            if last_attempt {
                                break;
                            }
                            legacy_last_reason = None;
                            continue;
                        }
                        // Non-empty but invalid: surface it on the last attempt,
                        // otherwise retry.
                        if last_attempt {
                            return Err(LlmError::DeserializationError(format!(
                                "Failed to deserialize function call arguments: {}. Raw: {}",
                                e, function_call.arguments
                            )));
                        }
                        legacy_last_reason = Some(e.to_string());
                        continue;
                    }
                }
            } else {
                // A response arrived with no `function_call` at all: evidence the
                // endpoint cannot parse this shape either.
                legacy_lacked_native_payload = true;
            }

            break;
        }

        // Legacy mode ran out of attempts having produced nothing usable, on
        // responses that arrived. Note the legacy loop propagates transport
        // errors with `?` rather than breaking, so an errored request cannot
        // reach here at all — but the flag is still what gates this, so the rule
        // reads the same way as tool calling above: a response arrived, and it
        // carried no usable native payload.
        // Skipped under a pin, for the reason given at the tool-calling counter.
        if try_legacy && !mode_pin.is_pinned() && legacy_lacked_native_payload {
            let misses = self.cascade_probe.legacy.record_useless();
            if misses == ModeProbe::MISS_THRESHOLD {
                debug!(
                    consecutive_misses = misses,
                    "endpoint has answered {misses} consecutive structured calls without a \
                     function call; skipping legacy function-call mode from now on",
                );
            }
        }

        // Fallback to JSON mode (works with Ollama and other providers).
        //
        // Unlike the two modes above this has no miss probe — it is the cascade's
        // terminal fallback, so under `auto` it always runs. Only an operator pin
        // can take it away, and then the same zero-length-attempt-range idiom is
        // used, leaving the loop body and the exhaustion handling below untouched.
        let try_json = mode_pin.allows_json();
        if !try_json {
            debug!(
                structured_output_mode = mode_pin.as_str(),
                "JSON mode is disabled by configuration; skipping it",
            );
        }
        let mut json_messages = Self::convert_messages(&messages);

        let example = Self::schema_to_example(&schema);

        if let Some(last_msg) = json_messages.last_mut()
            && last_msg["role"] == "user"
        {
            let original_content = last_msg["content"].as_str().unwrap_or("");
            last_msg["content"] = json!(format!(
                "{}\n\n\
                    Extract the information from the text above and return it as JSON.\n\
                    Use this structure as your template (but with actual data from the text):\n\
                    {}",
                original_content, example
            ));
        }

        let mut json_request = json!({
            "model": self.model,
            "messages": json_messages,
            "response_format": {"type": "json_object"}
        });

        if !self.is_reasoning_model()
            && let Some(temp) = opts.temperature
        {
            json_request["temperature"] = json!(temp);
        }
        self.write_max_tokens(&mut json_request, opts.max_tokens);
        self.write_max_tokens(&mut json_request, raised_budget);
        if self.should_disable_thinking() {
            json_request["think"] = json!(false);
            json_request["reasoning"] = json!({"effort": "none"});
        }

        let json_attempts = if try_json {
            self.structured_output_retries
        } else {
            0
        };
        for attempt in 0..json_attempts {
            // Aggregate budget check. Placed at the head of the attempt rather
            // than only between modes so a long retry ladder inside one mode
            // cannot run past the budget either.
            if let Some(e) = self.deadline_exceeded(call_started, "another JSON-mode attempt") {
                return Err(e);
            }
            let mut request_for_attempt = json_request.clone();

            if attempt > 0 {
                if let Some(messages) = request_for_attempt["messages"].as_array_mut()
                    && let Some(last_msg) = messages.last_mut()
                    && last_msg["role"] == "user"
                {
                    let original_content = last_msg["content"].as_str().unwrap_or("");
                    last_msg["content"] = json!(format!(
                        "{}\n\n/no_think\nReturn ONLY one valid JSON object matching the required schema. No reasoning, no markdown, no extra text.",
                        original_content
                    ));
                }

                if !self.is_reasoning_model() {
                    request_for_attempt["temperature"] = json!(0.0);
                }
            }

            let json_response = self
                .call_api_before(request_for_attempt, call_deadline)
                .await?;

            let json_choice = json_response.choices.first().ok_or_else(|| {
                LlmError::InvalidResponse("No choices in JSON mode response".to_string())
            })?;

            // Checked before `content` is unwrapped: a truncation that spent the
            // whole budget on reasoning tokens leaves content absent, which would
            // otherwise surface as the misleading "No content in JSON mode
            // response".
            if Self::is_length_truncated(json_choice) {
                let (reason, budget) = self.raise_budget_after_truncation(
                    &mut json_request,
                    "JSON-mode",
                    caller_max_tokens,
                    json_response.usage.as_ref().map(|u| u.completion_tokens),
                )?;
                let _ = budget; // JSON mode is last; nothing downstream inherits it.
                truncation_seen = Some(reason.clone());
                debug!(attempt, %reason, "JSON-mode response truncated at the output budget");
                continue;
            }

            let content = json_choice.message.content.as_ref().ok_or_else(|| {
                LlmError::InvalidResponse("No content in JSON mode response".to_string())
            })?;

            let last_attempt = attempt + 1 >= self.structured_output_retries;
            match parse_json(content) {
                Ok(parsed) => {
                    if let Some(reason) = validation_error(&parsed) {
                        // Valid JSON but fails the caller's type: retry, and
                        // surface the validation error once exhausted.
                        if last_attempt {
                            return Err(LlmError::DeserializationError(format!(
                                "JSON content failed schema validation: {reason}. Raw: {content}"
                            )));
                        }
                        continue;
                    }
                    return Ok(parsed);
                }
                Err(e) => {
                    // Retry on *any* parse failure while attempts remain — an
                    // empty response OR a non-empty-but-invalid one (e.g. JSON
                    // wrapped in prose/markdown). The retry above appends a
                    // "return ONLY one valid JSON object" instruction and drops
                    // temperature to 0, so a re-ask can recover; narrowing this to
                    // blank-only [#8] would give up on a malformed-but-present
                    // payload after a single attempt.
                    if !last_attempt {
                        continue;
                    }
                    return Err(LlmError::DeserializationError(format!(
                        "Failed to deserialize JSON content: {e}. Raw: {content}"
                    )));
                }
            }
        }

        if let Some(reason) = truncation_seen {
            return Err(LlmError::InvalidResponse(format!(
                "Structured output retries exhausted after a truncated response: {reason}. The \
                 answer does not fit the available output budget"
            )));
        }
        // Name the pin when there was one. Otherwise the message implies three
        // modes were tried and all failed, which sends the reader hunting for a
        // provider fault when the actual cause is a one-line config choice —
        // including the case where the pinned mode is one this endpoint cannot
        // speak at all.
        if mode_pin.is_pinned() {
            return Err(LlmError::InvalidResponse(format!(
                "Structured output retries exhausted without a parseable response in \
                 {mode} mode. LLM_STRUCTURED_OUTPUT_MODE pins this endpoint to that mode, so \
                 the other request shapes were not tried; unset it to restore the full cascade",
                mode = mode_pin.as_str(),
            )));
        }
        Err(LlmError::InvalidResponse(
            "Structured output retries exhausted without a parseable response".to_string(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Whisper transcription support
// ---------------------------------------------------------------------------

/// Response from the OpenAI Whisper `verbose_json` endpoint.
#[derive(Debug, Deserialize)]
struct WhisperResponse {
    text: String,
    language: Option<String>,
    duration: Option<f32>,
}

/// Map a validated audio format extension to its MIME type.
fn audio_mime_type(format: &str) -> &'static str {
    match format {
        "mp3" | "mpeg" | "mpga" => "audio/mpeg",
        "mp4" | "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        // validate_audio_format ensures only the above values reach here
        _ => "application/octet-stream",
    }
}

impl OpenAIAdapter {
    /// Call the Whisper transcription API with the same retry logic as `call_api`.
    #[instrument(
        name = "llm.transcription_api_call",
        level = "info",
        skip(self, form),
        fields(
            url = tracing::field::Empty,
            cognee.llm.model = self.transcription_model.as_str(),
            cognee.llm.provider = "openai",
        ),
    )]
    async fn call_transcription_api(
        &self,
        form: reqwest::multipart::Form,
    ) -> LlmResult<WhisperResponse> {
        let url = self.endpoint_url("audio/transcriptions");
        tracing::Span::current().record("url", url.as_str());

        // We cannot clone a multipart Form, so the first attempt uses the
        // original form and retries are not possible for the multipart body.
        // However, we keep the retry loop for network errors that occur
        // *before* the body is consumed (connection refused, DNS failure).
        // For simplicity and matching the guide's design, we rebuild the form
        // if needed by storing the bytes. But since `Form` doesn't support
        // Clone, we perform a single attempt with the form and rely on the
        // caller to retry externally if needed.
        //
        // Actually, the simplest approach is to send the form once and
        // handle retries at a higher level. But the guide says to mirror
        // call_api's retry. Since reqwest::multipart::Form is not Clone,
        // we accept `form` by value and do a single-shot request here,
        // while the `transcribe_audio` impl handles retry by rebuilding
        // the form on each attempt.

        let response = self
            .apply_auth(self.client.post(&url))
            .multipart(form)
            .send()
            .await
            .map_err(|e| LlmError::NetworkError(e.to_string()))?;

        let status = response.status();

        if !status.is_success() {
            let code = status.as_u16();
            let error_body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());

            // A 429 carrying quota/billing wording is terminal, not a rate
            // limit: no wait makes an exhausted balance succeed. `call_api`
            // classifies these the same way via `is_quota_or_billing_error`,
            // and this path has to agree with it or the caller below retries a
            // failure that can never clear.
            let quota_exhausted =
                code == 429 && crate::retry::is_quota_or_billing_error(&error_body);

            return Err(match code {
                401 => LlmError::AuthenticationError(error_body),
                402 => LlmError::PaymentRequired(error_body),
                404 => LlmError::ModelNotFound(error_body),
                429 if quota_exhausted => LlmError::PaymentRequired(error_body),
                429 => LlmError::RateLimitExceeded(error_body),
                400 => LlmError::InvalidResponse(format!("Bad request: {error_body}")),
                // An endpoint that does not implement /audio/transcriptions at
                // all — the case `call_api`'s own 501 arm exists for. Without
                // this it falls to `ApiError`, which the retry gate below does
                // not treat as terminal, so every attempt is spent re-asking a
                // server that has already said it cannot answer.
                501 => LlmError::FeatureNotSupported(error_body),
                _ => LlmError::ApiError(format!("HTTP {status}: {error_body}")),
            });
        }

        let response_body = response.text().await.map_err(|e| {
            LlmError::DeserializationError(format!("Failed to read response body: {e}"))
        })?;

        serde_json::from_str::<WhisperResponse>(&response_body).map_err(|e| {
            LlmError::DeserializationError(format!(
                "Failed to parse Whisper response: {e}. Raw body: {response_body}"
            ))
        })
    }

    /// Build a `reqwest::multipart::Form` for a Whisper transcription request.
    fn build_transcription_form(
        &self,
        audio: &[u8],
        format: &str,
        language_hint: Option<&str>,
        prompt_hint: Option<&str>,
    ) -> LlmResult<reqwest::multipart::Form> {
        let mime = audio_mime_type(format);
        let filename = format!("audio.{format}");

        let file_part = reqwest::multipart::Part::bytes(audio.to_vec())
            .file_name(filename)
            .mime_str(mime)
            .map_err(|e| {
                LlmError::ConfigError(format!("Failed to set MIME type on multipart part: {e}"))
            })?;

        let mut form = reqwest::multipart::Form::new()
            .part("file", file_part)
            .text("model", self.transcription_model.clone())
            .text("response_format", "verbose_json");

        if let Some(lang) = language_hint {
            form = form.text("language", lang.to_string());
        }
        if let Some(prompt) = prompt_hint {
            form = form.text("prompt", prompt.to_string());
        }

        Ok(form)
    }
}

#[async_trait]
impl Transcriber for OpenAIAdapter {
    async fn transcribe_audio(
        &self,
        audio: &[u8],
        format: &str,
        language_hint: Option<&str>,
        prompt_hint: Option<&str>,
    ) -> LlmResult<TranscriptionOutput> {
        // Normalize and validate before any network I/O.
        let format_lower = format.to_ascii_lowercase();
        validate_audio_format(&format_lower)?;

        let mut last_error = LlmError::NetworkError("No attempt made".to_string());

        for attempt in 0..=self.network_retries {
            debug!(attempt, "Transcription API attempt");
            if attempt > 0 {
                let delay = crate::retry::retry_backoff(attempt as u32);
                warn!(
                    attempt,
                    network_retries = self.network_retries,
                    delay_ms = delay.as_millis() as u64,
                    error = %last_error,
                    "Transcription request failed, retrying",
                );
                tokio::time::sleep(delay).await;
            }

            let form =
                self.build_transcription_form(audio, &format_lower, language_hint, prompt_hint)?;

            match self.call_transcription_api(form).await {
                Ok(resp) => {
                    return Ok(TranscriptionOutput {
                        text: resp.text,
                        language: resp.language,
                        duration: resp.duration,
                    });
                }
                Err(e) => {
                    // Terminal failures: HTTP 400..=402, 404, a quota-exhausted
                    // 429 (which `call_transcription_api` maps to
                    // `PaymentRequired`) — the set `call_api` refuses too — and
                    // any 501. That last one deliberately differs from
                    // `call_api`, which retries a 501 unless the request is
                    // constrained decoding (SDK-938): here a 501 means the
                    // endpoint does not implement /audio/transcriptions at all,
                    // so no retry can help. Retrying any of these only burns the
                    // budget a recoverable error will need.
                    if matches!(
                        e,
                        LlmError::InvalidResponse(_)
                            | LlmError::AuthenticationError(_)
                            | LlmError::PaymentRequired(_)
                            | LlmError::ModelNotFound(_)
                            | LlmError::FeatureNotSupported(_)
                    ) {
                        return Err(e);
                    }
                    last_error = e;
                    continue;
                }
            }
        }

        Err(LlmError::MaxRetriesExceeded(format!(
            "Transcription request failed after {} attempt(s): {}",
            self.network_retries + 1,
            last_error
        )))
    }

    fn transcription_model(&self) -> &str {
        &self.transcription_model
    }
}

/// Why a streamed answer failed: the error to retry with, and whether it was a
/// read timeout (an overload signal for the pacer).
#[derive(Debug)]
struct StreamFailure {
    error: LlmError,
    timed_out: bool,
}

impl StreamFailure {
    fn transport(error: reqwest::Error) -> Self {
        Self {
            timed_out: error.is_timeout(),
            error: LlmError::NetworkError(format!("LLM stream interrupted: {error}")),
        }
    }
}

impl From<LlmError> for StreamFailure {
    fn from(error: LlmError) -> Self {
        Self {
            error,
            timed_out: false,
        }
    }
}

/// Parse the JSON body a provider answered to a `stream: true` request it
/// ignored: a chat completion, or an `{"error": ...}` object (a failure).
fn parse_unstreamed_body(body: &str) -> Result<OpenAIResponse, StreamFailure> {
    let value: Value = serde_json::from_str(body).map_err(|e| {
        StreamFailure::from(LlmError::DeserializationError(format!(
            "Failed to parse non-SSE response to a streaming request: {e}. Raw body: {body}"
        )))
    })?;
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(StreamFailure::from(LlmError::ApiError(format!(
            "LLM reported an error: {error}"
        ))));
    }
    serde_json::from_value::<OpenAIResponse>(value).map_err(|e| {
        StreamFailure::from(LlmError::DeserializationError(format!(
            "Failed to parse response: {e}. Raw body: {body}"
        )))
    })
}

/// Incremental parser for an OpenAI-compatible `text/event-stream` chat body.
#[derive(Default)]
struct SseFold {
    pending: Vec<u8>,
    content: String,
    model: String,
    finish_reason: Option<String>,
    usage: Option<OpenAIUsage>,
    done: bool,
    /// An in-stream error chunk (`{"error": ...}`) or `finish_reason: "error"`;
    /// parsing stops at the first one.
    error: Option<String>,
}

impl SseFold {
    fn feed(&mut self, bytes: &[u8], sink: &dyn DeltaSink) {
        self.pending.extend_from_slice(bytes);
        while let Some(newline) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=newline).collect();
            self.line(&line, sink);
            if self.done || self.error.is_some() {
                return;
            }
        }
    }

    /// Flush a final line that arrived without a trailing newline.
    fn finish(&mut self, sink: &dyn DeltaSink) {
        if !self.done && self.error.is_none() && !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.line(&line, sink);
        }
    }

    fn line(&mut self, raw: &[u8], sink: &dyn DeltaSink) {
        let line = String::from_utf8_lossy(raw);
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            return; // comments (": keepalive"), `event:` and blank lines
        };
        let data = data.trim();
        if data == "[DONE]" {
            self.done = true;
            return;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return;
        };
        // The OpenAI SDK raises `APIError` on a chunk carrying `error`.
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            self.error = Some(error.to_string());
            return;
        }
        if let Some(model) = chunk["model"].as_str()
            && self.model.is_empty()
        {
            self.model = model.to_string();
        }
        if let Some(usage) = chunk.get("usage").filter(|u| u.is_object())
            && let Ok(usage) = serde_json::from_value::<OpenAIUsage>(usage.clone())
        {
            self.usage = Some(usage);
        }
        // The trailing usage chunk has `choices == []`.
        let Some(choice) = chunk["choices"].as_array().and_then(|c| c.first()) else {
            return;
        };
        if let Some(reason) = choice["finish_reason"].as_str() {
            if reason == "error" {
                // litellm raises on `finish_reason: "error"`.
                self.error = Some(format!("finish_reason \"error\" in chunk {chunk}"));
                return;
            }
            self.finish_reason = Some(reason.to_string());
        }
        // Role-only and finish chunks carry no content; list-shaped
        // (content-block) deltas are skipped rather than joined.
        if let Some(piece) = choice["delta"]["content"].as_str()
            && !piece.is_empty()
        {
            self.content.push_str(piece);
            sink.delta(piece);
        }
    }

    fn into_response(self) -> OpenAIResponse {
        OpenAIResponse {
            id: String::new(),
            object: "chat.completion".to_string(),
            created: 0,
            model: self.model,
            choices: vec![OpenAIChoice {
                index: 0,
                message: OpenAIMessage {
                    role: "assistant".to_string(),
                    content: Some(self.content),
                    reasoning: None,
                    refusal: None,
                    tool_calls: None,
                    function_call: None,
                },
                finish_reason: self.finish_reason,
            }],
            usage: self.usage,
        }
    }
}

// OpenAI API response types
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct OpenAIResponse {
    id: String,
    object: String,
    created: i64,
    model: String,
    choices: Vec<OpenAIChoice>,
    usage: Option<OpenAIUsage>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct OpenAIChoice {
    index: u32,
    message: OpenAIMessage,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct OpenAIMessage {
    role: String,
    content: Option<String>,
    reasoning: Option<String>,
    /// Structured-outputs refusal. OpenAI returns this *instead of* `content`
    /// when the model declines the request under a `response_format:
    /// json_schema`, so without it a refusal is indistinguishable from an empty
    /// answer and the reason the model gave is thrown away. Absent on every
    /// other mode and on servers that do not implement it.
    #[serde(default)]
    refusal: Option<String>,
    /// Modern tool-calling response (`tool_choice`/`tools`); the structured
    /// output is the first call's `function.arguments` JSON string.
    tool_calls: Option<Vec<OpenAIToolCall>>,
    /// Legacy `function_call` response (older OpenAI-compatible servers).
    function_call: Option<OpenAIFunctionCall>,
}

#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
struct OpenAIToolCall {
    #[serde(default)]
    id: Option<String>,
    #[serde(default, rename = "type")]
    call_type: Option<String>,
    /// Defaulted so a `tool_calls` entry missing its `function` object (seen on
    /// some OpenAI-compatible servers) does not fail deserialization of the whole
    /// response — the fallback chain then engages instead of erroring out.
    #[serde(default)]
    function: OpenAIFunctionCall,
}

#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
struct OpenAIFunctionCall {
    #[serde(default)]
    name: String,
    /// Defaulted to `""` so a `function` object without `arguments` deserializes
    /// (treated as empty → drives a retry / fallback) rather than erroring the
    /// entire `ApiResponse`.
    #[serde(default)]
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct OpenAIUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests drive configuration through the process env"
    )]
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test code — panics are acceptable"
    )]
    use super::*;

    #[tokio::test]
    async fn a_deferred_caller_is_woken_when_the_probe_ends_and_sees_its_outcome() {
        // cognee-rs#510: a caller deferred behind a probe waits for it instead of
        // taking the cascade. The wake-up is the owner's guard dropping the
        // channel's sender, and by then the reservation must already be gone and
        // the outcome recorded, or the woken caller would just be deferred again.
        let memo = Arc::new(JsonSchemaMemo::default());
        let RungDecision::Send {
            guard: Some(guard), ..
        } = memo.begin_rung(7, false)
        else {
            panic!("the first caller takes the reservation");
        };
        let RungDecision::Deferred(mut done) = memo.begin_rung(7, false) else {
            panic!("a second caller is deferred while the probe is held");
        };

        let waiter = {
            let memo = Arc::clone(&memo);
            tokio::spawn(async move {
                // Resolves with `Err` — nothing is ever sent, only dropped.
                assert!(done.changed().await.is_err());
                memo.begin_rung(7, false)
            })
        };
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "the waiter must block while the probe runs"
        );

        memo.record(7, JsonSchemaSupport::Strict);
        drop(guard);
        match waiter.await.unwrap() {
            RungDecision::Send { strict, guard } => {
                assert!(strict);
                assert!(guard.is_none(), "a settled level needs no reservation");
            }
            _ => panic!("the woken caller sends the recorded rung"),
        }
    }

    #[tokio::test]
    async fn a_probe_owner_that_unwinds_still_wakes_its_waiters() {
        // The owner can leave by a panic or a dropped future. The guard is the
        // only signal, so a waiter must wake on those paths too — and, with
        // nothing recorded, be offered the reservation itself.
        let memo = Arc::new(JsonSchemaMemo::default());
        let owner = {
            let memo = Arc::clone(&memo);
            tokio::spawn(async move {
                let _held = memo.begin_rung(9, false);
                std::future::pending::<()>().await;
            })
        };
        // Let the owner take the reservation.
        while memo.lock().probing.is_empty() {
            tokio::task::yield_now().await;
        }
        let RungDecision::Deferred(mut done) = memo.begin_rung(9, false) else {
            panic!("deferred while the owner holds the probe");
        };
        owner.abort();
        let _ = owner.await;
        tokio::time::timeout(std::time::Duration::from_secs(5), done.changed())
            .await
            .expect("cancelling the owner wakes the waiter")
            .expect_err("nothing is ever sent on the channel");
        assert!(matches!(
            memo.begin_rung(9, false),
            RungDecision::Send { guard: Some(_), .. }
        ));
    }

    #[test]
    fn begin_rung_reserves_discovery_and_lets_settled_levels_through() {
        let memo = Arc::new(JsonSchemaMemo::default());

        // Unknown: the first caller reserves, the second is deferred rather
        // than sending a duplicate probe.
        let first = memo.begin_rung(1, false);
        let guard = match first {
            RungDecision::Send { strict, guard } => {
                assert!(strict, "an unprobed schema starts at the strict rung");
                guard.expect("the first caller takes the reservation")
            }
            _ => panic!("expected Send"),
        };
        assert!(matches!(
            memo.begin_rung(1, false),
            RungDecision::Deferred(_)
        ));

        // The owner stays in while it walks the ladder: the demotion moves the
        // level to another *discovering* state, and `holding` keeps it from
        // contending with its own reservation.
        memo.record(1, JsonSchemaSupport::NonStrictPending);
        assert!(matches!(
            memo.begin_rung(1, false),
            RungDecision::Deferred(_)
        ));
        match memo.begin_rung(1, true) {
            RungDecision::Send { strict, guard } => {
                assert!(!strict, "the demoted rung is non-strict");
                assert!(guard.is_none(), "the owner keeps the guard it already has");
            }
            _ => panic!("expected Send"),
        }

        // Releasing it reopens discovery.
        drop(guard);
        assert!(matches!(
            memo.begin_rung(1, false),
            RungDecision::Send { guard: Some(_), .. }
        ));

        // A settled level needs no reservation at all, so concurrent callers
        // run at full rate.
        memo.record(2, JsonSchemaSupport::Strict);
        for _ in 0..3 {
            assert!(matches!(
                memo.begin_rung(2, false),
                RungDecision::Send {
                    strict: true,
                    guard: None
                }
            ));
        }

        memo.record(3, JsonSchemaSupport::Unsupported);
        assert!(matches!(
            memo.begin_rung(3, false),
            RungDecision::Unsupported
        ));
    }

    #[test]
    fn record_is_monotonic_and_bounded() {
        let memo = Arc::new(JsonSchemaMemo::default());

        // A slow caller's success cannot resurrect a shape a faster one already
        // saw refused.
        memo.record(7, JsonSchemaSupport::Unsupported);
        memo.record(7, JsonSchemaSupport::Strict);
        assert_eq!(memo.level(7), JsonSchemaSupport::Unsupported);

        // The map is keyed on caller-supplied schemas, so it must not grow
        // without bound. Past the cap it is dropped and rebuilt rather than
        // evicted from: every entry is equally true, so there is no recency to
        // order by, and the cost is only a re-probe.
        // Fill to exactly the cap — entry 7 above is the first of them.
        for i in 0..JsonSchemaMemo::MAX_REMEMBERED_SCHEMAS as u64 - 1 {
            memo.record(1000 + i, JsonSchemaSupport::Unsupported);
        }
        assert_eq!(
            memo.lock().levels.len(),
            JsonSchemaMemo::MAX_REMEMBERED_SCHEMAS,
            "filling up to the cap does not reset",
        );
        memo.record(u64::MAX, JsonSchemaSupport::Unsupported);
        assert_eq!(
            memo.lock().levels.len(),
            1,
            "the cap clears the map and keeps only the new entry"
        );

        // A fingerprint already present does not trip the cap, so a steady
        // workload never resets.
        memo.record(u64::MAX, JsonSchemaSupport::Unsupported);
        assert_eq!(memo.lock().levels.len(), 1);
    }

    #[test]
    fn mode_probe_tries_the_mode_until_the_miss_threshold() {
        let probe = super::ModeProbe::new();

        // Below the threshold every call still attempts the mode: a single bad
        // response must not disable it.
        for _ in 0..super::ModeProbe::MISS_THRESHOLD - 1 {
            probe.record_useless();
            assert!(
                probe.should_try(),
                "must keep probing below MISS_THRESHOLD consecutive misses"
            );
        }

        probe.record_useless();
        assert!(
            !probe.should_try(),
            "must stop sending the mode once MISS_THRESHOLD is reached"
        );
    }

    #[test]
    fn mode_probe_resets_when_the_mode_produces_something() {
        let probe = super::ModeProbe::new();
        for _ in 0..super::ModeProbe::MISS_THRESHOLD {
            probe.record_useless();
        }
        assert!(!probe.should_try(), "tripped");

        // One useful answer clears the suspicion outright.
        probe.record_useful();
        assert!(
            probe.should_try(),
            "a mode that produced output must be tried again"
        );
        assert_eq!(probe.misses(), 0, "the observed count is reset too");
    }

    #[test]
    fn mode_probe_re_probes_after_the_interval() {
        let probe = super::ModeProbe::new();
        for _ in 0..super::ModeProbe::MISS_THRESHOLD {
            probe.record_useless();
        }

        // Skips for the whole interval...
        for i in 0..super::ModeProbe::RE_PROBE_INTERVAL {
            assert!(!probe.should_try(), "call {i} should still skip");
        }
        // ...then lets exactly one call through, so an endpoint that gains a
        // parser recovers without restarting the process.
        assert!(
            probe.should_try(),
            "must re-probe once RE_PROBE_INTERVAL calls have been skipped"
        );
        assert!(
            !probe.should_try(),
            "the re-probe is one call, not a permanent reset"
        );
    }

    #[test]
    fn mode_probe_reports_the_observed_miss_count() {
        // The skip log names what was seen rather than the constant, so an
        // operator can tell three real misses from a mode that was skipped for
        // another reason.
        let probe = super::ModeProbe::new();
        assert_eq!(probe.record_useless(), 1);
        assert_eq!(probe.record_useless(), 2);
        assert_eq!(probe.misses(), 2);
    }

    #[test]
    fn cascade_probe_tracks_tools_and_legacy_independently() {
        // A server that accepts legacy `functions` but not modern `tools` is
        // exactly why the cascade exists; one shared counter would skip the mode
        // that works.
        let probe = super::CascadeProbe::new();
        for _ in 0..super::ModeProbe::MISS_THRESHOLD {
            probe.tools.record_useless();
        }
        assert!(!probe.tools.should_try(), "tool calling is tripped");
        assert!(
            probe.legacy.should_try(),
            "legacy mode must be unaffected by tool-calling misses"
        );
    }

    #[test]
    fn test_model_is_used_verbatim() {
        // The adapter no longer strips provider prefixes — that is owned by
        // `build_openai_compatible_adapter`. The model must reach the wire
        // exactly as constructed so real slugs containing a slash (e.g.
        // Baseten's `openai/gpt-oss-120b`) are preserved.
        let adapter = OpenAIAdapter::new("openai/gpt-oss-120b", "test-key", None).unwrap();
        assert_eq!(adapter.model(), "openai/gpt-oss-120b");
        let adapter = OpenAIAdapter::new("gpt-5-mini", "test-key", None).unwrap();
        assert_eq!(adapter.model(), "gpt-5-mini");
    }

    #[test]
    fn test_tool_call_missing_arguments_deserializes_to_empty() {
        // #7: a `tool_calls` entry whose `function` lacks `arguments` must not
        // fail deserialization of the whole response — it defaults to "" so the
        // fallback chain engages.
        let raw = r#"{
            "id":"x","object":"chat.completion","created":1,"model":"m",
            "choices":[{"index":0,"message":{"role":"assistant","tool_calls":[
                {"id":"c1","type":"function","function":{"name":"extract_structured_data"}}
            ]},"finish_reason":"tool_calls"}]
        }"#;
        let resp: OpenAIResponse =
            serde_json::from_str(raw).expect("missing arguments should default, not error");
        let call = &resp.choices[0].message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.function.arguments, "");
    }

    #[test]
    fn test_tool_call_missing_function_deserializes() {
        // #7: a `tool_calls` entry with no `function` object at all must also
        // deserialize (defaulted) rather than erroring the whole `ApiResponse`.
        let raw = r#"{
            "id":"x","object":"chat.completion","created":1,"model":"m",
            "choices":[{"index":0,"message":{"role":"assistant","tool_calls":[
                {"id":"c1","type":"function"}
            ]},"finish_reason":"tool_calls"}]
        }"#;
        let resp: OpenAIResponse =
            serde_json::from_str(raw).expect("missing function should default, not error");
        let call = &resp.choices[0].message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.function.name, "");
        assert_eq!(call.function.arguments, "");
    }

    #[test]
    fn test_openai_adapter_creation() {
        let adapter = OpenAIAdapter::new("gpt-4", "test-key", None);
        assert!(adapter.is_ok());

        let adapter = adapter.unwrap();
        assert_eq!(adapter.model(), "gpt-4");
        assert_eq!(adapter.base_url, OpenAIAdapter::DEFAULT_BASE_URL);
        assert_eq!(
            adapter.structured_output_retries,
            OpenAIAdapter::DEFAULT_STRUCTURED_OUTPUT_RETRIES
        );
    }

    #[test]
    fn test_configurable_structured_output_retries() {
        let adapter = OpenAIAdapter::new("gpt-4", "test-key", None)
            .unwrap()
            .with_structured_output_retries(5);
        assert_eq!(adapter.structured_output_retries, 5);

        let adapter = OpenAIAdapter::new("gpt-4", "test-key", None)
            .unwrap()
            .with_structured_output_retries(0);
        assert_eq!(adapter.structured_output_retries, 1);
    }

    #[test]
    fn test_openai_adapter_custom_base_url() {
        let adapter = OpenAIAdapter::new(
            "gpt-4",
            "test-key",
            Some("https://custom.api.com/v1".to_string()),
        );
        assert!(adapter.is_ok());

        let adapter = adapter.unwrap();
        assert_eq!(adapter.base_url, "https://custom.api.com/v1");
    }

    #[test]
    fn test_base_url_trailing_slash_is_normalized() {
        // The Gemini OpenAI-compat base ends in `/`; without normalisation the
        // request URL would be `.../openai//chat/completions` and 404.
        let adapter = OpenAIAdapter::new(
            "gemini-2.0-flash",
            "test-key",
            Some("https://generativelanguage.googleapis.com/v1beta/openai/".to_string()),
        )
        .unwrap();
        assert_eq!(
            adapter.base_url,
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );
    }

    #[test]
    fn openai_mode_has_no_api_version_and_bearer_url() {
        let adapter = OpenAIAdapter::new("gpt-4o-mini", "sk-test", None).unwrap();
        assert!(adapter.api_version.is_none());
        // No api-version query on the standard OpenAI path.
        assert_eq!(
            adapter.endpoint_url("chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn with_api_version_enables_azure_mode_and_query() {
        let adapter = OpenAIAdapter::new(
            "gpt-4o-mini",
            "sk-test",
            Some("https://res.openai.azure.com/openai/deployments/gpt-4o-mini".to_string()),
        )
        .unwrap()
        .with_api_version("2024-12-01-preview");
        assert_eq!(adapter.api_version.as_deref(), Some("2024-12-01-preview"));
        assert_eq!(
            adapter.endpoint_url("chat/completions"),
            "https://res.openai.azure.com/openai/deployments/gpt-4o-mini/chat/completions?api-version=2024-12-01-preview"
        );
    }

    #[test]
    fn endpoint_url_hardens_against_double_query_and_encodes_api_version() {
        // base_url already carrying a query must not yield a malformed double-`?`;
        // the api-version is appended with `&`.
        let with_query = OpenAIAdapter::new(
            "gpt-4o-mini",
            "sk-test",
            Some("https://res.openai.azure.com/openai/deployments/gpt-4o-mini?foo=bar".to_string()),
        )
        .unwrap()
        .with_api_version("2024-12-01-preview");
        let url = with_query.endpoint_url("chat/completions");
        assert_eq!(url.matches('?').count(), 1, "exactly one '?': {url}");
        assert!(url.contains("foo=bar"), "existing query preserved: {url}");
        assert!(
            url.contains("api-version=2024-12-01-preview"),
            "api-version appended: {url}"
        );
        // The route must stay in the PATH, not slide into the query value: a
        // raw `{base}?foo=bar` + `/chat/completions` concat would leave the path
        // at `.../gpt-4o-mini` and 404 every request.
        let parsed = reqwest::Url::parse(&url).expect("endpoint_url produced a valid URL");
        assert!(
            parsed
                .path()
                .ends_with("/openai/deployments/gpt-4o-mini/chat/completions"),
            "route stays in the path when base_url carries a query: {}",
            parsed.path()
        );

        // A base_url that already carries `api-version=...` (e.g. a copied Azure
        // portal Target URI) must NOT yield a duplicate: the configured version
        // wins and appears exactly once.
        let dup = OpenAIAdapter::new(
            "gpt-4o-mini",
            "sk-test",
            Some(
                "https://res.openai.azure.com/openai/deployments/gpt-4o-mini?api-version=2023-05-15"
                    .to_string(),
            ),
        )
        .unwrap()
        .with_api_version("2024-12-01-preview");
        let url = dup.endpoint_url("chat/completions");
        let parsed = reqwest::Url::parse(&url).expect("valid URL");
        let versions: Vec<_> = parsed
            .query_pairs()
            .filter(|(k, _)| k == "api-version")
            .map(|(_, v)| v.into_owned())
            .collect();
        assert_eq!(
            versions,
            vec!["2024-12-01-preview".to_string()],
            "exactly one api-version, configured value wins: {url}"
        );

        // A value with a reserved character is percent-encoded, not interpolated raw.
        let odd = OpenAIAdapter::new(
            "gpt-4o-mini",
            "sk-test",
            Some("https://res.openai.azure.com/openai/deployments/gpt-4o-mini".to_string()),
        )
        .unwrap()
        .with_api_version("2024 preview&x=1");
        let url = odd.endpoint_url("chat/completions");
        assert!(
            !url.contains("api-version=2024 preview&x=1"),
            "raw value must not appear unencoded: {url}"
        );
        assert!(url.contains("api-version="), "api-version present: {url}");
    }

    #[test]
    fn with_api_version_empty_stays_openai_mode() {
        let adapter = OpenAIAdapter::new("gpt-4o-mini", "sk-test", None)
            .unwrap()
            .with_api_version("   ");
        assert!(adapter.api_version.is_none());
    }

    #[test]
    fn test_is_reasoning_model_matches_openai_families() {
        let cases = [
            ("gpt-5", true),
            ("gpt-5-mini", true),
            ("gpt-5-2025-06-01", true),
            ("o1", true),
            ("o1-mini", true),
            ("o3", true),
            ("o3-mini", true),
            ("o4-mini", true),
            ("GPT-5-Mini", true),
            ("gpt-4o-mini", false),
            ("gpt-4-turbo", false),
            ("gpt-3.5-turbo", false),
            ("o-foo", false),
        ];
        for (model, expected) in cases {
            let adapter = OpenAIAdapter::new(model, "test-key", None).unwrap();
            assert_eq!(
                adapter.is_reasoning_model(),
                expected,
                "is_reasoning_model({model})"
            );
        }
    }

    #[test]
    fn test_is_reasoning_model_skipped_for_custom_base_url() {
        // Custom OpenAI-compatible endpoints (Ollama, vLLM, …) may have
        // model names that look like reasoning families but still accept
        // legacy sampling parameters — the gate is conservative.
        let adapter = OpenAIAdapter::new(
            "gpt-5-mini",
            "test-key",
            Some("http://localhost:11434/v1".to_string()),
        )
        .unwrap();
        assert!(!adapter.is_reasoning_model());
    }

    #[test]
    fn is_reasoning_model_detected_on_azure_and_remote_gateways() {
        // The bug this fixes: a host gate on api.openai.com left Azure o-series /
        // gpt-5 deployments sending max_tokens + temperature, which Azure 400s on
        // every call. Detection is now name-based, so the Azure deployment matches.
        let azure = OpenAIAdapter::new(
            "o3-mini",
            "sk-test",
            Some("https://my-resource.openai.azure.com/openai/deployments/o3".to_string()),
        )
        .unwrap()
        .with_api_version("2024-12-01-preview");
        assert!(azure.is_reasoning_model());

        // A remote (non-local) OpenAI-compatible gateway serving a reasoning
        // model is detected too, since detection is host-agnostic.
        let gateway = OpenAIAdapter::new(
            "gpt-5",
            "sk-test",
            Some("https://gateway.example.com/v1".to_string()),
        )
        .unwrap();
        assert!(gateway.is_reasoning_model());

        // Regression: the old substring scan misclassified a genuinely remote
        // host as local when the URL merely contained a loopback token. A
        // `localhost` subdomain label must NOT suppress detection.
        let subdomain = OpenAIAdapter::new(
            "o3-mini",
            "sk-test",
            Some("https://o3.localhost.example.com/v1".to_string()),
        )
        .unwrap();
        assert!(subdomain.is_reasoning_model());
        // `127.0.0.1` appearing only in a path must NOT suppress detection.
        let path_ip = OpenAIAdapter::new(
            "gpt-5",
            "sk-test",
            Some("https://gateway.example.com/proxy/127.0.0.1/v1".to_string()),
        )
        .unwrap();
        assert!(path_ip.is_reasoning_model());
        // An actual loopback host is still suppressed (local runtimes reject the shape).
        let loopback = OpenAIAdapter::new(
            "o3-mini",
            "sk-test",
            Some("http://127.0.0.1:8080/v1".to_string()),
        )
        .unwrap();
        assert!(!loopback.is_reasoning_model());

        // A genuinely remote endpoint that merely listens on Ollama's default
        // port 11434 is NOT local: a real reasoning model there still gets the
        // reasoning shape. (The port shortcut is gated on a private host.)
        let remote_11434 = OpenAIAdapter::new(
            "gpt-5",
            "sk-test",
            Some("https://gateway.example.com:11434/v1".to_string()),
        )
        .unwrap();
        assert!(remote_11434.is_reasoning_model());

        // Ollama on a private-network host (RFC-1918 + port 11434) is local, so
        // a name-colliding model is suppressed.
        let lan_ollama = OpenAIAdapter::new(
            "o3-mini",
            "sk-test",
            Some("http://192.168.1.5:11434/v1".to_string()),
        )
        .unwrap();
        assert!(!lan_ollama.is_reasoning_model());

        // A private-network host on a non-Ollama port is treated as remote (often
        // a proxy to real OpenAI), so the reasoning shape applies.
        let lan_gateway = OpenAIAdapter::new(
            "gpt-5",
            "sk-test",
            Some("http://192.168.1.5:8000/v1".to_string()),
        )
        .unwrap();
        assert!(lan_gateway.is_reasoning_model());
    }

    #[test]
    fn is_reasoning_model_detected_from_azure_deployment_segment() {
        // Azure ignores the request-body model for routing (the deployment is in
        // the URL) and the docs tell operators the value is inert, so a reasoning
        // deployment is reachable with a non-reasoning LLM_MODEL. The deployment
        // segment must still trigger detection, else Azure 400s on max_tokens +
        // temperature for every call.
        let by_deployment = OpenAIAdapter::new(
            "gpt-4o-mini", // a non-reasoning placeholder, as .env.example ships
            "sk-test",
            Some("https://my-resource.openai.azure.com/openai/deployments/o3-prod".to_string()),
        )
        .unwrap()
        .with_api_version("2024-12-01-preview");
        assert!(by_deployment.is_reasoning_model());

        // A non-reasoning deployment name with a non-reasoning model stays legacy.
        let non_reasoning = OpenAIAdapter::new(
            "gpt-4o-mini",
            "sk-test",
            Some("https://my-resource.openai.azure.com/openai/deployments/chat-prod".to_string()),
        )
        .unwrap()
        .with_api_version("2024-12-01-preview");
        assert!(!non_reasoning.is_reasoning_model());

        // The deployment fallback is gated on the Azure host: a NON-Azure gateway
        // whose path merely contains a `deployments/<reasoning-name>` route
        // segment must NOT be misclassified (it may only accept legacy params).
        let non_azure_deployments_path = OpenAIAdapter::new(
            "my-alias", // non-reasoning model name
            "sk-test",
            Some("https://gw.example.com/deployments/o3-router/v1".to_string()),
        )
        .unwrap();
        assert!(!non_azure_deployments_path.is_reasoning_model());
    }

    #[test]
    fn with_reasoning_override_forces_detection_either_way() {
        // `never` un-fires a name/host match (remote gateway serving a
        // reasoning-named model that only accepts legacy parameters).
        let forced_off = OpenAIAdapter::new(
            "gpt-5",
            "sk-test",
            Some("https://gateway.example.com/v1".to_string()),
        )
        .unwrap()
        .with_reasoning_override(Some(false));
        assert!(!forced_off.is_reasoning_model());

        // `always` fires even for an opaque non-reasoning-looking alias.
        let forced_on = OpenAIAdapter::new(
            "my-alias",
            "sk-test",
            Some("https://gateway.example.com/v1".to_string()),
        )
        .unwrap()
        .with_reasoning_override(Some(true));
        assert!(forced_on.is_reasoning_model());

        // `None` (auto) leaves auto-detection untouched.
        let auto = OpenAIAdapter::new(
            "gpt-5",
            "sk-test",
            Some("https://gateway.example.com/v1".to_string()),
        )
        .unwrap()
        .with_reasoning_override(None);
        assert!(auto.is_reasoning_model());
    }

    #[test]
    fn test_write_max_tokens_renames_key_for_reasoning_models() {
        let mut body = json!({"model": "gpt-5-mini"});
        let reasoning = OpenAIAdapter::new("gpt-5-mini", "test-key", None).unwrap();
        reasoning.write_max_tokens(&mut body, Some(2048));
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["max_completion_tokens"], 2048);

        let mut body = json!({"model": "gpt-4o-mini"});
        let classic = OpenAIAdapter::new("gpt-4o-mini", "test-key", None).unwrap();
        classic.write_max_tokens(&mut body, Some(2048));
        assert_eq!(body["max_tokens"], 2048);
        assert!(body.get("max_completion_tokens").is_none());

        // None leaves body untouched.
        let mut body = json!({"model": "gpt-5-mini"});
        reasoning.write_max_tokens(&mut body, None);
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("max_completion_tokens").is_none());
    }

    /// TOP-8: cognify's chunk-size auto-calculation reads the adapter's ceiling,
    /// so it must reflect the configured `LLM_MAX_COMPLETION_TOKENS`.
    #[test]
    fn max_completion_tokens_reports_the_configured_ceiling() {
        let adapter = OpenAIAdapter::new("gpt-4o-mini", "k", None)
            .expect("adapter builds")
            .with_default_max_tokens(Some(4096));
        assert_eq!(adapter.max_completion_tokens(), 4096);
    }

    #[test]
    fn max_completion_tokens_falls_back_when_no_cap_is_configured() {
        // `None` ("send no default cap") carries no size information, so chunk
        // sizing uses the shared default rather than treating it as zero.
        let adapter = OpenAIAdapter::new("gpt-4o-mini", "k", None)
            .expect("adapter builds")
            .with_default_max_tokens(None);
        assert_eq!(
            adapter.max_completion_tokens(),
            OpenAIAdapter::DEFAULT_MAX_COMPLETION_TOKENS
        );
    }

    #[test]
    fn default_max_tokens_governs_option_less_generate_in_azure_mode() {
        // The behaviour the Azure factory relies on (`.with_default_max_tokens`):
        // an option-less generate() must send the configured ceiling, not the
        // hardcoded 16384. Regression guard for the Azure factory previously
        // omitting the setter, which made Azure ignore LLM_MAX_COMPLETION_TOKENS.
        let azure = OpenAIAdapter::new(
            "gpt-4o-mini",
            "sk-test",
            Some("https://res.openai.azure.com/openai/deployments/gpt-4o-mini".to_string()),
        )
        .unwrap()
        .with_api_version("2024-12-01-preview")
        .with_default_max_tokens(Some(4096));
        assert_eq!(azure.resolve_options(None).max_tokens, Some(4096));

        // Explicit caller options still win over the configured default.
        let explicit = GenerationOptions {
            max_tokens: Some(256),
            ..GenerationOptions::default()
        };
        assert_eq!(azure.resolve_options(Some(explicit)).max_tokens, Some(256));
    }

    #[test]
    fn test_apply_extra_args_fills_missing_keys_only() {
        // Mirrors Python's `{**self.llm_args, **kwargs}`: llm_args fill gaps,
        // explicitly-set request params win.
        let args = json!({"max_tokens": 16384, "top_p": 0.9})
            .as_object()
            .unwrap()
            .clone();
        let adapter = OpenAIAdapter::new("gpt-4o-mini", "test-key", None)
            .unwrap()
            .with_extra_args(args);

        // `max_tokens` absent → filled from extra_args; existing `temperature`
        // untouched (not in extra_args); `top_p` filled.
        let mut body = json!({"model": "gpt-4o-mini", "temperature": 0.0});
        adapter.apply_extra_args(&mut body);
        assert_eq!(body["max_tokens"], 16384);
        assert_eq!(body["top_p"], 0.9);
        assert_eq!(body["temperature"], 0.0);

        // An explicitly-set key is NOT overwritten by extra_args.
        let mut body = json!({"model": "gpt-4o-mini", "max_tokens": 512});
        adapter.apply_extra_args(&mut body);
        assert_eq!(body["max_tokens"], 512);
    }

    #[test]
    fn test_apply_extra_args_translates_max_tokens_for_reasoning_models() {
        // #1: `write_max_tokens` emits `max_completion_tokens` for a reasoning
        // model; a bare `LLM_ARGS` `max_tokens` must be folded into
        // `max_completion_tokens` (never sent alongside it), or OpenAI 400s on
        // both keys.
        let args = json!({"max_tokens": 16384}).as_object().unwrap().clone();
        let reasoning = OpenAIAdapter::new("gpt-5-mini", "test-key", None)
            .unwrap()
            .with_extra_args(args.clone());

        // Body already carries `max_completion_tokens` (from write_max_tokens):
        // the extra `max_tokens` must NOT be added, and no bare `max_tokens` key.
        let mut body = json!({"model": "gpt-5-mini", "max_completion_tokens": 2048});
        reasoning.apply_extra_args(&mut body);
        assert!(
            body.get("max_tokens").is_none(),
            "reasoning model must never carry a bare max_tokens"
        );
        assert_eq!(
            body["max_completion_tokens"], 2048,
            "explicit max_completion_tokens must win over LLM_ARGS"
        );

        // Body has no output cap yet: the LLM_ARGS max_tokens fills
        // max_completion_tokens (translated), still no bare max_tokens.
        let mut body = json!({"model": "gpt-5-mini"});
        reasoning.apply_extra_args(&mut body);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["max_completion_tokens"], 16384);

        // A classic (non-reasoning) model keeps the bare max_tokens.
        let classic = OpenAIAdapter::new("gpt-4o-mini", "test-key", None)
            .unwrap()
            .with_extra_args(args);
        let mut body = json!({"model": "gpt-4o-mini"});
        classic.apply_extra_args(&mut body);
        assert_eq!(body["max_tokens"], 16384);
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn test_apply_extra_args_drops_suppressed_sampling_params_for_reasoning() {
        // Reasoning models reject temperature/top_p/frequency_penalty/
        // presence_penalty, and the request builder omits them. An LLM_ARGS value
        // for any of these must NOT be re-added by apply_extra_args, else the call
        // 400s ("Unsupported value: temperature").
        let args = json!({
            "temperature": 0.3,
            "top_p": 0.9,
            "frequency_penalty": 0.1,
            "presence_penalty": 0.2,
            "logit_bias": {"50256": -100}
        })
        .as_object()
        .unwrap()
        .clone();

        let reasoning = OpenAIAdapter::new("gpt-5-mini", "test-key", None)
            .unwrap()
            .with_extra_args(args.clone());
        let mut body = json!({"model": "gpt-5-mini"});
        reasoning.apply_extra_args(&mut body);
        for suppressed in [
            "temperature",
            "top_p",
            "frequency_penalty",
            "presence_penalty",
        ] {
            assert!(
                body.get(suppressed).is_none(),
                "reasoning model must not carry {suppressed}"
            );
        }
        // Non-sampling extra args (e.g. logit_bias) are still applied.
        assert_eq!(body["logit_bias"]["50256"], -100);

        // A classic model keeps all of them (they are valid there).
        let classic = OpenAIAdapter::new("gpt-4o-mini", "test-key", None)
            .unwrap()
            .with_extra_args(args);
        let mut body = json!({"model": "gpt-4o-mini"});
        classic.apply_extra_args(&mut body);
        assert_eq!(body["temperature"], 0.3);
        assert_eq!(body["top_p"], 0.9);
        assert_eq!(body["frequency_penalty"], 0.1);
        assert_eq!(body["presence_penalty"], 0.2);
    }

    #[test]
    fn test_apply_extra_args_empty_is_noop() {
        let adapter = OpenAIAdapter::new("gpt-4o-mini", "test-key", None).unwrap();
        let mut body = json!({"model": "gpt-4o-mini"});
        let before = body.clone();
        adapter.apply_extra_args(&mut body);
        assert_eq!(body, before);
    }

    #[test]
    fn test_message_conversion() {
        let messages = vec![
            Message {
                role: MessageRole::System,
                content: "You are helpful".to_string(),
            },
            Message {
                role: MessageRole::User,
                content: "Hello".to_string(),
            },
        ];

        let converted = OpenAIAdapter::convert_messages(&messages);
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0]["role"], "system");
        assert_eq!(converted[0]["content"], "You are helpful");
        assert_eq!(converted[1]["role"], "user");
        assert_eq!(converted[1]["content"], "Hello");
    }

    #[test]
    fn test_context_length() {
        let adapter = OpenAIAdapter::new("gpt-4-turbo-preview", "key", None).unwrap();
        assert_eq!(adapter.max_context_length(), 128_000);

        let adapter = OpenAIAdapter::new("gpt-4", "key", None).unwrap();
        assert_eq!(adapter.max_context_length(), 8_192);

        let adapter = OpenAIAdapter::new("gpt-3.5-turbo-16k", "key", None).unwrap();
        assert_eq!(adapter.max_context_length(), 16_384);

        // Current families must not fall through to the `gpt-4` / default arms.
        for (model, window) in [
            ("gpt-5-mini", 272_000),
            ("gpt-4.1-mini", 1_047_576),
            ("gpt-4o-mini", 128_000),
            ("gpt-4o", 128_000),
            ("o3-mini", 200_000),
            ("o4-mini", 200_000),
        ] {
            let adapter = OpenAIAdapter::new(model, "key", None).unwrap();
            assert_eq!(adapter.max_context_length(), window, "{model}");
        }
    }

    #[test]
    fn test_supports_vision_gpt4o() {
        let adapter = OpenAIAdapter::new("gpt-4o", "key", None).unwrap();
        assert!(adapter.supports_vision());
    }

    #[test]
    fn test_supports_vision_gpt4_turbo() {
        let adapter = OpenAIAdapter::new("gpt-4-turbo", "key", None).unwrap();
        assert!(adapter.supports_vision());
    }

    #[test]
    fn test_supports_vision_gpt4o_mini() {
        let adapter = OpenAIAdapter::new("gpt-4o-mini", "key", None).unwrap();
        assert!(adapter.supports_vision());
    }

    #[test]
    fn test_supports_vision_gpt35_is_false() {
        let adapter = OpenAIAdapter::new("gpt-3.5-turbo", "key", None).unwrap();
        assert!(!adapter.supports_vision());
    }

    #[test]
    fn test_supports_vision_llava() {
        let adapter = OpenAIAdapter::new("llava:13b", "key", None).unwrap();
        assert!(adapter.supports_vision());
    }

    #[test]
    fn test_supports_vision_o1() {
        let adapter = OpenAIAdapter::new("o1-preview", "key", None).unwrap();
        assert!(adapter.supports_vision());
    }

    #[test]
    fn test_supports_vision_gemma3() {
        let adapter = OpenAIAdapter::new("gemma3:12b", "key", None).unwrap();
        assert!(adapter.supports_vision());
    }

    #[tokio::test]
    async fn transcribe_image_rejects_non_image_mime() {
        let adapter = OpenAIAdapter::new("gpt-4o", "fake-key", None).unwrap();
        let result = adapter
            .transcribe_image(b"not-an-image", "text/plain", None)
            .await;
        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), LlmError::InvalidResponse(_)),
            "Expected InvalidResponse for non-image MIME type"
        );
    }

    #[test]
    fn test_transcription_model_default() {
        // Clear the env var to test the default value.
        // SAFETY: This test is single-threaded and no other thread reads
        // TRANSCRIPTION_MODEL concurrently.
        unsafe { std::env::remove_var("TRANSCRIPTION_MODEL") };
        let adapter = OpenAIAdapter::new("gpt-4", "key", None).unwrap();
        assert_eq!(adapter.transcription_model(), "whisper-1");
    }

    #[test]
    fn test_transcription_model_custom() {
        let adapter = OpenAIAdapter::new("gpt-4", "key", None)
            .unwrap()
            .with_transcription_model("whisper-large-v3");
        assert_eq!(adapter.transcription_model(), "whisper-large-v3");
    }

    /// A legacy config's `"transcription_model": ""` must not reach the wire
    /// as `model=""`: blank means unset, so the default stays.
    #[test]
    fn test_transcription_model_blank_keeps_default() {
        let adapter = OpenAIAdapter::new("gpt-4", "key", None)
            .unwrap()
            .with_transcription_model("")
            .with_transcription_model("  ");
        assert_eq!(
            adapter.transcription_model(),
            OpenAIAdapter::DEFAULT_TRANSCRIPTION_MODEL
        );
    }

    #[test]
    fn test_audio_mime_type_mapping() {
        assert_eq!(audio_mime_type("mp3"), "audio/mpeg");
        assert_eq!(audio_mime_type("mpeg"), "audio/mpeg");
        assert_eq!(audio_mime_type("mpga"), "audio/mpeg");
        assert_eq!(audio_mime_type("mp4"), "audio/mp4");
        assert_eq!(audio_mime_type("m4a"), "audio/mp4");
        assert_eq!(audio_mime_type("wav"), "audio/wav");
        assert_eq!(audio_mime_type("webm"), "audio/webm");
        assert_eq!(audio_mime_type("flac"), "audio/flac");
        assert_eq!(audio_mime_type("ogg"), "audio/ogg");
    }
}
