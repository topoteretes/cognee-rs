/*
 * cognee_sdk.h — C API for the cognee SDK tier.
 *
 * This header exposes the user-facing SDK surface: handle lifecycle,
 * async callback plumbing, and the sync-bridge waiter.  The low-level
 * pipeline engine API lives in cognee.h (do not mix the two tiers).
 *
 * Include this header AFTER cognee.h, or include only this one — it
 * pulls in cognee.h automatically:
 *
 *   #include "cognee_sdk.h"   // also brings in CgErrorCode, cg_string_destroy
 *
 * ## Tier rule (R2)
 *
 * `cg_sdk_*` functions return only:
 *   - CG_OK (0)
 *   - CG_ERR_NULL_POINTER (1)
 *   - CG_ERR_RUNTIME (3)
 *   - CG_ERR_UTF8 (10)
 *   - SDK-tier codes 11–18 (delivered via the callback's `code` param)
 *
 * Engine codes 2 and 4–9 never appear in SDK-tier results.
 *
 * ## Deferred-callback rule (R1)
 *
 * The callback passed to `cg_sdk_warm` / `cg_sdk_owner_id` (and future
 * `cg_sdk_*` ops) is **always** invoked asynchronously — never from inside
 * the initiating `cg_sdk_*` call itself.  This matches the libuv / gRPC /
 * ORT convention and avoids re-entrancy surprises in event loops.
 *
 * ## JSON contract (D3, D9)
 *
 * Every `result_json` pointer in a callback is a valid UTF-8 JSON document:
 *   - void ops:   `"null"`
 *   - UUID:       `"\"<uuid-string>\""`  (quoted JSON string)
 *   - bool ops:   `"true"` or `"false"`
 *   - objects:    `{"camelCaseKey": ...}`
 *   - arrays:     `[...]`
 *
 * Keys are camelCase, byte-identical to the TypeScript SDK wire shapes
 * (js/src/types.ts).  The pointer is valid only inside the callback; copy
 * if you need it afterwards.  Free result strings from `cg_sdk_waiter_wait`
 * with `cg_string_destroy`.
 *
 * ## Ordering footgun (R7)
 *
 * `cg_sdk_new` initialises the global tokio runtime idempotently if it has
 * not yet been started.  If you need a custom worker-thread count, call
 * `cg_init_with_threads(n)` **before** the first `cg_sdk_new` — the
 * OnceLock is already occupied after the first init, so later calls to
 * `cg_init_with_threads` are silently no-ops.
 *
 * ## Cancellation (R4)
 *
 * SDK-op cancellation is an explicit v1 non-goal (TS parity).  A reserved
 * extension shape (optional `CgCancellationToken*` as a trailing parameter)
 * is planned for a future version.
 *
 * ## Thread safety
 *
 * `CgSdk` is thread-safe (it wraps Arc<HandleState> which is Send+Sync).
 * Concurrent calls to `cg_sdk_warm`, `cg_sdk_owner_id`, etc. on the same
 * handle are safe.  `CgSdkWaiter` is single-use and must not be shared
 * across threads (create one per op).
 */
#ifndef COGNEE_SDK_H
#define COGNEE_SDK_H

#include "cognee.h"  /* CgErrorCode, cg_string_destroy */

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ── API version ──────────────────────────────────────────────────────────── */

/**
 * Major API version.  Incremented on breaking changes to the SDK C ABI.
 * Phase 1 = 1.
 */
#define CG_API_VERSION_MAJOR 1

/**
 * Minor API version.  Incremented each phase that adds new SDK symbols.
 * Phase 1b = 1 (first SDK symbols); Phase 3 = 2 (config surface);
 * Phase 4 = 3 (add / cognify / add_and_cognify);
 * Phase 5 = 4 (search / recall);
 * Phase 6 = 5 (memory / data / datasets / admin ops);
 * Phase 7 = 6 (visualize / serve / disconnect / cg_json_string_decode).
 */
#define CG_API_VERSION_MINOR 6

/**
 * Return the packed API version as (major << 16) | minor.
 *
 * Use this at runtime to verify that the loaded shared library matches
 * the header you compiled against:
 *
 *   assert(cg_api_version() == ((CG_API_VERSION_MAJOR << 16) | CG_API_VERSION_MINOR));
 */
uint32_t cg_api_version(void);

/* ── SDK error codes (values 11–18, SDK tier only) ────────────────────────── */
/*
 * These values extend the CgErrorCode enum defined in cognee.h.
 * They appear here as preprocessor constants so C89/C90 consumers can use
 * them without relying on the enum extension.
 *
 * See the tier rule (R2) at the top of this header.
 */
#define CG_ERR_COMPONENT            11
#define CG_ERR_SERVICE_BUILD        12
#define CG_ERR_USER_BOOTSTRAP       13
#define CG_ERR_SDK_VALIDATION       14
#define CG_ERR_UNSUPPORTED          15
#define CG_ERR_FEATURE_NOT_BUILT    16
#define CG_ERR_UNKNOWN_CONFIG_KEY   17
#define CG_ERR_CONFIG_TYPE_MISMATCH 18

/* Mapping to TypeScript SdkError kind strings (js/src/types.ts):
 *   CG_ERR_COMPONENT            ↔ "COMPONENT_ERROR", and "STORE_IN_USE"
 *                                 (an embedded graph/vector store is already
 *                                 open in this process; the message names it)
 *   CG_ERR_SERVICE_BUILD        ↔ "SERVICE_BUILD_ERROR"
 *   CG_ERR_USER_BOOTSTRAP       ↔ "USER_BOOTSTRAP_ERROR"
 *   (CG_ERR_RUNTIME = 3)        ↔ "RUNTIME_ERROR", and "IMPROVE_ABORTED"
 *                                 (the message then ends with
 *                                 "improve_result: <partial result JSON>")
 *   CG_ERR_SDK_VALIDATION       ↔ "VALIDATION_ERROR"
 *   CG_ERR_UNSUPPORTED          ↔ "UNSUPPORTED"
 *   CG_ERR_FEATURE_NOT_BUILT    ↔ "FEATURE_NOT_BUILT"
 *   CG_ERR_UNKNOWN_CONFIG_KEY   ↔ (Phase 3)
 *   CG_ERR_CONFIG_TYPE_MISMATCH ↔ (Phase 3)
 */

/* ── CgSdkResultCallback ──────────────────────────────────────────────────── */

/**
 * Callback invoked exactly once when an async SDK operation completes.
 *
 * @param code          CG_OK on success; an SDK error code (11–18) or one of
 *                      CG_ERR_NULL_POINTER / CG_ERR_RUNTIME / CG_ERR_UTF8
 *                      on failure.
 * @param result_json   On success: a valid JSON document (see JSON contract
 *                      in the file header); NULL on error.
 *                      **Valid only inside the callback** — copy if needed.
 * @param error_message Human-readable error description on failure; NULL on
 *                      success.  **Valid only inside the callback**.
 * @param user_data     The pointer passed to the initiating cg_sdk_* call.
 *
 * The callback fires on a tokio worker thread (R1).  If the calling context
 * requires thread affinity, marshal back yourself.  Do NOT call
 * cg_sdk_waiter_wait from inside a callback — it will deadlock the worker.
 */
typedef void (*CgSdkResultCallback)(
    CgErrorCode     code,
    const char*     result_json,
    const char*     error_message,
    void*           user_data
);

