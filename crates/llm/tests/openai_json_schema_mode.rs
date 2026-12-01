//! `LLM_STRUCTURED_OUTPUT_MODE=json_schema` — constrained decoding, and the
//! demotion ladder that makes it safe to turn on.
//!
//! The mode asks for `response_format: {"type": "json_schema", "json_schema":
//! {"strict": true, …}}`, which on a supporting backend constrains the sampler
//! itself rather than merely describing the target in the prompt. Python's
//! default `litellm_native` path sends the same request whenever litellm's model
//! table says the model supports it; Rust has no such table for an arbitrary
//! OpenAI-compatible base URL, so the knob is where the operator supplies it
//! (SDK-630).
//!
//! What these tests pin down:
//!
//! - the wire shape, including that the strict form really is the all-required /
//!   `additionalProperties: false` rewrite, which is what OpenAI requires and
//!   what the demotion ladder exists to survive;
//! - the ladder itself — strict → non-strict → out to the cascade — and that
//!   only a *shape* rejection (HTTP 400 / 501) moves it;
//! - that each step is remembered per schema, so a refusing endpoint pays one
//!   wasted request per distinct schema rather than one per call;
//! - that the first probe for a schema is single-flighted, which is what makes
//!   that per-schema claim true under cognify's concurrency rather than only for
//!   a serial caller;
//! - that a model *refusal* is neither an empty answer nor a reason to demote;
//! - that `auto` is untouched: no constrained request is ever sent under it.
//!
//! Two couplings worth naming, because a refactor elsewhere could break the
//! demotion silently and no other test would notice. `demotes_on_bad_request`
//! depends on a 400 arriving as `LlmError::InvalidResponse("Bad request: …")`,
//! the one arm `is_request_shape_rejection` matches by string;
//! `demotes_on_not_implemented_and_falls_through_to_the_cascade` depends on a
//! 501 being *terminal* in the transport layer, since a retried 501 would arrive
//! as `MaxRetriesExceeded`, which the cascade treats as fatal — the mode would
//! fail the call instead of falling back. Both are asserted here through
//! behaviour, not by reading the adapter's internals.
//!
//! Mock discrimination, following `openai_structured_output_mode.rs`:
//! `body_includes("\"json_schema\"")` identifies mode 0 (no other mode names it,
//! and the test schemas carry no `$schema` URL), split into two mocks by
//! `"strict":true` for the two rungs of the ladder.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test code — panics are acceptable"
)]

use cognee_llm::{Llm, LlmExt, OpenAIAdapter, StructuredOutputMode};
use httpmock::prelude::*;
use serde_json::json;

/// A parseable payload in `content` — what every mode here answers with.
/// Constrained decoding returns its document in `content`, exactly as JSON mode
/// does; there is no native tool-call envelope to unwrap.
const USABLE: &str = r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
    "choices":[{"index":0,"message":{"role":"assistant",
        "content":"{\"foo\":\"bar\"}"},
      "finish_reason":"stop"}]}"#;

/// Two properties, one of them absent from `required`, so the strict rewrite has
/// something to do and the shape assertion below is not vacuous.
fn schema() -> serde_json::Value {
    json!({
        "type": "object",
        "required": ["foo"],
        "properties": {"foo": {"type": "string"}, "bar": {"type": "string"}},
    })
}

/// A second, structurally different schema — for the per-schema memo test.
fn other_schema() -> serde_json::Value {
    json!({"type": "object", "properties": {"baz": {"type": "string"}}})
}

/// A typed target, so the typed validator runs: an answer without `foo` fails it.
#[derive(Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct Foo {
    foo: String,
}

fn adapter(server: &MockServer, mode: StructuredOutputMode) -> OpenAIAdapter {
    OpenAIAdapter::new("gpt-4o-mini", "test-key", Some(server.base_url()))
        .unwrap()
        .with_network_retries(0)
        .with_structured_output_retries(1)
        .with_structured_output_mode(mode)
}

/// The constrained request carrying `"strict":true`.
async fn strict_mock<'a>(server: &'a MockServer, status: u16, body: &str) -> httpmock::Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes("\"strict\":true");
            then.status(status)
                .header("content-type", "application/json")
                .body(body);
        })
        .await
}

/// The demoted constrained request: same envelope, no `strict`.
async fn non_strict_mock<'a>(
    server: &'a MockServer,
    status: u16,
    body: &str,
) -> httpmock::Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_excludes("\"strict\":true");
            then.status(status)
                .header("content-type", "application/json")
                .body(body);
        })
        .await
}

/// Mode 1 of the cascade — the demotion target.
async fn tools_mock<'a>(server: &'a MockServer, body: &str) -> httpmock::Mock<'a> {
    server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"tools\"")
                .body_excludes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(body);
        })
        .await
}

#[tokio::test]
async fn sends_a_strict_constrained_request_and_nothing_else() {
    let server = MockServer::start_async().await;
    // Asserts the *content* of the strict request, not merely that one was sent:
    // `bar` was optional in the input schema and is required on the wire, and
    // every object node is closed. Without both, OpenAI rejects `strict: true`.
    // The conditions live on this mock rather than a second one because httpmock
    // routes a request to the first matching mock, so a duplicate matcher would
    // never be reached.
    let strict = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"type\":\"json_schema\"")
                .body_includes("\"name\":\"extract_structured_data\"")
                .body_includes("\"strict\":true")
                .body_includes("\"required\":[\"foo\",\"bar\"]")
                .body_includes("\"additionalProperties\":false");
            then.status(200)
                .header("content-type", "application/json")
                .body(USABLE);
        })
        .await;
    // The cascade would answer usefully if it were reached. The point is that it
    // is not: constrained decoding came first and worked.
    let tools = tools_mock(&server, USABLE).await;

    let result = adapter(&server, StructuredOutputMode::JsonSchema)
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await;

    assert_eq!(result.unwrap(), json!({"foo": "bar"}));
    assert_eq!(
        strict.calls_async().await,
        1,
        "the strict rewrite reached the wire and answered"
    );
    assert_eq!(
        tools.calls_async().await,
        0,
        "the cascade is not reached when mode 0 answers"
    );
}

#[tokio::test]
async fn auto_sends_a_constrained_request_first() {
    let server = MockServer::start_async().await;
    let strict = strict_mock(&server, 200, USABLE).await;
    let non_strict = non_strict_mock(&server, 200, USABLE).await;
    let tools = tools_mock(&server, USABLE).await;

    let result = adapter(&server, StructuredOutputMode::Auto)
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await;

    assert!(result.is_ok(), "auto answers: {result:?}");
    assert_eq!(
        strict.calls_async().await,
        1,
        "auto starts with strict json_schema"
    );
    assert_eq!(
        non_strict.calls_async().await,
        0,
        "strict answered, no demotion"
    );
    assert_eq!(tools.calls_async().await, 0, "the cascade is not reached");
}

