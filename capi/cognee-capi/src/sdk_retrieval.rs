//! Phase 5 — retrieval ops: `search`, `recall`.
//!
//! The core async logic lives in
//! [`cognee_bindings_common::ops::retrieval`]; this module only contains the
//! C-exported entry points that parse C strings and dispatch to the shared
//! operations via [`spawn_sdk_op`].
//!
//! ## Input marshalling
//!
//! `SearchType` is parsed from its SCREAMING_SNAKE_CASE serde wire name via
//! `serde_json::from_value(Value::String(s))` — the same path the HTTP server
//! uses, guaranteed to stay in sync with the `#[serde(rename_all =
//! "SCREAMING_SNAKE_CASE")]` attribute on `SearchType`.
//!
//! `opts_json` fields are camelCase (D3), mirroring the TS wire shapes.
//!
//! ## Result marshalling
//!
//! `SearchResponse` IS `Serialize` — pass through `serde_json::to_string`
//! directly (no extra helpers needed).
//!
//! `RecallResult` does NOT derive `Serialize` (derives only `Debug, Clone`) —
//! hand-build JSON with camelCase keys: `items`, `searchTypeUsed`, `autoRouted`,
//! `searchResponse`, `normalizedResults`.

use std::ffi::c_char;
use std::sync::Arc;

use cognee_bindings_common::SdkError;
use cognee_bindings_common::ops::retrieval;

use crate::sdk::{CgSdk, CgSdkResultCallback, SendUserData, spawn_sdk_op};
use crate::sdk_ops::parse_c_str_or_fire;

// ---------------------------------------------------------------------------
// C-exported functions.
// ---------------------------------------------------------------------------

/// Search the knowledge graph.
///
/// `query` is the search query string (required, non-null).
/// `opts_json` may be `NULL` or a JSON object with optional fields:
///   "searchType"             — SCREAMING_SNAKE_CASE string (default HYBRID_COMPLETION)
///   "datasets"               — string array of dataset names
///   "datasetIds"             — UUID string array
///   "topK"                   — integer
///   "systemPrompt"           — string
///   "sessionId"              — string
///   "nodeType"               — string
///   "nodeName"               — string array
///   "nodeNameFilterOperator" — "OR" (default) or "AND"
///   "onlyContext"            — boolean; skip the LLM and return what it would
///                              have received ("user_prompt"/"system_prompt"),
///                              or the bare context for non-completion types
///   "useCombinedContext"     — boolean
///   "verbose"                — boolean
///   "autoFeedbackDetection"  — boolean
///   "neighborhoodDepth"      — positive integer; graph searches rank the
///                              triplets this many hops around the nearest hits
///   "neighborhoodSeedTopK"   — positive integer; at most this many hits to
///                              expand from, nearest first (default: all)
///   "includeReferences"      — boolean (default false); completion searches
///                              attach structured `evidence` references to the
///                              response, and RAG text answers gain an
///                              "Evidence:" block
///   "llmConfig"              — object of `llm.*` settings keyed by their
///                              Python names ("llm_model", "llm_api_key", …):
///                              the search runs with this LLM. It replaces the
///                              whole configured section for the call (a
///                              setting left out takes the value the
///                              environment gave it, else its default; never
///                              one set in code)
///   "embeddingConfig"        — object of `embedding.*` settings, likewise;
///                              dimensions other than the configured model's
///                              → CG_ERR_SDK_VALIDATION
///   "codeQuery"              — with "searchType": "CODE" only: the code-graph
///                              operation and its snake_case arguments
///                              (Python's `code_query`); a refused operation
///                              or argument → CG_ERR_SDK_VALIDATION naming its
///                              error_code
///
/// `userId` from opts is ignored; `user_id` in `SearchRequest` is always set
/// from the handle's `owner_id` so dataset-name resolution works correctly.
///
/// Async (D4, R1): the callback fires on a tokio worker thread, never
/// synchronously from this call.
///
/// On success `result_json` is a `SearchResponse` JSON value (an array of
/// search result objects).
///
/// # Safety
/// `sdk` must be a valid `CgSdk*` or NULL.  `query` must be a valid
/// null-terminated UTF-8 string.  `opts_json` may be NULL.
/// `user_data` is forwarded to `callback` as-is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cg_sdk_search(
    sdk: *const CgSdk,
    query: *const c_char,
    opts_json: *const c_char,
    callback: CgSdkResultCallback,
    user_data: *mut std::ffi::c_void,
) {
    if sdk.is_null() {
        crate::error::set_last_error("null pointer: sdk");
        return;
    }
    let state = Arc::clone(unsafe { &(*sdk).state });
    let ud_raw = user_data as usize;

    let query_str = match parse_c_str_or_fire(query, "query", callback, ud_raw) {
        Some(s) => s,
        None => return,
    };
    let opts_str: Option<String> = if opts_json.is_null() {
        None
    } else {
        match parse_c_str_or_fire(opts_json, "opts_json", callback, ud_raw) {
            Some(s) => Some(s),
            None => return,
        }
    };

    let ud = SendUserData(user_data);
    spawn_sdk_op(callback, ud, async move {
        let opts_val: serde_json::Value = match opts_str {
            Some(ref s) => serde_json::from_str(s)
                .map_err(|e| SdkError::Validation(format!("opts_json parse error: {e}")))?,
            None => serde_json::Value::Null,
        };
        retrieval::search(&state, &query_str, &opts_val).await
    });
}