/* ── CgSdkWaiter ─────────────────────────────────────────────────────────── */

/** Opaque single-use sync bridge for async SDK ops. */
typedef struct CgSdkWaiter CgSdkWaiter;

/**
 * Create a new single-use waiter.
 *
 * Usage pattern:
 *
 *   CgSdkWaiter* w = cg_sdk_waiter_new();
 *   cg_sdk_warm(sdk, cg_sdk_waiter_callback, w);
 *   char* result = NULL;
 *   CgErrorCode code = cg_sdk_waiter_wait(w, &result);
 *   // use result ...
 *   cg_string_destroy(result);
 *   cg_sdk_waiter_destroy(w);
 *
 * @return Heap-allocated waiter, or NULL on allocation failure (OOM).
 */
CgSdkWaiter* cg_sdk_waiter_new(void);

/**
 * Pre-built callback for the waiter pattern.
 *
 * Pass this as the `callback` argument and the `CgSdkWaiter*` as `user_data`
 * to any `cg_sdk_*` async op.  The callback stores the result and signals
 * `cg_sdk_waiter_wait` to unblock.
 *
 * @param code          Result code from the completed op.
 * @param result_json   JSON result (valid only inside callback; copied).
 * @param error_message Error message (copied; on a non-OK code
 *                      `cg_sdk_waiter_wait` stores it in the waiting thread's
 *                      last-error slot, readable via `cg_last_error_message`).
 * @param user_data     Must be a valid `CgSdkWaiter*`.
 */
void cg_sdk_waiter_callback(
    CgErrorCode     code,
    const char*     result_json,
    const char*     error_message,
    void*           user_data
);

/**
 * Block until the associated async op completes.
 *
 * On success (CG_OK), `*out_result_json` is set to a heap-allocated copy of
 * the JSON result string; the caller must free it with `cg_string_destroy`.
 * On error, `*out_result_json` is set to NULL.
 *
 * @param waiter         A waiter created by `cg_sdk_waiter_new`.  Must not
 *                       have been consumed by a previous `wait` call.
 * @param out_result_json  Output parameter; may be NULL if you don't need the
 *                       result string.
 * @return CG_OK on success; CG_ERR_SDK_VALIDATION if the waiter was already
 *         consumed (single-use, R6); CG_ERR_RUNTIME if called from a tokio
 *         worker thread (would deadlock); CG_ERR_NULL_POINTER if `waiter`
 *         is NULL.
 *
 * **Do not call this from inside a CgSdkResultCallback** — it will deadlock.
 */
CgErrorCode cg_sdk_waiter_wait(CgSdkWaiter* waiter, char** out_result_json);

/**
 * Destroy a waiter.  No-op if `waiter` is NULL.
 *
 * Safe to call as soon as `cg_sdk_waiter_wait` has returned on this waiter,
 * even if `cg_sdk_waiter_callback` is still running on the SDK's worker
 * thread: the callback keeps the state it touches alive on its own.
 *
 * Must not be called while `cg_sdk_waiter_wait` is blocking on the same
 * waiter from another thread, and must not be called before the callback
 * has fired: once a waiter has been passed as `user_data` to an async op,
 * destroy it only after `cg_sdk_waiter_wait` on it has returned. Destroying
 * it earlier leaves the callback with a dangling pointer.
 */
void cg_sdk_waiter_destroy(CgSdkWaiter* waiter);

/* NOTE: cg_sdk_waiter_wait_timeout (timed blocking wait) is an explicit
 * non-goal for v1.  Use cg_sdk_waiter_wait (unbounded) for now; a
 * timeout variant may be added in a future phase without breaking the
 * existing ABI.
 */

/* ── CgSdk handle ─────────────────────────────────────────────────────────── */

/** Opaque SDK handle.  Cheap to share via cg_sdk_clone (Arc inside). */
typedef struct CgSdk CgSdk;

/**
 * Create a new SDK handle.
 *
 * `settings_json` may be NULL (use environment defaults) or a JSON object
 * whose string/numeric keys override the env-loaded settings.  The 3-way
 * overlay (defaults < env < json) is applied synchronously, with no I/O.
 * Network / disk access happens on `cg_sdk_warm`.
 *
 * Example with a JSON override (keys are snake_case Settings field names):
 *
 *   CgSdk* sdk = cg_sdk_new(
 *       "{\"llm_api_key\":\"sk-…\",\"embedding_provider\":\"mock\"}"
 *   );
 *
 * **Ordering footgun (R7)**: if you need a custom worker-thread count, call
 * `cg_init_with_threads(n)` before this function — see the file header.
 *
 * @param settings_json  NULL or a UTF-8 JSON object string.
 * @return Heap-allocated `CgSdk*` on success; NULL on failure (call
 *         `cg_last_error_message()` for the reason).
 */
CgSdk* cg_sdk_new(const char* settings_json);

/**
 * Warm the SDK handle: build and cache the service bundle (DB connections,
 * user bootstrap, embedding/LLM engine init).
 *
 * Async (D4, R1): the callback fires on a tokio worker thread, never from
 * inside this call.  On success `result_json` is `"null"` (D9).
 *
 * In-flight ops keep their own reference to the handle state, so callbacks
 * may fire after `cg_sdk_destroy`.
 *
 * @param sdk       A valid CgSdk*.  NULL → no-op (null-check returns early).
 * @param callback  Called exactly once with the result.
 * @param user_data Forwarded to `callback` unchanged.
 */
void cg_sdk_warm(const CgSdk* sdk, CgSdkResultCallback callback, void* user_data);

/**
 * Return the owner UUID as a quoted JSON string (e.g. `"\"abc…\""`, D9).
 *
 * Warms the handle lazily if services have not yet been built.
 *
 * Async (D4, R1): callback fires on a tokio worker thread.
 *
 * @param sdk       A valid CgSdk*.
 * @param callback  Called exactly once with the quoted UUID or an error.
 * @param user_data Forwarded to `callback` unchanged.
 */
void cg_sdk_owner_id(const CgSdk* sdk, CgSdkResultCallback callback, void* user_data);

/**
 * Arc-clone the handle.  Cheap (one atomic increment).
 *
 * The caller must eventually destroy the returned pointer with
 * `cg_sdk_destroy`.
 *
 * @param sdk  A valid CgSdk*.  NULL → returns NULL.
 * @return     New heap-allocated CgSdk* sharing the same inner state.
 */
CgSdk* cg_sdk_clone(const CgSdk* sdk);

/**
 * Close the handle: release the resources it opened and mark it closed.
 *
 * Releases the relational connection pool and, with it, a SQLite database's
 * `-wal`/`-shm` sidecar files.  Dropping the handle is not enough on its own:
 * sqlx's pool destructor lets its connections tear down concurrently, and
 * SQLite only unlinks the sidecars when the *last* connection closes, so
 * relying on the drop is a race that orphans the files (issue #132).
 *
 * **Blocking and deterministic**: when this returns the pool is closed and the
 * sidecars are gone, so the directory holding them can be deleted.
 *
 * Call it when you are done with **every** clone of the handle and no async op
 * is in flight.  It acts on the shared inner state, so it also closes every
 * `cg_sdk_clone` of this handle, and any op started afterwards fails with
 * `CG_ERR_SDK_RUNTIME` ("cognee handle is closed").  An op already in flight may
 * fail on its next query.
 *
 * Idempotent; a no-op on a never-warmed handle or a NULL pointer.  You must
 * still call `cg_sdk_destroy` to free the pointer.
 */