#[tokio::test]
async fn the_schema_title_names_the_request_in_every_mode() {
    let server = MockServer::start_async().await;
    let mut titled = schema();
    titled["title"] = json!("Person");
    // Both constrained rungs carry the title and are refused, so the cascade runs.
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes("\"name\":\"Person\"");
            then.status(501).body("{}");
        })
        .await;
    let tools = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"tools\"")
                .body_includes("\"function\":{\"name\":\"Person\"}");
            then.status(200)
                .header("content-type", "application/json")
                .body(USABLE);
        })
        .await;

    let result = adapter(&server, StructuredOutputMode::Auto)
        .create_structured_output_raw("input text", "system prompt", &titled, None)
        .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        constrained.calls_async().await,
        2,
        "strict, then non-strict"
    );
    assert_eq!(
        tools.calls_async().await,
        1,
        "the tool and its forced choice"
    );
}

#[tokio::test]
async fn demotes_on_bad_request() {
    // A gateway that understands `response_format: json_schema` but rejects the
    // `strict` keyword — an older Azure api-version, some vLLM builds. One step
    // down the ladder is enough, and the cascade is never reached.
    //
    // This is also the test that pins the 400 → `InvalidResponse("Bad request:
    // …")` spelling the demotion recognises: reword that mapping without
    // updating `is_request_shape_rejection` and this goes red.
    let server = MockServer::start_async().await;
    let strict = strict_mock(
        &server,
        400,
        r#"{"error":{"message":"unknown parameter: strict"}}"#,
    )
    .await;
    let non_strict = non_strict_mock(&server, 200, USABLE).await;
    let tools = tools_mock(&server, USABLE).await;

    let result = adapter(&server, StructuredOutputMode::JsonSchema)
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await;

    assert_eq!(result.unwrap(), json!({"foo": "bar"}));
    assert_eq!(
        strict.calls_async().await,
        1,
        "the strict form is tried exactly once"
    );
    assert_eq!(
        non_strict.calls_async().await,
        1,
        "and demoted to the non-strict form"
    );
    assert_eq!(
        tools.calls_async().await,
        0,
        "which answered, so the cascade is not reached"
    );
}

#[tokio::test]
async fn demotes_on_not_implemented_and_falls_through_to_the_cascade() {
    // Baseten's `gpt-oss-120b`: HTTP 501 to any constrained request, whether or
    // not `strict` is set. Both rungs are spent, then the ordinary cascade runs
    // and answers.
    //
    // The 501 must be terminal in the transport layer for this to pass at all —
    // retried, it would arrive as `MaxRetriesExceeded`, which the cascade treats
    // as fatal, and the call would fail instead of falling back.
    let server = MockServer::start_async().await;
    let strict = strict_mock(&server, 501, r#"{"error":"Error making prediction"}"#).await;
    let non_strict = non_strict_mock(&server, 501, r#"{"error":"Error making prediction"}"#).await;
    let tools = tools_mock(&server, USABLE).await;

    let result = adapter(&server, StructuredOutputMode::JsonSchema)
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await;

    assert_eq!(
        result.unwrap(),
        json!({"foo": "bar"}),
        "a refusing endpoint still gets an answer — the mode is a preference, not a pin",
    );
    assert_eq!(strict.calls_async().await, 1);
    assert_eq!(non_strict.calls_async().await, 1);
    assert_eq!(tools.calls_async().await, 1, "the cascade took over");
}

#[tokio::test]
async fn an_unusable_answer_leaves_the_mode_at_once() {
    // A refusal (like an empty, unparseable or invalid answer) is not
    // re-asked in constrained-decoding mode even with retries to spare: the
    // cascade takes over after one request. Needs `structured_output_retries`
    // above 1, or the mode would fall through after one attempt anyway.
    let server = MockServer::start_async().await;
    let refused = r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
        "choices":[{"index":0,"message":{"role":"assistant","content":null,
            "refusal":"I will not do that."},
          "finish_reason":"stop"}]}"#;
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(refused);
        })
        .await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = OpenAIAdapter::new("gpt-4o-mini", "test-key", Some(server.base_url()))
        .unwrap()
        .with_network_retries(0)
        .with_structured_output_retries(2)
        .with_structured_output_mode(StructuredOutputMode::JsonSchema);

    let result = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await;

    assert_eq!(result.unwrap(), json!({"foo": "bar"}));
    assert_eq!(constrained.calls_async().await, 1, "no constrained re-ask");
    assert_eq!(tools.calls_async().await, 1, "the cascade answered");
}

#[tokio::test]
async fn auto_leaves_the_mode_at_once_on_an_empty_answer() {
    assert_one_constrained_request_then_the_cascade(r#""""#).await;
}

#[tokio::test]
async fn auto_leaves_the_mode_at_once_on_an_answer_that_is_not_json() {
    assert_one_constrained_request_then_the_cascade(r#""Sure, here it is.""#).await;
}

#[tokio::test]
async fn auto_leaves_the_mode_at_once_on_an_answer_that_fails_validation() {
    // Valid JSON without the required `foo`.
    assert_one_constrained_request_then_the_cascade(r#""{\"bar\":\"x\"}""#).await;
}

/// Answers the constrained request with `content` (a JSON string literal) and
/// asserts that `auto`, with retries to spare, sends it once and then lets the
/// cascade answer.
async fn assert_one_constrained_request_then_the_cascade(content: &str) {
    let server = MockServer::start_async().await;
    let unusable = format!(
        r#"{{"id":"x","object":"chat.completion","created":1,"model":"m",
            "choices":[{{"index":0,"message":{{"role":"assistant","content":{content}}},
              "finish_reason":"stop"}}]}}"#
    );
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(&unusable);
        })
        .await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = OpenAIAdapter::new("gpt-4o-mini", "test-key", Some(server.base_url()))
        .unwrap()
        .with_network_retries(0)
        .with_structured_output_retries(3);

    let answer: Foo = llm
        .create_structured_output("input text", "system prompt", None)
        .await
        .unwrap();

    assert_eq!(answer.foo, "bar");
    assert_eq!(constrained.calls_async().await, 1, "no constrained re-ask");
    assert_eq!(tools.calls_async().await, 1, "the cascade answered");
}

