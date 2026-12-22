//! Phase 6 — memory ops: `cg_sdk_remember`, `cg_sdk_remember_entry`,
//! `cg_sdk_improve`, and `cg_sdk_wait_for_background_tasks`, the drain a
//! background improve is awaited with.
//!
//! All four follow the Phase-4 canonical pattern:
//!   `Arc::clone(&(*sdk).state)` → `spawn_sdk_op` → delegate to
//!   `cognee_bindings_common::ops::memory` shared async bodies.
//!
//! The shared async bodies (run_remember / run_remember_entry /
//! run_improve) now live in `cognee-bindings-common` so they can be reused by
//! the Python and JS bindings without duplication.

use std::ffi::c_char;
use std::sync::Arc;

use cognee_bindings_common::SdkError;
use cognee_bindings_common::ops::{lifecycle, memory};

use crate::sdk::{CgSdk, CgSdkResultCallback, SendUserData, spawn_sdk_op};
use crate::sdk_ops::parse_c_str_or_fire;

// ---------------------------------------------------------------------------
// C-exported functions.
// ---------------------------------------------------------------------------

/// Add data to memory: ingest inputs, cognify, persist session interaction.
///
/// `inputs_json` is a `CogneeDataInput` object **or** array.
/// `dataset_name` is the target dataset name.
/// `opts_json` may be `NULL` or a JSON object with optional fields:
///   `"sessionId"` (string), `"selfImprovement"` (boolean, default `true`),
///   `"tenant"` (UUID string), `"contentType"` (`"code"`: index local
///   repository paths as a code graph, no LLM), `"nodeSet"` (with code, tags
///   every code node), `"raiseOnError"` (boolean, code only, default `true`).
///
/// Async (D4, R1): the callback fires on a tokio worker thread, never
/// synchronously from this call.
///
/// On success `result_json` is a `RememberResult` JSON object.
///
/// # Safety
/// `sdk` must be a valid `CgSdk*` or NULL.  `inputs_json` and `dataset_name`
/// must be valid null-terminated UTF-8 strings.  `opts_json` may be NULL.
/// `user_data` is forwarded to `callback` as-is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cg_sdk_remember(
    sdk: *const CgSdk,
    inputs_json: *const c_char,
    dataset_name: *const c_char,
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

    let inputs_str = match parse_c_str_or_fire(inputs_json, "inputs_json", callback, ud_raw) {
        Some(s) => s,
        None => return,
    };
    let dataset_str = match parse_c_str_or_fire(dataset_name, "dataset_name", callback, ud_raw) {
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
        let inputs_val: serde_json::Value = serde_json::from_str(&inputs_str)
            .map_err(|e| SdkError::Validation(format!("inputs_json parse error: {e}")))?;
        let opts_val: serde_json::Value = match opts_str {
            Some(ref s) => serde_json::from_str(s)
                .map_err(|e| SdkError::Validation(format!("opts_json parse error: {e}")))?,
            None => serde_json::Value::Null,
        };
        memory::run_remember(&state, inputs_val, &dataset_str, &opts_val).await
    });
}

/// Store a single memory entry (QA, trace, or feedback) into the session.
///
/// `entry_json` is a discriminated union on `"type"`:
///   `{"type":"qa", "question":"…", "answer":"…", …}`
///   `{"type":"trace", "originFunction":"…", "status":"…", …}`
///   `{"type":"feedback", "qaId":"…", …}`
/// `dataset_name` is the target dataset name (null-terminated UTF-8).
/// `session_id` is the session identifier (null-terminated UTF-8).
/// `opts_json` may be `NULL` or a JSON object with optional `"tenant"` (UUID string).
///
/// Async (D4, R1): callback fires on a tokio worker thread.
///
/// # Safety
/// `sdk`, `entry_json`, `dataset_name`, `session_id` must be valid non-null
/// null-terminated UTF-8 strings.  `opts_json` may be NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cg_sdk_remember_entry(
    sdk: *const CgSdk,
    entry_json: *const c_char,
    dataset_name: *const c_char,
    session_id: *const c_char,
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

    let entry_str = match parse_c_str_or_fire(entry_json, "entry_json", callback, ud_raw) {
        Some(s) => s,
        None => return,
    };
    let dataset_str = match parse_c_str_or_fire(dataset_name, "dataset_name", callback, ud_raw) {
        Some(s) => s,
        None => return,
    };
    let session_str = match parse_c_str_or_fire(session_id, "session_id", callback, ud_raw) {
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
        let entry_val: serde_json::Value = serde_json::from_str(&entry_str)
            .map_err(|e| SdkError::Validation(format!("entry_json parse error: {e}")))?;
        let opts_val: serde_json::Value = match opts_str {
            Some(ref s) => serde_json::from_str(s)
                .map_err(|e| SdkError::Validation(format!("opts_json parse error: {e}")))?,
            None => serde_json::Value::Null,
        };
        memory::run_remember_entry(&state, entry_val, &dataset_str, &session_str, &opts_val).await
    });
}