void cg_sdk_close(CgSdk* sdk);

/**
 * Destroy a `CgSdk` handle.
 *
 * Drops the Arc reference.  In-flight async ops keep their own Arc clones,
 * so callbacks registered before this call may still fire afterwards.  Do
 * not access `sdk` from any callback after calling this.
 *
 * When this drops the **last** reference to the inner state (no surviving
 * clone, no in-flight op) it first releases that state's resources, since a
 * plain drop would orphan a SQLite database's `-wal`/`-shm` sidecars (issue
 * #132).  That case is unobservable — nothing else can still use the state — so
 * the contract above is unchanged.  It is *not* a close: for a deterministic
 * teardown, or to release while clones are still alive, call `cg_sdk_close`
 * first.
 *
 * No-op if `sdk` is NULL.
 */
void cg_sdk_destroy(CgSdk* sdk);

/* ── Core pipeline ops (Phase 4) ──────────────────────────────────────────── */
/*
 * All three ops are async (D4, R1): the callback fires on a tokio worker
 * thread, never synchronously from the initiating call.
 *
 * Wire shapes (camelCase, D3):
 *
 *   CogneeDataInput  — discriminated union on the "type" field:
 *     {"type":"text",   "text":"…"}
 *     {"type":"file",   "path":"…"}
 *     {"type":"url",    "url":"…"}
 *     {"type":"binary", "bytes":"<base64>", "name":"…"}
 *     "bytes" may also be a JSON number array [0..255].
 *     "s3" and "dataItem" return CG_ERR_UNSUPPORTED (15).
 *
 *   CogneeAddResult — {"datasetName":"…","added":[…],"addedCount":N,
 *                       "deduplicated":[…],"deduplicatedCount":M}
 *     Each data row's "token_count" is null until cognify has run on the
 *     item; cg_sdk_add_and_cognify returns the count cognify computed
 *     (still null for an item cognify could not count).
 *
 *   CogneeCognifyResult — {"chunks":N,"entities":N,"edges":N,"summaries":N,
 *                           "embeddings":N,"alreadyCompleted":false,
 *                           "priorPipelineRunId":null}
 *
 * Relative file paths in "file" inputs resolve against the process CWD.
 * Use absolute paths from C for portability.
 *
 * Long-running note: cg_sdk_waiter_wait holds the calling thread for the
 * full duration of cognify (potentially minutes for large datasets).
 * Prefer the async callback directly for UI/event-loop contexts.
 */

/**
 * Add data to the named dataset.
 *
 * inputs_json must be a JSON object (single CogneeDataInput) or a JSON array
 * of CogneeDataInput objects.  dataset_name is the target dataset name; it is
 * auto-created if it does not already exist.  opts_json may be NULL or a JSON
 * object with an optional "tenant" key (UUID string).
 *
 * Deduplication: items that were already present in the dataset are returned
 * in the "deduplicated" array; newly-added items are in "added".
 *
 * Async (D4, R1): callback fires exactly once on a tokio worker thread.
 * result_json on success: CogneeAddResult JSON object.
 *
 * @param sdk          A valid CgSdk*.  NULL → no-op (null-check).
 * @param inputs_json  Null-terminated UTF-8 JSON string (object or array).
 * @param dataset_name Null-terminated UTF-8 dataset name.
 * @param opts_json    NULL or null-terminated UTF-8 JSON options object.
 * @param callback     Called exactly once with the result.
 * @param user_data    Forwarded to callback unchanged.
 */
void cg_sdk_add(const CgSdk*        sdk,
                const char*         inputs_json,
                const char*         dataset_name,
                const char*         opts_json,
                CgSdkResultCallback callback,
                void*               user_data);

/**
 * Run the cognify pipeline on an existing dataset.
 *
 * The dataset must already exist (created by a prior cg_sdk_add call).
 * opts_json may be NULL or a JSON object with optional keys:
 *   "tenant"         — UUID string
 *   "chunkSize"      — integer
 *   "chunkOverlap"   — integer: overlap, in words, of the recursive
 *                      chunker (chunk_strategy RECURSIVE); no other
 *                      chunker reads it. At most 1024.
 *   "summarization"  — boolean
 *   "graphSchema"    — a custom graph model's JSON Schema, as an object or a
 *                      JSON string (alias "graphModel"); {} means the
 *                      default KnowledgeGraph.
 *   "graphSpec"      — the same model in the spec DSL (Python's
 *                      GraphSchemaSpec), as an object or a JSON string,
 *                      compiled into a graphSchema. Not with graphSchema.
 *   "chunkAttachment"— "direct" (default) or "all"; requires graphSchema
 *                      or graphSpec.
 *   "earlyChunkIndexing" — boolean: index chunks before entity extraction
 *                      (Python's early_chunk_indexing); overrides the
 *                      cognify.early_chunk_indexing setting for this call.
 *   "ontologyMode"   — "annotate" or "strict" (Python's per-call
 *                      ontology_mode); overrides the ontology.mode setting
 *                      for this call. An unknown value runs as "annotate".
 *
 * A wrongly-typed or invalid value, or an invalid combination, fails with
 * CG_ERR_SDK_VALIDATION before the dataset is looked up; an unknown key is
 * logged as a warning and ignored.
 *
 * Async (D4, R1): callback fires exactly once on a tokio worker thread.
 * result_json on success: CogneeCognifyResult JSON object.
 *
 * @param sdk          A valid CgSdk*.
 * @param dataset_name Null-terminated UTF-8 dataset name.
 * @param opts_json    NULL or null-terminated UTF-8 JSON options object.
 * @param callback     Called exactly once with the result.
 * @param user_data    Forwarded to callback unchanged.
 */
void cg_sdk_cognify(const CgSdk*        sdk,
                    const char*         dataset_name,
                    const char*         opts_json,
                    CgSdkResultCallback callback,
                    void*               user_data);

/**
 * Add data and immediately cognify — a single combined op.
 *
 * Equivalent to cg_sdk_add + cg_sdk_cognify on the same dataset, but cognify
 * only processes the **newly-added** items.  If all inputs were duplicates,
 * cognify is skipped and a zeroed CogneeCognifyResult is returned.  opts_json
 * takes the cg_sdk_cognify keys, validated before anything is added.
 *
 * Async (D4, R1): callback fires exactly once on a tokio worker thread.
 * result_json on success:
 *   {"add": CogneeAddResult, "cognify": CogneeCognifyResult}
 *
 * @param sdk          A valid CgSdk*.
 * @param inputs_json  Null-terminated UTF-8 JSON string (object or array).
 * @param dataset_name Null-terminated UTF-8 dataset name.
 * @param opts_json    NULL or null-terminated UTF-8 JSON options object.
 * @param callback     Called exactly once with the result.
 * @param user_data    Forwarded to callback unchanged.
 */
void cg_sdk_add_and_cognify(const CgSdk*        sdk,
                             const char*         inputs_json,
                             const char*         dataset_name,
                             const char*         opts_json,
                             CgSdkResultCallback callback,
                             void*               user_data);