#[tokio::test]
async fn remembers_the_demotion_per_schema() {
    let server = MockServer::start_async().await;
    let strict = strict_mock(&server, 501, "{}").await;
    let non_strict = non_strict_mock(&server, 501, "{}").await;
    let tools = tools_mock(&server, USABLE).await;
    // One adapter across all three calls: the memo lives on the endpoint, shared
    // across clones, so it must survive from one call to the next.
    let llm = adapter(&server, StructuredOutputMode::JsonSchema);

    for _ in 0..2 {
        llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
            .await
            .unwrap();
    }

    assert_eq!(
        strict.calls_async().await,
        1,
        "the second call does not re-probe"
    );
    assert_eq!(non_strict.calls_async().await, 1);
    assert_eq!(
        tools.calls_async().await,
        2,
        "both calls were answered by the cascade"
    );

    // A *different* schema is probed on its own account: a refusal can be about
    // one schema's grammar rather than the endpoint, and an endpoint-wide flag
    // would throw away constrained decoding for every schema that works.
    llm.create_structured_output_raw("input text", "system prompt", &other_schema(), None)
        .await
        .unwrap();
    assert_eq!(
        strict.calls_async().await,
        2,
        "a new schema gets its own probe"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_callers_wait_for_one_succeeding_probe() {
    // Cognify extracts chunks concurrently through one shared adapter with one
    // shared schema. Without single-flighting the first probe, every task in the
    // first wave reads "not yet tried" and sends its own probe at once.
    //
    // With it, one task probes and the other five *wait* for its outcome, then
    // send the rung it recorded (cognee-rs#510). They used to take the cascade
    // instead, which fails outright on an endpoint that accepts `json_schema`
    // and nothing else — see the LM Studio test at the bottom of this file.
    //
    // Request counts cannot tell the outcomes apart here, since every task ends
    // up sending one strict request either way, so the test reads the timing
    // the delay sets up: coordinated, the five follow-up requests go out only
    // once the probe has answered (two delays end to end); uncoordinated, all
    // six go out together (one delay); and six tasks that never overlapped at
    // all take six delays. The upper bound only guards against that last,
    // vacuous case, so it is far from the expected value.
    const DELAY: std::time::Duration = std::time::Duration::from_millis(500);
    let server = MockServer::start_async().await;
    let strict = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes("\"strict\":true");
            then.status(200)
                .header("content-type", "application/json")
                .delay(DELAY)
                .body(USABLE);
        })
        .await;
    let non_strict = non_strict_mock(&server, 200, USABLE).await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = std::sync::Arc::new(adapter(&server, StructuredOutputMode::JsonSchema));

    let started = std::time::Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let llm = std::sync::Arc::clone(&llm);
        tasks.push(tokio::spawn(async move {
            llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
                .await
        }));
    }
    for task in tasks {
        assert_eq!(
            task.await.unwrap().unwrap(),
            json!({"foo": "bar"}),
            "every concurrent caller still gets an answer",
        );
    }
    let elapsed = started.elapsed();

    assert_eq!(
        strict.calls_async().await,
        6,
        "the probe and, once it succeeded, every waiting task use constrained decoding",
    );
    assert_eq!(
        non_strict.calls_async().await,
        0,
        "the ladder never advanced"
    );
    assert_eq!(
        tools.calls_async().await,
        0,
        "no task falls back to the cascade while a probe is in flight",
    );
    assert!(
        elapsed >= DELAY * 2,
        "the other tasks sent only after the probe answered; {elapsed:?} means they \
         did not wait for it",
    );
    assert!(
        elapsed < DELAY * 5,
        "{elapsed:?} looks like the tasks ran one after another, so this run did not \
         exercise concurrency at all",
    );

    // Once the probe has landed, the answer is in the memo and a later call
    // sends strict straight away, without coordinating or waiting.
    let later = std::time::Instant::now();
    llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .unwrap();
    assert_eq!(
        strict.calls_async().await,
        7,
        "a later call sends strict directly"
    );
    assert_eq!(
        tools.calls_async().await,
        0,
        "and does not touch the cascade"
    );
    assert!(
        later.elapsed() < DELAY * 2,
        "a settled schema needs no reservation, so nothing to wait behind",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_callers_spare_a_refusing_endpoint_a_burst() {
    // The other half of single-flighting, and the reason it exists: a refusing
    // endpoint takes the probe's two rejections (strict, then non-strict) once,
    // not two per task. The waiting tasks wake to `Unsupported` and go straight
    // to the cascade without sending a constrained request of their own.
    //
    // The delay on the refusals holds the probe on the wire long enough that
    // every other task arrives during it; without coordination each of them
    // would read "not yet tried" and walk its own ladder, six strict and six
    // non-strict requests in all. (Six *serial* calls would also produce one
    // of each — `concurrent_callers_wait_for_one_succeeding_probe` is the test
    // that proves the tasks overlap.)
    let server = MockServer::start_async().await;
    let refusal = |then: httpmock::Then| {
        then.status(501)
            .header("content-type", "application/json")
            .delay(std::time::Duration::from_millis(300))
            .body(r#"{"error":"Error making prediction"}"#);
    };
    let strict = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes("\"strict\":true");
            refusal(then);
        })
        .await;
    let non_strict = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_excludes("\"strict\":true");
            refusal(then);
        })
        .await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = std::sync::Arc::new(adapter(&server, StructuredOutputMode::JsonSchema));

    let mut tasks = Vec::new();
    for _ in 0..6 {
        let llm = std::sync::Arc::clone(&llm);
        tasks.push(tokio::spawn(async move {
            llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
                .await
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().unwrap(), json!({"foo": "bar"}));
    }

    assert_eq!(strict.calls_async().await, 1, "one strict probe in total");
    assert_eq!(
        non_strict.calls_async().await,
        1,
        "one non-strict probe in total"
    );
    assert_eq!(
        tools.calls_async().await,
        6,
        "every task is answered by the cascade"
    );
}

#[tokio::test]
async fn a_refusal_is_not_an_empty_answer_and_does_not_demote() {
    // Structured outputs answer a declined request with `refusal` and a null
    // `content`. Two things must hold: the response still deserializes (the
    // field has to exist on the message struct, or serde sees only a null
    // content), and a refusal is about the *prompt*, not the request shape — so
    // the ladder must not move, and the next call still asks for strict.
    let server = MockServer::start_async().await;
    let refused = r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
        "choices":[{"index":0,"message":{"role":"assistant","content":null,
            "refusal":"I can't help with that."},
          "finish_reason":"stop"}]}"#;
    let strict = strict_mock(&server, 200, refused).await;
    let non_strict = non_strict_mock(&server, 200, USABLE).await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = adapter(&server, StructuredOutputMode::JsonSchema);

    let result = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await;

    assert_eq!(
        result.unwrap(),
        json!({"foo": "bar"}),
        "the cascade still answers after the refusal exhausts mode 0",
    );
    assert_eq!(strict.calls_async().await, 1);
    assert_eq!(
        non_strict.calls_async().await,
        0,
        "a refusal is not evidence about the request shape",
    );
    assert_eq!(tools.calls_async().await, 1);

    llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .unwrap();
    assert_eq!(
        strict.calls_async().await,
        2,
        "a refusal never demotes: it arrives as a 2xx, which records the shape as \
         accepted, so the next call asks for strict directly",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_settled_schema_that_starts_being_refused_coordinates_its_second_rung() {
    // The endpoint changing under a *discovered* schema — an Azure api-version
    // rollover, a gateway upgrade. The reservation is not taken in a settled
    // state (that is what lets the steady state run at full concurrency), so
    // every in-flight caller sends the rung that has just started failing.
    //
    // That first burst is irreducible: nothing can know the endpoint changed
    // until a request comes back refused. What the per-rung reservation buys is
    // that the burst is not then *doubled* on the way down the ladder — the
    // demotion moves the level into a discovering state, and from there exactly
    // one caller continues down the ladder while the rest wait for it, then take
    // the cascade once it records `Unsupported`.
    let server = MockServer::start_async().await;
    let accepting = strict_mock(&server, 200, USABLE).await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = std::sync::Arc::new(adapter(&server, StructuredOutputMode::JsonSchema));

    // Settle the schema at `Strict`.
    llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .unwrap();
    assert_eq!(accepting.calls_async().await, 1);

    // Now the endpoint stops accepting that shape.
    accepting.delete_async().await;
    let refusing = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes("\"strict\":true");
            then.status(501)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(300))
                .body("{}");
        })
        .await;
    let non_strict = non_strict_mock(&server, 501, "{}").await;

    let mut tasks = Vec::new();
    for _ in 0..6 {
        let llm = std::sync::Arc::clone(&llm);
        tasks.push(tokio::spawn(async move {
            llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
                .await
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().unwrap(), json!({"foo": "bar"}));
    }

    assert_eq!(
        refusing.calls_async().await,
        6,
        "the first rung's burst is irreducible — the change is only observable by sending",
    );
    assert_eq!(
        non_strict.calls_async().await,
        1,
        "but the demoted rung is coordinated, so the burst is not doubled",
    );
    assert_eq!(
        tools.calls_async().await,
        6,
        "all six are still answered; the settling call never needed the cascade",
    );
}

#[tokio::test]
async fn an_unrelated_bad_request_does_not_demote() {
    // A 400 that says nothing about the request shape — an oversized chunk, a
    // malformed message — must not be remembered as "this endpoint refuses
    // constrained decoding". That call is lost either way, but the memo is
    // monotonic and process-wide, so demoting on it would strip constrained
    // decoding from every *later* extraction in a long-lived server, including
    // the smaller chunks that would have succeeded. A silent quality
    // regression, not a lost call.
    let server = MockServer::start_async().await;
    let strict = strict_mock(
        &server,
        400,
        r#"{"error":{"message":"This model's maximum context length is 8192 tokens","code":"context_length_exceeded"}}"#,
    )
    .await;
    let non_strict = non_strict_mock(&server, 200, USABLE).await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = adapter(&server, StructuredOutputMode::JsonSchema);

    for _ in 0..2 {
        llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
            .await
            .unwrap();
    }

    assert_eq!(
        strict.calls_async().await,
        2,
        "the second call still asks for strict — nothing was learned about the shape",
    );
    assert_eq!(
        non_strict.calls_async().await,
        0,
        "and the ladder never advanced",
    );
    assert_eq!(tools.calls_async().await, 2, "each call used the cascade");
}

#[tokio::test]
async fn a_non_object_root_skips_the_mode_entirely() {
    // `response_format.json_schema` requires an object root, so a bare
    // `{"type": "string"}` — which two HTTP routes ask for — is invalid by
    // construction. Spending both rungs discovering that is pure waste, and
    // there is no endpoint behaviour to remember afterwards.
    let server = MockServer::start_async().await;
    let strict = strict_mock(&server, 200, USABLE).await;
    let non_strict = non_strict_mock(&server, 200, USABLE).await;
    let tools = tools_mock(&server, USABLE).await;

    let result = adapter(&server, StructuredOutputMode::JsonSchema)
        .create_structured_output_raw(
            "input text",
            "system prompt",
            &json!({"type": "string"}),
            None,
        )
        .await;

    assert!(result.is_ok(), "the cascade answers: {result:?}");
    assert_eq!(
        strict.calls_async().await + non_strict.calls_async().await,
        0,
        "no constrained request is sent for a schema that cannot carry one",
    );
    assert_eq!(tools.calls_async().await, 1);

    // A root that merely *has* `properties` without declaring `type: "object"`
    // is also skipped. `validate_summary_schema` accepts such a schema, and
    // `properties` alone does not assert the instance is an object — the strict
    // rewrite preserves the omission, so the probe would be refused anyway.
    // Synthesising the missing type instead would narrow a schema its author
    // chose to leave open.
    let result = adapter(&server, StructuredOutputMode::JsonSchema)
        .create_structured_output_raw(
            "input text",
            "system prompt",
            &json!({"properties": {"foo": {"type": "string"}}}),
            None,
        )
        .await;

    assert!(result.is_ok(), "the cascade answers: {result:?}");
    assert_eq!(
        strict.calls_async().await + non_strict.calls_async().await,
        0,
        "an undeclared object root is not an object root",
    );
    assert_eq!(tools.calls_async().await, 2);
}

#[tokio::test]
async fn a_non_shape_error_does_not_demote() {
    // 401 is terminal too, but it says nothing about whether the endpoint can
    // parse a constrained request — it never got that far. Demoting on it would
    // disable constrained decoding for the life of the process over a credential
    // blip, so the call falls through to the cascade with the memo untouched and
    // the next call probes again.
    let server = MockServer::start_async().await;
    let strict = strict_mock(&server, 401, r#"{"error":"invalid api key"}"#).await;
    let non_strict = non_strict_mock(&server, 200, USABLE).await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = adapter(&server, StructuredOutputMode::JsonSchema);

    for _ in 0..2 {
        llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
            .await
            .unwrap();
    }

    assert_eq!(
        strict.calls_async().await,
        2,
        "still the strict form on the second call"
    );
    assert_eq!(
        non_strict.calls_async().await,
        0,
        "the ladder never advanced — a 401 is not evidence about the request shape",
    );
    assert_eq!(
        tools.calls_async().await,
        2,
        "each call fell through to the cascade"
    );
}

/// GitHub #510: an endpoint that accepts `response_format: json_schema` but
/// refuses every cascade shape (LM Studio). Forced `tool_choice` is a 400,
/// `functions` answers 200 with no call, and `json_object` is a 400 naming the
/// only two formats it takes.
///
/// While the first call for a schema holds the probe reservation, a concurrent
/// call for the same schema gets `RungDecision::Deferred` and goes straight to
/// the cascade — which cannot succeed here — so it fails even though the probe
/// itself succeeds. Expected: the deferred call ends up using `json_schema`
/// once the probe shows that it works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_deferred_during_a_successful_probe_does_not_fail_on_a_json_schema_only_endpoint() {
    let server = MockServer::start_async().await;
    // The probe succeeds, but slowly, so the second call is guaranteed to
    // arrive while the reservation is held.
    let strict = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes("\"strict\":true");
            then.status(200)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(300))
                .body(USABLE);
        })
        .await;
    let non_strict = non_strict_mock(&server, 200, USABLE).await;
    // LM Studio's answers to the three cascade shapes, as recorded in #510.
    let tools = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"tools\"")
                .body_excludes("\"json_schema\"");
            then.status(400)
                .header("content-type", "application/json")
                .body(r#"{"error":"Invalid tool_choice type: 'object'"}"#);
        })
        .await;
    let functions = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"functions\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(
                    r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
                        "choices":[{"index":0,"message":{"role":"assistant","content":""},
                        "finish_reason":"stop"}]}"#,
                );
        })
        .await;
    let json_object = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("json_object");
            then.status(400)
                .header("content-type", "application/json")
                .body(r#"{"error":"'response_format.type' must be 'json_schema' or 'text'"}"#);
        })
        .await;

    let llm = std::sync::Arc::new(adapter(&server, StructuredOutputMode::Auto));
    let mut tasks = Vec::new();
    for i in 0..2 {
        let llm = std::sync::Arc::clone(&llm);
        tasks.push(tokio::spawn(async move {
            // Stagger the second call so it is unambiguously the deferred one.
            tokio::time::sleep(std::time::Duration::from_millis(50 * i)).await;
            llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
                .await
        }));
    }
    let mut results = Vec::new();
    for task in tasks {
        results.push(task.await.unwrap());
    }

    let wire = format!(
        "strict={} non_strict={} tools={} functions={} json_object={}",
        strict.calls_async().await,
        non_strict.calls_async().await,
        tools.calls_async().await,
        functions.calls_async().await,
        json_object.calls_async().await,
    );
    eprintln!("#510 wire counts: {wire}");
    for (i, result) in results.iter().enumerate() {
        eprintln!("#510 call {i}: {result:?}");
    }

    assert!(
        results[0].is_ok(),
        "the probing call succeeds: {:?} ({wire})",
        results[0]
    );
    assert!(
        results[1].is_ok(),
        "the call deferred during the probe must not fail on a json_schema-only \
         endpoint: {:?} ({wire})",
        results[1],
    );
    assert_eq!(
        json_object.calls_async().await,
        0,
        "nothing should reach the cascade once the probe has shown json_schema works ({wire})",
    );
}