/// Apply graph improvement based on session feedback.
///
/// `opts_json` is a JSON object with required field `"datasetName"` and optional:
///   `"datasetId"` (UUID string, a dataset the caller already resolved),
///   `"sessionIds"` (string array),
///   `"feedbackAlpha"` (float in (0, 1], default the `improve.feedback_alpha` setting, 0.1), `"tenant"` (UUID string),
///   `"buildGlobalContextIndex"` / `"reviewConflicts"` (bool; omitted follows the `improve.global_context_index` /
///   `improve.review_conflicts` setting, default on; an explicit value wins either way),
///   `"buildTruthSubspace"` (bool, default false: opt in to that stage),
///   `"runInBackground"` (bool, default false: resolve the dataset and validate the options,
///   then return a `running` result at once; wait for the run with
///   [`cg_sdk_wait_for_background_tasks`], closing the handle waits too).
///
/// On success `result_json` is a JSON object:
///   `{"datasetId":…,"datasetName":"…","sessionIds":[…],"stages":[…],
///     "background":bool,"finished":bool,"error":…,"status":"…"}`
///   with one `stages` entry per improve stage, in registry order, each `{"stage":"…","status":"…","reason":…,
///   "error":…,"counts":{…},"durationMs":N,"run":…}`. `run` is the memify run of a completed
///   `feedback_weights`, `persist_session_qa`, `persist_agent_traces` or `global_context_index`
///   stage on an existing dataset (Python's `StageResult.run`, HTTP `/improve`'s shape in camelCase:
///   `status`, `pipelineRunId`, `datasetId`, `datasetName`, `payload`, `dataIngestionInfo`,
///   `dataIds`), else `null`; see `ImproveRun` in `cognee_sdk.h`.
///
/// Async (D4, R1): callback fires on a tokio worker thread.
///
/// # Safety
/// `sdk` must be a valid `CgSdk*` or NULL.  `opts_json` must be a valid
/// non-null null-terminated UTF-8 JSON string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cg_sdk_improve(
    sdk: *const CgSdk,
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

    let opts_str = match parse_c_str_or_fire(opts_json, "opts_json", callback, ud_raw) {
        Some(s) => s,
        None => return,
    };

    let ud = SendUserData(user_data);
    spawn_sdk_op(callback, ud, async move {
        let opts_val: serde_json::Value = serde_json::from_str(&opts_str)
            .map_err(|e| SdkError::Validation(format!("opts_json parse error: {e}")))?;
        memory::run_improve(&state, &opts_val).await
    });
}

/// Wait for the process-wide background tasks — a `runInBackground` improve,
/// a session remember's automatic improve — as Python's
/// `cognee.wait_for_background_tasks()`.
///
/// `opts_json` may be `NULL` or a JSON object with optional
/// `"timeoutSeconds"` (non-negative number): it bounds the wait, and nothing
/// is cancelled when it elapses. On success `result_json` is
/// `{"finished":bool,"pending":N}`; `finished` is `false` only when the
/// timeout elapsed with work still running. The tasks are process-wide, so
/// `sdk` only scopes the call.
///
/// Async (D4, R1): callback fires on a tokio worker thread.
///
/// # Safety
/// `sdk` must be a valid `CgSdk*` or NULL.  `opts_json` may be NULL, else a
/// valid null-terminated UTF-8 JSON string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cg_sdk_wait_for_background_tasks(
    sdk: *const CgSdk,
    opts_json: *const c_char,
    callback: CgSdkResultCallback,
    user_data: *mut std::ffi::c_void,
) {
    if sdk.is_null() {
        crate::error::set_last_error("null pointer: sdk");
        return;
    }
    let ud_raw = user_data as usize;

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
        lifecycle::wait_for_background_tasks(&opts_val).await
    });
}