/* ── Retrieval ops (Phase 5) ──────────────────────────────────────────────── */
/*
 * Both ops are async (D4, R1): the callback fires on a tokio worker thread,
 * never synchronously from the initiating call.
 *
 * Wire shapes (camelCase, D3):
 *
 *   SearchResponse — JSON array/object returned by the search orchestrator;
 *     shape depends on the search type.  Pass through verbatim.
 *
 *   CogneeRecallResult — hand-built JSON object:
 *     {
 *       "items":          [...],           // array of recall items
 *       "searchTypeUsed": null | "...",    // SCREAMING_SNAKE_CASE or null
 *       "autoRouted":     true | false,
 *       "searchResponse": null | {...},    // SearchResponse or null
 *       "normalizedResults": [...]         // one typed entry per graph item:
 *                                          // {kind, search_type, text,
 *                                          //  system_prompt, score, dataset_id,
 *                                          //  dataset_name, metadata, raw,
 *                                          //  structured, source: "graph"}
 *     }
 *
 *   Scores: a vector search's item `score` (CHUNKS, SUMMARIES, RAG/hybrid
 *     context, and a normalized chunk/summary entry's `score`) is the raw
 *     vector distance — cosine distance for the built-in stores — so lower
 *     is better, as in Python cognee.
 *
 * SearchType strings (SCREAMING_SNAKE_CASE — all 18 valid values):
 *   SUMMARIES, CHUNKS, RAG_COMPLETION, GRAPH_COMPLETION,
 *   GRAPH_COMPLETION_DECOMPOSITION, GRAPH_SUMMARY_COMPLETION, CYPHER,
 *   NATURAL_LANGUAGE, GRAPH_COMPLETION_COT, GRAPH_COMPLETION_CONTEXT_EXTENSION,
 *   FEELING_LUCKY, FEEDBACK, TEMPORAL, CODING_RULES, CHUNKS_LEXICAL,
 *   GRAPH_REPORT, HYBRID_COMPLETION, CODE
 *
 * RecallScope strings (10 valid values, Python's sorted list):
 *   "all" | "auto" | "code" | "graph" | "graph_context" | "session" |
 *   "session_context" | "session_first" | "tools" | "trace"
 *   "graph_context" is a deprecated alias of "graph" (logged as a warning).
 *   "all" expands to graph, session, trace and session_context, keeping a
 *   co-supplied session_first (and tools). "code" runs the deterministic
 *   code-graph source (see "codeQuery" on cg_sdk_recall) and is never implied
 *   by "auto" or "all". "tools" is accepted but fails with
 *   CG_ERR_SDK_VALIDATION as not supported yet (SDK-1537).
 *   Absent/null scope → "auto" default applied internally.
 */

/**
 * Search the knowledge graph.
 *
 * query must be a non-null null-terminated UTF-8 string.
 * opts_json may be NULL or a JSON object with optional keys:
 *   "searchType"            — SCREAMING_SNAKE_CASE (default: HYBRID_COMPLETION)
 *   "datasets"              — JSON string array of dataset names
 *   "datasetIds"            — JSON UUID string array
 *   "topK"                  — integer
 *   "systemPrompt"          — string
 *   "sessionId"             — string
 *   "nodeType"              — string
 *   "nodeName"              — string array
 *   "nodeNameFilterOperator" — "OR" (default) or "AND"
 *   "onlyContext"           — boolean; skip the LLM and return what it would
 *                             have received ("user_prompt"/"system_prompt"),
 *                             or the bare context for non-completion types
 *   "useCombinedContext"    — boolean
 *   "verbose"               — boolean
 *   "autoFeedbackDetection" — boolean
 *   "neighborhoodDepth"     — positive integer; graph searches rank the
 *                             triplets this many hops around the nearest hits
 *   "neighborhoodSeedTopK"  — positive integer; at most this many hits to
 *                             expand from, nearest first (default: all)
 *   "llmConfig"             — object of llm.* settings keyed by their Python
 *                             names ("llm_model", "llm_api_key", ...): the
 *                             search runs with this LLM. It replaces the whole
 *                             configured section for the call (a setting left
 *                             out takes the value the environment gave it,
 *                             else its default; never one set in code)
 *   "embeddingConfig"       — object of embedding.* settings, likewise;
 *                             dimensions other than the configured model's
 *                             → CG_ERR_SDK_VALIDATION (14)
 *   "codeQuery"             — with "searchType": "CODE" only: object naming
 *                             the code-graph operation and its snake_case
 *                             arguments, e.g. {"operation": "neighbors",
 *                             "name": "create_order"}; without it a CODE
 *                             search runs "explore" on the query text. A
 *                             refused operation or argument →
 *                             CG_ERR_SDK_VALIDATION (14), its message naming
 *                             the error_code
 *
 * Note: "userId" in opts is ignored — user_id in the request is always set
 * from the handle's owner_id so dataset-name resolution works correctly.
 *
 * Invalid "searchType" string → CG_ERR_SDK_VALIDATION (14) via the callback.
 *
 * Async (D4, R1): callback fires exactly once on a tokio worker thread.
 * result_json on success: SearchResponse JSON value (array or object).
 *
 * @param sdk       A valid CgSdk*.  NULL → no-op (null-check).
 * @param query     Non-null null-terminated UTF-8 query string.
 * @param opts_json NULL or null-terminated UTF-8 JSON options object.
 * @param callback  Called exactly once with the result.
 * @param user_data Forwarded to callback unchanged.
 */
void cg_sdk_search(const CgSdk*        sdk,
                   const char*         query,
                   const char*         opts_json,
                   CgSdkResultCallback callback,
                   void*               user_data);

/**
 * Recall from memory using the unified recall pipeline.
 *
 * query must be a non-null null-terminated UTF-8 string.
 * opts_json may be NULL or a JSON object with optional keys:
 *   "searchType" — SCREAMING_SNAKE_CASE string (forces a specific search type)
 *   "datasets"   — JSON string array of dataset names to restrict recall
 *   "topK"       — integer (default 10)
 *   "autoRoute"  — boolean (default false)
 *   "sessionId"  — string
 *   "scope"      — string or string array of RecallScope values (see
 *                  above): "auto" | "graph" | "session" | "session_first" |
 *                  "session_context" | "trace" | "code" | "all"
 *                  ("graph_context" is a deprecated alias of "graph")
 *                  Absent or null → "auto" default applied by recall();
 *                  an empty array runs no source and returns no items.
 *   "neighborhoodDepth", "neighborhoodSeedTopK", "includeReferences" — as
 *                  for cg_sdk_search
 *   "contextProfile" — string; the profile the "session_context" scope
 *                  renders: "qa" (default) or "agent"
 *   "recordContextUsage" — bool (default false); stamp the guidance the
 *                  "session_context" scope returns as used and archive the
 *                  unused agent guidance it hides (own session only)
 *   "toolsTrigger" — "always" (default) or "on_empty"; validated on every
 *                  call, no effect until the "tools" scope exists
 *   "nodeType", "nodeName", "nodeNameFilterOperator", "verbose" — as for
 *                  cg_sdk_search; they apply to the graph source, which then
 *                  routes only to search types that honour the node scope.
 *                  A graph "nodeType" (anything but "NodeSet") is honoured
 *                  by the GRAPH_COMPLETION family and HYBRID_COMPLETION;
 *                  CHUNKS and RAG_COMPLETION apply node-set names only.
 *   "llmConfig", "embeddingConfig" — as for cg_sdk_search; the whole recall
 *                  runs with them, routing included
 *   "codeQuery"  — as for cg_sdk_search: the operation the "code" scope runs
 *                  (default "explore" on the query text). Only valid when
 *                  "scope" includes "code". Its facts are items with
 *                  "source": "code"; a seed the code graph cannot resolve
 *                  contributes nothing
 *
 * An unknown scope or "toolsTrigger", a "tools" scope, a "codeQuery" without
 * the "code" scope or one the code graph refuses, or "nodeName" with an empty
 * "nodeType" → CG_ERR_SDK_VALIDATION (14). The
 * unknown-scope message is Python's, both lists in Python repr form:
 * "Unknown recall scope(s): ['foo']. Valid values: ['all', 'auto', ...]".
 *
 * Async (D4, R1): callback fires exactly once on a tokio worker thread.
 * result_json on success: CogneeRecallResult JSON object (see above).
 *
 * @param sdk       A valid CgSdk*.  NULL → no-op (null-check).
 * @param query     Non-null null-terminated UTF-8 query string.
 * @param opts_json NULL or null-terminated UTF-8 JSON options object.
 * @param callback  Called exactly once with the result.
 * @param user_data Forwarded to callback unchanged.
 */