/// Matches a constrained request carrying the corrective instruction, i.e. a
/// re-ask rather than a first ask.
const CORRECTIVE: &str = "Your previous response";

/// A constrained answer cut off at the output budget.
const TRUNCATED: &str = r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
    "choices":[{"index":0,"message":{"role":"assistant","content":"{\"foo\": \"b"},
      "finish_reason":"length"}],
    "usage":{"prompt_tokens":1,"completion_tokens":100,"total_tokens":101}}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_truncated_probe_releases_its_waiters_before_its_second_generation() {
    // The probe's first answer is a 2xx, so the shape is accepted — but it is
    // truncated, and the owner re-asks with a raised budget. Discovery ended
    // with the first answer, so the waiter must be released then, not after the
    // owner's second generation (which on a local model is minutes).
    //
    // Owner and waiter send different text, so the mocks can answer them
    // differently. The ordering assertion carries the test: released at the
    // first answer, the waiter's own (instant) request finishes long before the
    // owner's slow second generation; released only when the owner leaves the
    // mode, it would finish after it.
    let server = MockServer::start_async().await;
    let _owner_first = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("owner text")
                .body_excludes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(400))
                .body(TRUNCATED);
        })
        .await;
    let _owner_reask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("owner text")
                .body_includes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(600))
                .body(USABLE);
        })
        .await;
    let waiter_mock = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("waiter text")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(USABLE);
        })
        .await;
    let llm = std::sync::Arc::new(
        adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3),
    );
    // No caller budget, so the owner's truncation may raise it.
    let no_cap = || {
        Some(cognee_llm::GenerationOptions {
            max_tokens: None,
            ..Default::default()
        })
    };

    let owner = {
        let llm = std::sync::Arc::clone(&llm);
        tokio::spawn(async move {
            let r = llm
                .create_structured_output_raw("owner text", "system prompt", &schema(), no_cap())
                .await;
            (r, std::time::Instant::now())
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let waiter = {
        let llm = std::sync::Arc::clone(&llm);
        tokio::spawn(async move {
            let r = llm
                .create_structured_output_raw("waiter text", "system prompt", &schema(), no_cap())
                .await;
            (r, std::time::Instant::now())
        })
    };
    let (owner_result, owner_done) = owner.await.unwrap();
    let (waiter_result, waiter_done) = waiter.await.unwrap();
    assert_eq!(owner_result.unwrap(), json!({"foo": "bar"}));
    assert_eq!(waiter_result.unwrap(), json!({"foo": "bar"}));
    assert_eq!(
        waiter_mock.calls_async().await,
        1,
        "the waiter used json_schema"
    );
    assert!(
        waiter_done < owner_done,
        "the waiter must be released by the probe's first (truncated) answer, not \
         wait out the owner's second generation",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_deferral_takes_the_cascade_instead_of_queueing_again() {
    // A probe that ends with nothing recorded — here an unrelated 400, which is
    // no evidence about the shape — hands the reservation to one waiting call.
    // The other waiter must not queue behind that one as well (a wave of calls
    // would become a chain of serial generations); it takes the cascade.
    let server = MockServer::start_async().await;
    let _owner_probe = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("owner text")
                .body_includes("\"json_schema\"");
            then.status(400)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(300))
                .body(r#"{"error":"context_length_exceeded"}"#);
        })
        .await;
    let waiter_probe = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("waiter text")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(300))
                .body(USABLE);
        })
        .await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = std::sync::Arc::new(adapter(&server, StructuredOutputMode::Auto));

    let call = |text: &'static str| {
        let llm = std::sync::Arc::clone(&llm);
        tokio::spawn(async move {
            llm.create_structured_output_raw(text, "system prompt", &schema(), None)
                .await
        })
    };
    let owner = call("owner text");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let waiters = [call("waiter text"), call("waiter text")];
    owner
        .await
        .unwrap()
        .expect("the owner falls back to the cascade");
    for waiter in waiters {
        assert_eq!(waiter.await.unwrap().unwrap(), json!({"foo": "bar"}));
    }
    assert_eq!(
        waiter_probe.calls_async().await,
        1,
        "exactly one waiter inherits the reservation and probes",
    );
    assert_eq!(
        tools.calls_async().await,
        2,
        "the owner and the other waiter (on its second deferral) use the cascade",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiter_gives_up_at_its_own_deadline() {
    // The wait counts against the waiting call's own budget. The owner here has
    // no deadline and a slow probe; the waiter (a clone, so it shares the memo)
    // has a short one, and must fail with a timeout at it rather than wait out
    // the probe — and must not have sent anything.
    let server = MockServer::start_async().await;
    let strict = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(2000))
                .body(USABLE);
        })
        .await;
    let tools = tools_mock(&server, USABLE).await;
    let owner_llm = adapter(&server, StructuredOutputMode::Auto);
    let waiter_llm = owner_llm
        .clone()
        .with_request_deadline(Some(std::time::Duration::from_millis(300)));

    let owner = tokio::spawn(async move {
        owner_llm
            .create_structured_output_raw("input text", "system prompt", &schema(), None)
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let started = std::time::Instant::now();
    let error = waiter_llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect_err("the waiter's budget runs out during the wait");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1500),
        "it gave up at its deadline, not when the probe ended ({:?})",
        started.elapsed(),
    );
    assert!(
        matches!(error, cognee_llm::LlmError::Timeout(_)),
        "a timeout, naming the budget: {error:?}",
    );
    owner.await.unwrap().unwrap();
    assert_eq!(
        strict.calls_async().await,
        1,
        "only the owner's probe was sent"
    );
    assert_eq!(
        tools.calls_async().await,
        0,
        "the waiter sent nothing at all"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unusable_probe_answer_still_releases_every_waiter_onto_json_schema() {
    // The probe's answer is a 2xx the model fumbled (not JSON). The endpoint
    // accepted the shape all the same, so it must be recorded as accepted
    // before the answer is judged: otherwise the probe ends with nothing
    // established, one waiter inherits the reservation, and every other waiter
    // — already past its one wait — takes the cascade. On an endpoint that
    // refuses the cascade (LM Studio) that is the #510 failure all over again.
    let server = MockServer::start_async().await;
    let _probe = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("owner text")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(300))
                .body(NOT_JSON_ANSWER);
        })
        .await;
    let waiters_json_schema = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("waiter text")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .delay(std::time::Duration::from_millis(100))
                .body(USABLE);
        })
        .await;
    let tools = tools_mock(&server, USABLE).await;
    let llm = std::sync::Arc::new(adapter(&server, StructuredOutputMode::Auto));

    let call = |text: &'static str| {
        let llm = std::sync::Arc::clone(&llm);
        tokio::spawn(async move {
            llm.create_structured_output_raw(text, "system prompt", &schema(), None)
                .await
        })
    };
    let owner = call("owner text");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let waiters: Vec<_> = (0..3).map(|_| call("waiter text")).collect();
    owner
        .await
        .unwrap()
        .expect("the owner's fumble falls back to the (working) cascade");
    for waiter in waiters {
        assert_eq!(waiter.await.unwrap().unwrap(), json!({"foo": "bar"}));
    }
    assert_eq!(
        waiters_json_schema.calls_async().await,
        3,
        "every waiter was released onto json_schema by the fumbled-but-accepted probe",
    );
    assert_eq!(
        tools.calls_async().await,
        1,
        "only the owner, whose own answer was unusable, used the cascade",
    );
}