/// Recall from memory using the unified recall pipeline.
///
/// `query` is the recall query string (required, non-null).
/// `opts_json` may be `NULL` or a JSON object with optional fields:
///   "searchType"  — SCREAMING_SNAKE_CASE string for forced search type
///   "datasets"    — string array of dataset names to restrict recall
///   "topK"        — integer (default 10)
///   "autoRoute"   — boolean (default false)
///   "sessionId"   — string
///   "scope"       — string or string array:
///                   "auto" | "graph" | "session" | "session_first" |
///                   "session_context" | "trace" | "code" | "all"
///                   ("graph_context" is a deprecated alias of "graph";
///                   "code" is never implied by "auto" or "all"; "tools" is
///                   accepted but fails validation as not supported yet)
///                   (absent/null → "auto" default applied by recall(); an
///                   empty array runs no source and returns no items)
///   "neighborhoodDepth", "neighborhoodSeedTopK", "includeReferences" — as for
///                   `cg_sdk_search` (references land in each normalized
///                   result's `metadata.evidence`)
///   "contextProfile" — the profile the "session_context" scope renders:
///                   "qa" (default) or "agent"
///   "recordContextUsage" — bool (default false); stamp the guidance the
///                   "session_context" scope returns as used and archive the
///                   unused agent guidance it hides (own session only)
///   "toolsTrigger" — "always" (default) or "on_empty"; validated on every
///                   call, no effect until the "tools" scope exists
///   "nodeType", "nodeName", "nodeNameFilterOperator", "verbose" — as for
///                   `cg_sdk_search`; they apply to the graph source. A graph
///                   "nodeType" is honoured by the GRAPH_COMPLETION family and
///                   HYBRID_COMPLETION; CHUNKS and RAG_COMPLETION apply
///                   node-set names only
///   "llmConfig", "embeddingConfig" — as for `cg_sdk_search`; the whole recall
///                   runs with them, routing included
///   "codeQuery"   — object: the operation the "code" scope runs (Python's
///                   `code_query`); only valid when "scope" includes "code".
///                   Its facts are items with "source": "code"
///
/// Async (D4, R1): the callback fires on a tokio worker thread.
///
/// On success `result_json` is a JSON object with keys:
///   "items"          — array of recall items
///   "searchTypeUsed" — null or SCREAMING_SNAKE_CASE string
///   "autoRouted"     — boolean
///   "searchResponse" — null or SearchResponse value
///   "normalizedResults" — array of typed entries, one per graph or code item
///
/// # Safety
/// `sdk` must be a valid `CgSdk*` or NULL.  `query` must be a valid
/// null-terminated UTF-8 string.  `opts_json` may be NULL.
/// `user_data` is forwarded to `callback` as-is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cg_sdk_recall(
    sdk: *const CgSdk,
    query: *const c_char,
    opts_json: *const c_char,
    callback: CgSdkResultCallback,
    user_data: *mut std::ffi::c_void,
) {
    if sdk.is_null() {
        crate::error::set_last_error("null pointer: sdk");
        return;
    }
    let state = Arc::clone(unsafe { &(*sdk).state });
    let ud_raw = user_data as usize;

    let query_str = match parse_c_str_or_fire(query, "query", callback, ud_raw) {
        Some(s) => s,
        None => return,
    };
    let opts_str: Option<String> = if opts_json.is_null() {
        None
    } else {
        match parse_c_str_or_fire(opts_json, "opts_json", callback, ud_raw) {
            Some(s) => Some(s),
            None => return,
        }
    };

    let ud = SendUserData(user_data);
    spawn_sdk_op(callback, ud, async move {
        let opts_val: serde_json::Value = match opts_str {
            Some(ref s) => serde_json::from_str(s)
                .map_err(|e| SdkError::Validation(format!("opts_json parse error: {e}")))?,
            None => serde_json::Value::Null,
        };
        retrieval::recall(&state, &query_str, &opts_val).await
    });
}