void cg_sdk_recall(const CgSdk*        sdk,
                   const char*         query,
                   const char*         opts_json,
                   CgSdkResultCallback callback,
                   void*               user_data);

/* ── Memory ops (Phase 6) ─────────────────────────────────────────────────── */
/*
 * All three ops are async (D4, R1): the callback fires on a tokio worker
 * thread, never synchronously from the initiating call.
 *
 * Wire shapes (camelCase, D3):
 *
 *   CogneeDataInput — same discriminated union as cg_sdk_add (see above).
 *
 *   RememberResult — JSON object, snake_case (fields vary; cognify_result is
 *     skipped in serialisation via #[serde(skip)]). When the automatic improve
 *     ran it carries "improve" (an ImproveResult in snake_case, with
 *     "duration_ms" per stage); "improve_error" and "improve_skipped" appear
 *     only when set. A session-mode improve runs in the background, so its
 *     result is not reported.
 *
 *   ImproveResult — {"datasetId":null|"<uuid>","datasetName":"…",
 *                    "sessionIds":[…],"stages":[ImproveStage…],
 *                    "background":bool,"finished":bool,"error":null|"…",
 *                    "status":"completed"|"errored"|"skipped"|"running"}
 *                    One stage per improve stage, in registry order.
 *
 *   ImproveStage  — {"stage":"…","status":"completed"|"already_completed"|
 *                    "skipped"|"errored","reason":null|"…","error":null|"…",
 *                    "counts":{"…":N},"durationMs":N,"run":null|ImproveRun}
 *
 *   ImproveRun    — the memify run of a completed feedback_weights,
 *                    persist_session_qa, persist_agent_traces or
 *                    global_context_index stage on an existing dataset
 *                    (Python's StageResult.run, HTTP /improve's shape in
 *                    camelCase):
 *                    {"status":"PipelineRunCompleted","pipelineRunId":"<uuid>",
 *                     "datasetId":"<uuid>","datasetName":"…","payload":null,
 *                     "dataIngestionInfo":[{"runInfo":{…the same run,
 *                       "dataIngestionInfo":null},"dataId":null}],
 *                     "dataIds":[]}
 *                    pipelineRunId names the stage's memify_pipeline rows in
 *                    pipeline_runs. null for every other stage and outcome.
 */

/**
 * Add data to memory (ingest + cognify + session persistence).
 *
 * inputs_json   — CogneeDataInput object or array (required).
 * dataset_name  — target dataset name (required).
 * opts_json     — NULL or JSON object with optional keys:
 *                 "sessionId" (string), "selfImprovement" (bool, default
 *                 true), "tenant" (UUID string).
 *
 * result_json on success: RememberResult JSON object.
 *
 * @param sdk          A valid CgSdk*.  NULL → no-op.
 * @param inputs_json  Non-null null-terminated UTF-8 JSON string.
 * @param dataset_name Non-null null-terminated UTF-8 dataset name.
 * @param opts_json    NULL or null-terminated UTF-8 JSON options object.
 * @param callback     Called exactly once with the result.
 * @param user_data    Forwarded to callback unchanged.
 */
void cg_sdk_remember(const CgSdk*        sdk,
                     const char*         inputs_json,
                     const char*         dataset_name,
                     const char*         opts_json,
                     CgSdkResultCallback callback,
                     void*               user_data);

/**
 * Store a single memory entry (QA, trace, or feedback).
 *
 * entry_json    — discriminated union on "type":
 *                 {"type":"qa","question":"…","answer":"…",…}
 *                 {"type":"trace","originFunction":"…","status":"…",…}
 *                 {"type":"feedback","qaId":"…",…}
 * dataset_name  — target dataset name (required).
 * session_id    — session identifier (required).
 * opts_json     — NULL or JSON object with optional "tenant" (UUID string)
 *                 and "datasetId" (UUID string: target a dataset by id
 *                 instead of by name). The session is bound to the dataset
 *                 of its first entry; an entry naming another dataset, or
 *                 one the caller may not write, is a validation error.
 *
 * result_json on success: RememberResult JSON object.
 *
 * @param sdk          A valid CgSdk*.
 * @param entry_json   Non-null null-terminated UTF-8 JSON string.
 * @param dataset_name Non-null null-terminated UTF-8 dataset name.
 * @param session_id   Non-null null-terminated UTF-8 session id.
 * @param opts_json    NULL or null-terminated UTF-8 JSON options object.
 * @param callback     Called exactly once with the result.
 * @param user_data    Forwarded to callback unchanged.
 */
void cg_sdk_remember_entry(const CgSdk*        sdk,
                            const char*         entry_json,
                            const char*         dataset_name,
                            const char*         session_id,
                            const char*         opts_json,
                            CgSdkResultCallback callback,
                            void*               user_data);

/**
 * Apply graph improvement based on session feedback.
 *
 * opts_json — required JSON object with:
 *   "datasetName" (string, required),
 *   "datasetId"   (UUID string, optional: a dataset the caller already
 *                  resolved, possibly shared with it, as Python's
 *                  improve(dataset=<UUID>)),
 *   "sessionIds"  (string array, optional),
 *   "feedbackAlpha" (float in (0, 1], default the improve.feedback_alpha setting, 0.1),
 *   "tenant"      (UUID string, optional),
 *   "buildGlobalContextIndex" (bool; omitted follows the improve.global_context_index
 *                  setting, default on; an explicit value wins either way),
 *   "reviewConflicts"         (bool; omitted follows the improve.review_conflicts
 *                  setting, default on; an explicit value wins either way),
 *   "buildTruthSubspace"      (bool, default false: opt in to that stage),
 *   "runInBackground"         (bool, default false: resolve the dataset --
 *                  an unknown or unwritable "datasetId" fails with
 *                  CG_ERR_SDK_VALIDATION -- and validate the options, then
 *                  return a "running" result at once -- background true,
 *                  finished false, no stages -- and run the improve as a
 *                  process-wide background task. Wait for it with
 *                  cg_sdk_wait_for_background_tasks; cg_sdk_close waits too.
 *                  No per-run handle).
 *
 * result_json on success: ImproveResult JSON object (see wire shape above).
 *
 * @param sdk       A valid CgSdk*.
 * @param opts_json Non-null null-terminated UTF-8 JSON object string.
 * @param callback  Called exactly once with the result.
 * @param user_data Forwarded to callback unchanged.
 */