/// A constrained answer that is not JSON — the model fumbled a generation the
/// endpoint accepted.
const NOT_JSON_ANSWER: &str = r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
    "choices":[{"index":0,"message":{"role":"assistant",
        "content":"Sure! Here is the object: {\"foo\": "},
      "finish_reason":"stop"}]}"#;
/// LM Studio's answers to the three cascade shapes (cognee-rs#510): a forced
/// `tool_choice` and `json_object` are 400s, and `functions` is answered in
/// prose with no call.
async fn lm_studio_cascade(
    server: &MockServer,
) -> (httpmock::Mock<'_>, httpmock::Mock<'_>, httpmock::Mock<'_>) {
    let tools = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"tools\"")
                .body_excludes("\"json_schema\"");
            then.status(400)
                .header("content-type", "application/json")
                .body(r#"{"error":"Invalid tool_choice type: 'object'"}"#);
        })
        .await;
    let functions = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"functions\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(
                    r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
                        "choices":[{"index":0,"message":{"role":"assistant",
                        "content":"I cannot call functions."},"finish_reason":"stop"}]}"#,
                );
        })
        .await;
    let json_object = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("json_object");
            then.status(400)
                .header("content-type", "application/json")
                .body(r#"{"error":"'response_format.type' must be 'json_schema' or 'text'"}"#);
        })
        .await;
    (tools, functions, json_object)
}