void cg_sdk_improve(const CgSdk*        sdk,
                    const char*         opts_json,
                    CgSdkResultCallback callback,
                    void*               user_data);

/**
 * Wait for the process-wide background tasks -- a "runInBackground" improve,
 * a session remember's automatic improve -- as Python's
 * cognee.wait_for_background_tasks().
 *
 * opts_json — NULL or a JSON object with:
 *   "timeoutSeconds" (non-negative number, optional: bounds the wait; nothing
 *                     is cancelled when it elapses).
 *
 * result_json on success: {"finished":bool,"pending":N}. "finished" is false
 * only when the timeout elapsed with work still running. A bad
 * "timeoutSeconds" fails with CG_ERR_SDK_VALIDATION.
 *
 * @param sdk       A valid CgSdk* (the tasks are process-wide; it scopes the call).
 * @param opts_json NULL or null-terminated UTF-8 JSON options object.
 * @param callback  Called exactly once with the result.
 * @param user_data Forwarded to callback unchanged.
 */
void cg_sdk_wait_for_background_tasks(const CgSdk*        sdk,
                                      const char*         opts_json,
                                      CgSdkResultCallback callback,
                                      void*               user_data);

/* ── Data ops (Phase 6) ───────────────────────────────────────────────────── */
/*
 * Wire shapes (camelCase, D3):
 *
 *   ForgetTarget — discriminated union on "kind":
 *     {"kind":"item","dataId":"<uuid>","dataset":{"name":"…"}|{"id":"<uuid>"}}
 *     {"kind":"dataset","dataset":{"name":"…"}|{"id":"<uuid>"}}
 *     {"kind":"all"}
 *
 *   ForgetResult  — {"target":"…","deleteResult":{…}}
 *
 *   UpdateResult  — {"dataId":"<uuid>","deleteResult":{…},
 *                    "cognifyResult":{…}|null}
 *
 *   PruneResult   — {"dataPruned":bool,"graphPruned":bool,"vectorPruned":bool,
 *                    "metadataPruned":bool,"cachePruned":bool}
 *
 *   prune_data    → "null" (D9, void op)
 */

/**
 * Delete data from the knowledge graph.
 *
 * target_json  — ForgetTarget discriminated union (required, see above).
 * opts_json    — NULL or JSON object with optional "tenant" (UUID string).
 *
 * result_json on success: ForgetResult JSON object.
 *
 * @param sdk         A valid CgSdk*.
 * @param target_json Non-null null-terminated UTF-8 JSON string.
 * @param opts_json   NULL or null-terminated UTF-8 JSON options object.
 * @param callback    Called exactly once with the result.
 * @param user_data   Forwarded to callback unchanged.
 */
void cg_sdk_forget(const CgSdk*        sdk,
                   const char*         target_json,
                   const char*         opts_json,
                   CgSdkResultCallback callback,
                   void*               user_data);

/**
 * Replace a data item with new content and re-cognify.
 *
 * data_id      — UUID string (C string, not JSON — no quotes).
 * new_data_json— CogneeDataInput object or array.
 * dataset_name — dataset name.
 * opts_json    — NULL or JSON object with optional "tenant" (UUID string).
 *
 * result_json on success: UpdateResult JSON object.
 *
 * @param sdk          A valid CgSdk*.
 * @param data_id      Non-null null-terminated UTF-8 UUID string (no quotes).
 * @param new_data_json Non-null null-terminated UTF-8 JSON string.
 * @param dataset_name Non-null null-terminated UTF-8 dataset name.
 * @param opts_json    NULL or null-terminated UTF-8 JSON options object.
 * @param callback     Called exactly once with the result.
 * @param user_data    Forwarded to callback unchanged.
 */
void cg_sdk_update(const CgSdk*        sdk,
                   const char*         data_id,
                   const char*         new_data_json,
                   const char*         dataset_name,
                   const char*         opts_json,
                   CgSdkResultCallback callback,
                   void*               user_data);

/**
 * Remove all files from data storage.
 *
 * result_json on success: "null" (D9 — void op).
 *
 * @param sdk       A valid CgSdk*.
 * @param callback  Called exactly once with the result.
 * @param user_data Forwarded to callback unchanged.
 */
void cg_sdk_prune_data(const CgSdk*        sdk,
                       CgSdkResultCallback callback,
                       void*               user_data);

/**
 * Selective backend cleanup (graph, vector, session cache).
 *
 * opts_json — NULL or JSON object with optional boolean fields:
 *   "pruneGraph"    (default true), "pruneVector"   (default true),
 *   "pruneMetadata" (default false), "pruneCache"   (default true).
 *
 * result_json on success: PruneResult JSON object.
 *
 * @param sdk       A valid CgSdk*.
 * @param opts_json NULL or null-terminated UTF-8 JSON options object.
 * @param callback  Called exactly once with the result.
 * @param user_data Forwarded to callback unchanged.
 */
void cg_sdk_prune_system(const CgSdk*        sdk,
                          const char*         opts_json,
                          CgSdkResultCallback callback,
                          void*               user_data);

/* ── Dataset management ops (Phase 6) ────────────────────────────────────── */
/*
 * All ops are async (D4, R1).
 *
 * Wire shapes (camelCase, D3):
 *   Dataset       — JSON object with "id", "name", and metadata fields.
 *   Data          — JSON object with "id", "name", and metadata fields.
 *   DeleteResult  — JSON object with "deletedCount" and metadata fields.
 *   DatasetStatus — JSON object {"<uuid-str>": "<status-str>", …}
 *     where status is one of: "INITIATED", "STARTED", "COMPLETED", "ERRORED".
 *   has_data      → "true" | "false" (D9 strict JSON bool).
 */

/**
 * List all datasets for the current owner.
 *
 * result_json on success: JSON array of Dataset objects.
 */
void cg_sdk_list_datasets(const CgSdk*        sdk,
                           CgSdkResultCallback callback,
                           void*               user_data);

/**
 * List all data items in a dataset.
 *
 * dataset_id — UUID string (C string).
 *
 * result_json on success: JSON array of Data objects.
 */
void cg_sdk_list_data(const CgSdk*        sdk,
                      const char*         dataset_id,
                      CgSdkResultCallback callback,
                      void*               user_data);

/**
 * Check whether a dataset has any data items.
 *
 * dataset_id — UUID string (C string).
 *
 * result_json on success: "true" or "false" (D9 strict JSON bool).
 */
void cg_sdk_has_data(const CgSdk*        sdk,
                     const char*         dataset_id,
                     CgSdkResultCallback callback,
                     void*               user_data);

/**
 * Get the pipeline run status for a list of dataset UUIDs.
 *
 * dataset_ids_json — JSON array of UUID strings.
 *
 * result_json on success: JSON object {"<uuid>": "<status>", …}.
 */
void cg_sdk_dataset_status(const CgSdk*        sdk,
                            const char*         dataset_ids_json,
                            CgSdkResultCallback callback,
                            void*               user_data);

/**
 * Remove all data items from a dataset (keep the dataset itself).
 *
 * dataset_id — UUID string (C string).
 *
 * result_json on success: DeleteResult JSON object.
 */
void cg_sdk_empty_dataset(const CgSdk*        sdk,
                           const char*         dataset_id,
                           CgSdkResultCallback callback,
                           void*               user_data);

/**
 * Compute a dataset's vectors again with the configured embedding model
 * (Python's reembed_dataset). Needs ENABLE_BACKEND_ACCESS_CONTROL; run it
 * where nothing else uses the dataset.
 *
 * dataset_id — UUID string (C string).
 *
 * result_json on success: ReembeddedDataset JSON object with
 * "embedding_model", "embedding_dimensions", "collections",
 * "rows_embedded".
 */
void cg_sdk_reembed_dataset(const CgSdk*        sdk,
                             const char*         dataset_id,
                             CgSdkResultCallback callback,
                             void*               user_data);

/**
 * Delete a specific data item from a dataset.
 *
 * dataset_id — UUID string (C string).
 * data_id    — UUID string (C string).
 * opts_json  — NULL or JSON object with optional boolean fields:
 *              "softDelete" (default true; false requests a hard
 *              delete with the degree-one orphan sweep),
 *              "deleteDatasetIfEmpty" (default false).
 *
 * result_json on success: DeleteResult JSON object.
 */
void cg_sdk_delete_data(const CgSdk*        sdk,
                         const char*         dataset_id,
                         const char*         data_id,
                         const char*         opts_json,
                         CgSdkResultCallback callback,
                         void*               user_data);

/**
 * Delete all datasets for the current owner.
 *
 * result_json on success: JSON array of DeleteResult objects.
 */
void cg_sdk_delete_all_datasets(const CgSdk*        sdk,
                                 CgSdkResultCallback callback,
                                 void*               user_data);

/* ── Admin / session / pipeline-run / user ops (Phase 6) ───────────────── */
/*
 * All ops are async (D4, R1).
 *
 * Wire shapes (camelCase, D3):
 *   SessionQAEntry — JSON object with session QA history fields.
 *   User           — JSON object with user fields.
 *   bool results   → "true" | "false" (D9 strict JSON bool).
 *   void results   → "null" (D9).
 */

/**
 * Get session QA history entries.
 *
 * session_id — session identifier (required).
 * opts_json  — NULL or JSON object with optional "lastN" (integer).
 *
 * result_json on success: JSON array of SessionQAEntry objects.
 */
void cg_sdk_get_session(const CgSdk*        sdk,
                         const char*         session_id,
                         const char*         opts_json,
                         CgSdkResultCallback callback,
                         void*               user_data);

/**
 * Add feedback to a QA interaction.
 *
 * session_id — session identifier.
 * qa_id      — QA entry identifier.
 * opts_json  — NULL or JSON object with optional fields:
 *              "feedbackText" (string), "feedbackScore" (integer).
 *
 * result_json on success: "true" | "false" (D9 strict JSON bool).
 */
void cg_sdk_add_feedback(const CgSdk*        sdk,
                          const char*         session_id,
                          const char*         qa_id,
                          const char*         opts_json,
                          CgSdkResultCallback callback,
                          void*               user_data);

/**
 * Delete feedback from a QA interaction.
 *
 * session_id — session identifier.
 * qa_id      — QA entry identifier.
 * (No opts_json — mirrors neon which also has no opts for this op.)
 *
 * result_json on success: "true" | "false" (D9 strict JSON bool).
 */
void cg_sdk_delete_feedback(const CgSdk*        sdk,
                              const char*         session_id,
                              const char*         qa_id,
                              CgSdkResultCallback callback,
                              void*               user_data);

/**
 * Get or create the default user account.
 *
 * result_json on success: User JSON object.
 */
void cg_sdk_get_or_create_default_user(const CgSdk*        sdk,
                                        CgSdkResultCallback callback,
                                        void*               user_data);

/* ── Config surface (Phase 3, D7) ─────────────────────────────────────────── */
/*
 * All config functions are SYNCHRONOUS (config mutation is in-memory only).
 * They do NOT use the CgSdkResultCallback / CgSdkWaiter pattern.
 *
 * Every successful call increments the config version.  The next call to
 * cg_sdk_warm (or any service-requiring op) detects the version advance and
 * rebuilds the engine bundle — so config changes take effect on the next warm.
 *
 * Key names are the Rust Settings field names (snake_case), e.g.:
 *   LLM:        llm_provider  llm_model  llm_api_key  llm_endpoint
 *               llm_api_version  llm_temperature  llm_streaming
 *               llm_max_completion_tokens  llm_max_retries  llm_max_parallel_requests
 *   Embedding:  embedding_provider  embedding_model  embedding_dimensions
 *               embedding_endpoint  embedding_api_key  embedding_model_path
 *               embedding_tokenizer_path
 *   Vector DB:  vector_db_provider  vector_db_url  vector_db_key
 *               vector_db_host  vector_db_port  vector_db_name
 *               vector_collection_dimensions
 *   Graph DB:   graph_database_provider  graph_model  graph_file_path
 *   Chunking:   chunk_strategy  chunk_engine  chunk_size  chunk_overlap
 *   Paths:      system_root_directory  data_root_directory
 *               cache_root_directory  logs_root_directory
 *   Ontology:   ontology_file_path  ontology_resolver  ontology_matching_strategy
 *   Misc:       monitoring_tool  classification_model  summarization_model
 *
 * Error codes (R2):
 *   CG_ERR_UNKNOWN_CONFIG_KEY   (17) — unrecognised key
 *   CG_ERR_CONFIG_TYPE_MISMATCH (18) — JSON type does not match the field type
 *   CG_ERR_UNSUPPORTED          (15) — value not supported by this build
 *                                      (enable_access_control = true without
 *                                      application-provided access control)
 *   CG_ERR_SDK_VALIDATION       (14) — malformed JSON
 *   CG_ERR_NULL_POINTER          (1) — null sdk / key / value pointer
 *   CG_ERR_UTF8                 (10) — non-UTF-8 input string
 */

/**
 * Set a single configuration key to a JSON-encoded value.
 *
 * `key` is a Settings field name (snake_case).
 * `value_json` is a valid JSON value:
 *   - string fields: "\"openai\""  (a JSON string literal, quotes included)
 *   - numeric fields: "0.7", "4096"
 *   - boolean fields: "true" or "false"
 *
 * @param sdk         A valid CgSdk*.  NULL → CG_ERR_NULL_POINTER.
 * @param key         Config key (snake_case, null-terminated UTF-8).
 * @param value_json  JSON-encoded value (null-terminated UTF-8).
 * @return CG_OK on success; an error code otherwise (see above).
 */
CgErrorCode cg_sdk_config_set(const CgSdk* sdk,
                               const char* key,
                               const char* value_json);

/**
 * Set a string-typed configuration key from a plain C string (convenience).
 *
 * Equivalent to cg_sdk_config_set with value_json = "\"<value>\"".
 * Covers ~80% of keys without requiring the caller to JSON-escape the value.
 *
 * @param sdk    A valid CgSdk*.  NULL → CG_ERR_NULL_POINTER.
 * @param key    Config key (snake_case, null-terminated UTF-8).
 * @param value  Plain string value (null-terminated UTF-8, no JSON escaping).
 * @return CG_OK on success; an error code otherwise (see above).
 */
CgErrorCode cg_sdk_config_set_str(const CgSdk* sdk,
                                   const char* key,
                                   const char* value);