/// A constrained answer that is not JSON — one fumbled generation.
const NOT_JSON: &str = NOT_JSON_ANSWER;

#[tokio::test]
async fn a_fumbled_answer_is_reasked_when_the_endpoint_refuses_the_cascade() {
    // cognee-rs#510 follow-up. The endpoint accepts json_schema and refuses
    // every cascade shape, and the model fumbles its first answer. The call
    // still tries the cascade first — that is unchanged — and when the
    // endpoint refuses it, comes back to json_schema with the reason the
    // answer was unusable, instead of failing.
    let server = MockServer::start_async().await;
    let first_ask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_excludes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .body(NOT_JSON);
        })
        .await;
    let reask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes(CORRECTIVE)
                .body_includes("not valid JSON")
                .body_includes("\"temperature\":0.0");
            then.status(200)
                .header("content-type", "application/json")
                .body(USABLE);
        })
        .await;
    let (tools, functions, json_object) = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);

    let value = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect("one fumbled generation must not fail the call");
    assert_eq!(value, json!({"foo": "bar"}));

    assert_eq!(
        first_ask.calls_async().await,
        1,
        "one first ask, which fumbled"
    );
    assert_eq!(
        (
            tools.calls_async().await,
            functions.calls_async().await,
            json_object.calls_async().await
        ),
        (1, 1, 1),
        "the cascade still gets the first turn after a fumble",
    );
    assert_eq!(
        reask.calls_async().await,
        1,
        "one corrective re-ask, naming why the first answer was unusable",
    );
}

#[tokio::test]
async fn corrective_reasks_stay_within_the_retry_budget() {
    // A model that never produces a usable answer must not loop: the first ask
    // and the re-asks together spend `structured_output_retries`, and the error
    // says both what went wrong with the answers and that the cascade was
    // refused.
    let server = MockServer::start_async().await;
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(NOT_JSON);
        })
        .await;
    let _cascade = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);

    let error = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect_err("every answer was unusable");
    assert_eq!(
        constrained.calls_async().await,
        3,
        "one first ask plus two re-asks: the retry budget of three, not more",
    );
    let message = error.to_string();
    assert!(message.contains("not valid JSON"), "{message}");
    assert!(
        message.contains("cascade ended in a refused request"),
        "{message}"
    );
}

#[tokio::test]
async fn a_cascade_that_ends_in_a_bad_answer_is_not_followed_by_reasks() {
    // The re-ask follows a cascade whose *final* request the endpoint refused.
    // One that ends in a bad answer has already spent the cascade's own retry
    // budget on the model; more constrained requests would only add to the
    // bill. (A cascade that is accepted part-way and then refused at the end is
    // followed by re-asks — see the mixed-cascade test below.)
    let server = MockServer::start_async().await;
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(NOT_JSON);
        })
        .await;
    let prose = r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
        "choices":[{"index":0,"message":{"role":"assistant","content":"no idea"},
        "finish_reason":"stop"}]}"#;
    let _cascade = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_excludes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(prose);
        })
        .await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);

    llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect_err("nothing usable anywhere");
    assert_eq!(
        constrained.calls_async().await,
        1,
        "the cascade was accepted, so the call does not come back to json_schema",
    );
}

#[tokio::test]
async fn a_budget_of_one_leaves_no_room_for_a_reask() {
    // With `structured_output_retries = 1` the first ask spent the whole
    // budget, so the cascade's error is what the caller sees, as before.
    let server = MockServer::start_async().await;
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(NOT_JSON);
        })
        .await;
    let _cascade = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto);

    let error = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect_err("no budget left to recover");
    assert_eq!(constrained.calls_async().await, 1);
    assert!(
        error
            .to_string()
            .contains("must be 'json_schema' or 'text'"),
        "the cascade's own error surfaces: {error}",
    );
}

/// A tool call whose arguments are not JSON — the `tools` mode accepted the
/// request, and the model answered it badly.
const BAD_TOOL_CALL: &str = r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
    "choices":[{"index":0,"message":{"role":"assistant","content":null,
        "tool_calls":[{"id":"c","type":"function",
          "function":{"name":"x","arguments":"{\"foo\": "}}]},
      "finish_reason":"tool_calls"}]}"#;

/// A constrained answer with `content`, given as a JSON string literal.
fn constrained_answer(content: &str) -> String {
    format!(
        r#"{{"id":"x","object":"chat.completion","created":1,"model":"m",
        "choices":[{{"index":0,"message":{{"role":"assistant","content":{content}}},
        "finish_reason":"stop"}}]}}"#
    )
}

/// First ask answered with `first`, every re-ask (identified by the corrective
/// instruction, which must also contain `reask_mentions`) with `USABLE`.
async fn first_ask_then_reask<'a>(
    server: &'a MockServer,
    first: String,
    reask_mentions: &'static str,
) -> (httpmock::Mock<'a>, httpmock::Mock<'a>) {
    let first_ask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_excludes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .body(first);
        })
        .await;
    let reask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes(CORRECTIVE)
                .body_includes(reask_mentions);
            then.status(200)
                .header("content-type", "application/json")
                .body(USABLE);
        })
        .await;
    (first_ask, reask)
}

#[tokio::test]
async fn a_validation_failure_is_reasked_with_its_reason() {
    // Valid JSON that fails the caller's typed validation (no `foo`): the
    // re-ask names the validation error, and the typed answer comes back.
    let server = MockServer::start_async().await;
    let (first_ask, reask) = first_ask_then_reask(
        &server,
        constrained_answer(r#""{\"bar\":\"x\"}""#),
        // The validator's own message — not just "foo", which the schema in
        // every request already contains.
        "missing field",
    )
    .await;
    let _cascade = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);

    let answer: Foo = llm
        .create_structured_output("input text", "system prompt", None)
        .await
        .expect("the re-ask's answer passes validation");
    assert_eq!(answer.foo, "bar");
    assert_eq!(first_ask.calls_async().await, 1);
    assert_eq!(reask.calls_async().await, 1);
}

#[tokio::test]
async fn an_empty_answer_is_reasked() {
    let server = MockServer::start_async().await;
    let (first_ask, reask) = first_ask_then_reask(
        &server,
        constrained_answer(r#""""#),
        "the response was empty",
    )
    .await;
    let _cascade = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);

    let value = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .unwrap();
    assert_eq!(value, json!({"foo": "bar"}));
    assert_eq!(first_ask.calls_async().await, 1);
    assert_eq!(reask.calls_async().await, 1);
}

#[tokio::test]
async fn a_refusal_during_a_reask_is_final() {
    // Re-asking the same content gets the same refusal, so the first refusal
    // ends the call even with budget left.
    let server = MockServer::start_async().await;
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_excludes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .body(NOT_JSON);
        })
        .await;
    let reask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .body(
                    r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
                    "choices":[{"index":0,"message":{"role":"assistant","content":null,
                    "refusal":"I can't help with that."},"finish_reason":"stop"}]}"#,
                );
        })
        .await;
    let _cascade = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(4);

    let error = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect_err("a refusal is not re-asked");
    assert!(
        error.to_string().contains("refused a corrective"),
        "{error}"
    );
    assert_eq!(constrained.calls_async().await, 1);
    assert_eq!(
        reask.calls_async().await,
        1,
        "no second re-ask after a refusal"
    );
}