/**
 * Bulk-update LLM configuration from a JSON object.
 *
 * `llm_config_json` must be a JSON object with LLM keys as documented above.
 * Unknown keys return CG_ERR_UNKNOWN_CONFIG_KEY.
 *
 * @param sdk             A valid CgSdk*.
 * @param llm_config_json JSON object string (null-terminated UTF-8).
 * @return CG_OK on success; an error code otherwise.
 */
CgErrorCode cg_sdk_config_set_llm_config(const CgSdk* sdk,
                                          const char* llm_config_json);

/**
 * Bulk-update embedding configuration from a JSON object.
 *
 * @param sdk                  A valid CgSdk*.
 * @param embedding_config_json JSON object string (null-terminated UTF-8).
 * @return CG_OK on success; an error code otherwise.
 */
CgErrorCode cg_sdk_config_set_embedding_config(const CgSdk* sdk,
                                                const char* embedding_config_json);

/**
 * Bulk-update vector DB configuration from a JSON object.
 *
 * @param sdk                  A valid CgSdk*.
 * @param vector_db_config_json JSON object string (null-terminated UTF-8).
 * @return CG_OK on success; an error code otherwise.
 */
CgErrorCode cg_sdk_config_set_vector_db_config(const CgSdk* sdk,
                                                const char* vector_db_config_json);

/**
 * Bulk-update graph DB configuration from a JSON object.
 *
 * @param sdk                 A valid CgSdk*.
 * @param graph_db_config_json JSON object string (null-terminated UTF-8).
 * @return CG_OK on success; an error code otherwise.
 */
CgErrorCode cg_sdk_config_set_graph_db_config(const CgSdk* sdk,
                                               const char* graph_db_config_json);

/**
 * Read back the current configuration as a JSON string.
 *
 * Secret fields are replaced with "***REDACTED***" before serialization.
 * The redacted fields are: llm_api_key, embedding_api_key, vector_db_key,
 * vector_db_password, graph_database_key, graph_database_password,
 * db_password, cache_password, default_user_password,
 * otel_exporter_otlp_headers. The password embedded in any other value
 * (a connection URL such as postgres://u:pw@h/db) is masked the same way.
 * The result is for display only: writing a masked value back with
 * cg_sdk_config_set stores the marker, which for a URL breaks the connection.
 *
 * On success `*out_json` is set to a heap-allocated UTF-8 JSON string.
 * The caller must free it with `cg_string_destroy`.
 *
 * @param sdk       A valid CgSdk*.  NULL → CG_ERR_NULL_POINTER.
 * @param out_json  Output: set to the heap-allocated JSON string on CG_OK,
 *                  or NULL on error.  Must not be NULL itself.
 * @return CG_OK on success; CG_ERR_NULL_POINTER, CG_ERR_RUNTIME on failure.
 */
CgErrorCode cg_sdk_config_get(const CgSdk* sdk, char** out_json);

/* ── Visualization ops (Phase 7, `visualization` feature) ─────────────────── */
/*
 * Both ops are async (D4, R1): the callback fires on a tokio worker thread,
 * never synchronously from the initiating call.
 *
 * When the `visualization` feature was not compiled in, both functions fire
 * the callback with CG_ERR_FEATURE_NOT_BUILT (16) and a descriptive message.
 *
 * Wire shapes (camelCase, D3, D9):
 *
 *   opts_json     — NULL or {"destinationPath?": "<path>"}
 *
 *   cg_sdk_visualize result       — quoted JSON string of the full HTML doc:
 *                                   "\"<!DOCTYPE html>…\""
 *                                   Use cg_json_string_decode to get raw bytes.
 *                                   Prefer cg_sdk_visualize_to_file for large graphs.
 *
 *   cg_sdk_visualize_to_file result — quoted JSON string of the written path:
 *                                   "\"/absolute/path/graph_visualization.html\""
 */

/**
 * Render the knowledge-graph as a self-contained d3.js HTML document.
 *
 * The HTML is delivered via the callback as a **quoted JSON string** (D9).
 * Use cg_json_string_decode to unescape the HTML to raw UTF-8.
 * For large graphs, prefer cg_sdk_visualize_to_file to avoid holding the
 * full HTML in memory inside the callback.
 *
 * opts_json — NULL or a JSON object; `"destinationPath"` is parsed but
 * ignored by this variant (only applies to cg_sdk_visualize_to_file).
 *
 * @param sdk       A valid CgSdk*.  NULL → no-op (null-check).
 * @param opts_json NULL or null-terminated UTF-8 JSON options object.
 * @param callback  Called exactly once with the quoted HTML string or error.
 * @param user_data Forwarded to callback unchanged.
 */
void cg_sdk_visualize(const CgSdk*        sdk,
                      const char*         opts_json,
                      CgSdkResultCallback callback,
                      void*               user_data);

/**
 * Render the knowledge-graph to a file and return the written path.
 *
 * Writes the d3.js HTML visualization to disk and fires the callback with
 * the absolute path of the written file as a **quoted JSON string** (D9).
 *
 * opts_json — NULL or a JSON object with an optional `"destinationPath"`
 * string field.  When absent, the default path (~\/graph_visualization.html)
 * is used.
 *
 * @param sdk       A valid CgSdk*.  NULL → no-op (null-check).
 * @param opts_json NULL or null-terminated UTF-8 JSON options object.
 * @param callback  Called exactly once with the quoted path or error.
 * @param user_data Forwarded to callback unchanged.
 */
void cg_sdk_visualize_to_file(const CgSdk*        sdk,
                               const char*         opts_json,
                               CgSdkResultCallback callback,
                               void*               user_data);

/* ── Cloud ops ─────────────────────────────────────────────────────────────── */
/*
 * Cloud ops (cg_sdk_serve / cg_sdk_disconnect) are not part of this OSS
 * `cognee-capi` build, which intentionally does not expose them.
 */

/* ── JSON utility (Phase 7, not feature-gated) ────────────────────────────── */

/**
 * Decode a JSON string literal to raw UTF-8 (synchronous, no callback).
 *
 * Parses `json_string` as a JSON string literal (the input must include the
 * surrounding double-quote characters, e.g. "\"hello\\nworld\"") and writes
 * the unescaped UTF-8 value to `*out_utf8`.  The caller owns the result and
 * must free it with `cg_string_destroy`.
 *
 * This helper is particularly useful for unescaping the large HTML document
 * delivered by `cg_sdk_visualize`.
 *
 * Example:
 *
 *   char* raw = NULL;
 *   CgErrorCode code = cg_json_string_decode("\"Hello\\nWorld\"", &raw);
 *   // raw now points to "Hello\nWorld" (newline, not backslash-n)
 *   cg_string_destroy(raw);
 *
 * @param json_string  Non-null null-terminated UTF-8 JSON string literal.
 * @param out_utf8     Non-null pointer that receives the decoded C string.
 *
 * @return CG_OK on success.
 *         CG_ERR_NULL_POINTER if json_string or out_utf8 is NULL.
 *         CG_ERR_UTF8 if json_string is not valid UTF-8.
 *         CG_ERR_SDK_VALIDATION (14) if json_string is not a valid JSON string
 *         literal (wrong type, malformed escapes, etc.).
 */
CgErrorCode cg_json_string_decode(const char* json_string, char** out_utf8);

#ifdef __cplusplus
}
#endif
#endif /* COGNEE_SDK_H */