#[tokio::test]
async fn the_reask_stays_on_the_rung_the_endpoint_accepted() {
    // Strict is refused (a shape rejection), the non-strict rung is accepted and
    // fumbles, the cascade is refused: the re-ask must be the non-strict
    // request, not a strict one the endpoint has just refused.
    let server = MockServer::start_async().await;
    let strict = strict_mock(&server, 400, r#"{"error":"strict is not supported"}"#).await;
    let non_strict_first = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_excludes("\"strict\":true")
                .body_excludes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .body(NOT_JSON);
        })
        .await;
    let non_strict_reask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_excludes("\"strict\":true")
                .body_includes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .body(USABLE);
        })
        .await;
    let _cascade = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);

    llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect("the non-strict re-ask succeeds");
    assert_eq!(
        strict.calls_async().await,
        1,
        "strict was refused once, never re-sent"
    );
    assert_eq!(non_strict_first.calls_async().await, 1);
    assert_eq!(non_strict_reask.calls_async().await, 1);
}

#[tokio::test]
async fn a_cascade_accepted_part_way_and_refused_at_the_end_is_followed_by_reasks() {
    // Only the cascade's final error is classified: here `tools` is accepted
    // but answered badly, `functions` in prose, and `json_object` is refused.
    // The endpoint has just accepted json_schema, so re-asking it is the right
    // move. (The error wording for this case — "the cascade ended in a refused
    // request", not "the endpoint refused the cascade" — is pinned by
    // `corrective_reasks_stay_within_the_retry_budget`.)
    let server = MockServer::start_async().await;
    let (first_ask, reask) =
        first_ask_then_reask(&server, NOT_JSON.to_string(), "not valid JSON").await;
    let tools = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"tools\"")
                .body_excludes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(BAD_TOOL_CALL);
        })
        .await;
    let (_, _functions, json_object) = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);

    llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect("the re-ask recovers");
    assert!(tools.calls_async().await >= 1, "tools was accepted");
    assert_eq!(
        json_object.calls_async().await,
        1,
        "the cascade ended refused"
    );
    assert_eq!(first_ask.calls_async().await, 1);
    assert_eq!(reask.calls_async().await, 1);
}

#[tokio::test]
async fn a_501_ending_the_cascade_is_not_followed_by_reasks() {
    // On a cascade request a 501 is a failed generation (Baseten answers its
    // served shapes that way mid-generation), not a refused shape, so it is not
    // a reason to come back to json_schema.
    let server = MockServer::start_async().await;
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(NOT_JSON);
        })
        .await;
    let _cascade = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_excludes("\"json_schema\"");
            then.status(501)
                .header("content-type", "application/json")
                .body(r#"{"error":"Error making prediction"}"#);
        })
        .await;
    // The transport retries a cascade 501; drop its time floor so the test
    // does not sit out `LLM_MIN_RETRY_SECONDS`.
    let llm = adapter(&server, StructuredOutputMode::Auto)
        .with_structured_output_retries(3)
        .with_min_retry_elapsed(std::time::Duration::ZERO);

    llm.create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect_err("nothing usable");
    assert_eq!(constrained.calls_async().await, 1, "no re-ask after a 501");
}

#[tokio::test]
async fn a_truncated_reask_raises_the_budget_for_the_next_one() {
    // A corrective re-ask cut off at the output budget is re-asked with a raised
    // budget, as in the main loop — raised on the request the re-asks are built
    // from, so the next one does not truncate at the same budget again.
    //
    // No caller budget is set, so the first ask and the first re-ask carry no
    // token cap at all; only a re-ask built from the *raised* request can match
    // a `…_tokens":` field (`max_tokens` or `max_completion_tokens`).
    let server = MockServer::start_async().await;
    let first_ask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_excludes(CORRECTIVE);
            then.status(200)
                .header("content-type", "application/json")
                .body(NOT_JSON);
        })
        .await;
    let truncated_reask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes(CORRECTIVE)
                .body_excludes("_tokens\":");
            then.status(200)
                .header("content-type", "application/json")
                .body(TRUNCATED);
        })
        .await;
    let raised_reask = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"")
                .body_includes(CORRECTIVE)
                .body_includes("_tokens\":");
            then.status(200)
                .header("content-type", "application/json")
                .body(USABLE);
        })
        .await;
    let _cascade = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);
    let options = Some(cognee_llm::GenerationOptions {
        max_tokens: None,
        ..Default::default()
    });

    let value = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), options)
        .await
        .expect("the re-ask after the truncation succeeds");
    assert_eq!(value, json!({"foo": "bar"}));
    assert_eq!(first_ask.calls_async().await, 1);
    assert_eq!(
        truncated_reask.calls_async().await,
        1,
        "one re-ask was truncated"
    );
    assert_eq!(
        raised_reask.calls_async().await,
        1,
        "the next re-ask carried a raised budget",
    );
}

#[tokio::test]
async fn a_first_ask_refusal_is_not_reasked_after_a_refused_cascade() {
    // "A refusal by the model is never re-asked": on the first ask too, even
    // when the cascade that follows is refused by the endpoint. A refusal is a
    // content decision; re-asking the same content gets the same refusal.
    let server = MockServer::start_async().await;
    let constrained = server
        .mock_async(|when, then| {
            when.method(POST)
                .path("/chat/completions")
                .body_includes("\"json_schema\"");
            then.status(200)
                .header("content-type", "application/json")
                .body(
                    r#"{"id":"x","object":"chat.completion","created":1,"model":"m",
                    "choices":[{"index":0,"message":{"role":"assistant","content":null,
                    "refusal":"I can't help with that."},"finish_reason":"stop"}]}"#,
                );
        })
        .await;
    let _cascade = lm_studio_cascade(&server).await;
    let llm = adapter(&server, StructuredOutputMode::Auto).with_structured_output_retries(3);

    let error = llm
        .create_structured_output_raw("input text", "system prompt", &schema(), None)
        .await
        .expect_err("the cascade is refused and the refusal is not re-asked");
    assert_eq!(
        constrained.calls_async().await,
        1,
        "only the first ask; no corrective re-ask after a refusal",
    );
    assert!(
        error
            .to_string()
            .contains("must be 'json_schema' or 'text'"),
        "the cascade's own error surfaces: {error}",
    );
}
