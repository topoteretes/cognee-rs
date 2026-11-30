//! Python-facing wrappers for the two retrieval operations:
//! `search` and `recall`.
//!
//! Each function converts Python arguments to `serde_json::Value` via the
//! shared `crate::json` helpers (with `snake_case` → `camelCase` key
//! normalisation so Python callers can pass either style), delegates to the
//! shared async op in `cognee_bindings_common::ops::retrieval`, and converts
//! the result back to a Python object.  The async bridge uses
//! `pyo3_async_runtimes::tokio` (same pattern as `sdk_ops.rs`).
//!
//! The methods are exposed via a separate `#[pymethods]` block on `PyCognee`
//! at the bottom of this file, keeping `sdk.rs` focused on handle construction
//! and lifecycle methods.

use std::sync::Arc;

use cognee_bindings_common::HandleState;
use cognee_bindings_common::ops::retrieval;
use pyo3::prelude::*;

use crate::json::{opts_to_camel_json, serde_to_py};
use crate::sdk::PyCognee;
use crate::sdk_error::sdk_error_to_py;

// ---------------------------------------------------------------------------
// Free functions (called by the `#[pymethods]` impl below).
// ---------------------------------------------------------------------------

/// Async body for `PyCognee.search`.
///
/// `opts` keys are normalised from `snake_case` to `camelCase` before being
/// passed to the shared op (so both `search_type` and `searchType` work).
pub fn py_sdk_search<'py>(
    py: Python<'py>,
    handle: Arc<HandleState>,
    query: String,
    opts: Option<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let opts_json = opts_to_camel_json(opts)?;

    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let result = retrieval::search(&handle, &query, &opts_json)
            .await
            .map_err(sdk_error_to_py)?;
        crate::gil::attach_or_err(|py| serde_to_py(py, &result))
    })
}

/// Async body for `PyCognee.recall`.
///
/// `opts` keys are normalised from `snake_case` to `camelCase` before being
/// passed to the shared op.
pub fn py_sdk_recall<'py>(
    py: Python<'py>,
    handle: Arc<HandleState>,
    query: String,
    opts: Option<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let opts_json = opts_to_camel_json(opts)?;

    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let result = retrieval::recall(&handle, &query, &opts_json)
            .await
            .map_err(sdk_error_to_py)?;
        crate::gil::attach_or_err(|py| serde_to_py(py, &result))
    })
}

// ---------------------------------------------------------------------------
// `#[pymethods]` impl block — wired onto `PyCognee`.
// ---------------------------------------------------------------------------

#[pymethods]
impl PyCognee {
    /// Query the knowledge graph.
    ///
    /// .. code-block:: python
    ///
    ///     result = await cognee.search("What is X?")
    ///     result = await cognee.search("What is X?", {"search_type": "CHUNKS", "top_k": 5})
    ///
    /// Returns a list or dict matching the ``SearchResponse`` shape.
    ///
    /// Supported ``opts`` keys (both ``snake_case`` and ``camelCase`` accepted):
    ///
    /// - ``search_type`` / ``searchType`` — one of the 18 search strategy strings
    ///   (default ``"HYBRID_COMPLETION"``).  An unknown value raises
    ///   ``CogneeValidationError``.
    /// - ``datasets`` — list of dataset name strings to restrict the search
    /// - ``dataset_ids`` / ``datasetIds`` — list of dataset UUID strings
    /// - ``top_k`` / ``topK`` — integer result limit
    /// - ``system_prompt`` / ``systemPrompt`` — override system prompt string
    /// - ``session_id`` / ``sessionId`` — session UUID string
    /// - ``node_type`` / ``nodeType`` — filter by node type string
    /// - ``node_name`` / ``nodeName`` — list of node name strings to filter
    /// - ``node_name_filter_operator`` / ``nodeNameFilterOperator`` — ``"OR"``
    ///   (default) or ``"AND"``: how the ``node_name`` filter combines
    /// - ``only_context`` / ``onlyContext`` — bool; skip the LLM and return
    ///   what it would have received: ``user_prompt`` / ``system_prompt`` (the
    ///   result is the user prompt) for the completion types, else the context
    /// - ``use_combined_context`` / ``useCombinedContext`` — bool
    /// - ``verbose`` — bool
    /// - ``auto_feedback_detection`` / ``autoFeedbackDetection`` — bool
    /// - ``neighborhood_depth`` / ``neighborhoodDepth`` — positive int; graph
    ///   searches rank the triplets this many hops around the nearest hits
    /// - ``neighborhood_seed_top_k`` / ``neighborhoodSeedTopK`` — positive int;
    ///   how many of those hits to expand from, nearest first (default: all)
    /// - ``include_references`` / ``includeReferences`` — bool (default
    ///   ``False``); completion searches (RAG, graph completion) attach
    ///   ``evidence`` (structured references to the chunks / graph nodes and
    ///   edges placed in context, snake_case keys) to the response, and RAG
    ///   text answers gain an ``Evidence:`` block
    /// - ``llm_config`` / ``llmConfig``, ``embedding_config`` /
    ///   ``embeddingConfig`` — dicts of ``llm.*`` / ``embedding.*`` settings
    ///   keyed by their Python names (``llm_model``, ``llm_api_key``,
    ///   ``embedding_dimensions``, ...): the search runs with this LLM and
    ///   embedding model. Each replaces the whole configured section for the
    ///   call (a setting left out takes its default). An embedding model whose
    ///   dimensions differ from the configured one raises
    ///   ``CogneeValidationError``
    /// - ``code_query`` / ``codeQuery`` — with ``search_type="CODE"`` only: the
    ///   code-graph operation and its snake_case arguments, e.g.
    ///   ``{"operation": "neighbors", "name": "create_order"}``; a refused
    ///   operation or argument raises ``CogneeValidationError`` naming its
    ///   ``error_code``
    ///
    /// ``userId`` / ``user_id`` in opts is ignored; the owner is always taken
    /// from the handle so dataset-name resolution works correctly.
    #[pyo3(signature = (query, opts=None))]
    fn search<'py>(
        &self,
        py: Python<'py>,
        query: String,
        opts: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        py_sdk_search(py, Arc::clone(&self.inner), query, opts)
    }

    /// Recall from memory using the session-aware routing pipeline.
    ///
    /// .. code-block:: python
    ///
    ///     result = await cognee.recall("What did we discuss about X?")
    ///     print(result["items"], result["autoRouted"])
    ///
    /// Returns a dict with keys:
    ///
    /// - ``items`` — list of recall result objects
    /// - ``searchTypeUsed`` — ``None`` or the SCREAMING_SNAKE_CASE search type string
    /// - ``autoRouted`` — bool indicating whether auto-routing was used
    /// - ``searchResponse`` — ``None`` or the raw ``SearchResponse`` value
    /// - ``normalizedResults`` — typed entries (kind, text, score, metadata, raw)
    ///   for the graph and code items, in order
    ///
    /// Supported ``opts`` keys (both ``snake_case`` and ``camelCase`` accepted):
    ///
    /// - ``search_type`` / ``searchType`` — force a specific search type
    /// - ``datasets`` — list of dataset name strings
    /// - ``top_k`` / ``topK`` — integer (default ``10``)
    /// - ``auto_route`` / ``autoRoute`` — bool (default ``False``)
    /// - ``session_id`` / ``sessionId`` — session UUID string
    /// - ``scope`` — ``str`` or ``list[str]``:
    ///   ``"auto"`` | ``"graph"`` | ``"session"`` | ``"session_first"`` |
    ///   ``"session_context"`` | ``"trace"`` | ``"code"`` | ``"all"``
    ///   (``"graph_context"`` is a deprecated alias of ``"graph"``; ``"code"``
    ///   is never implied by ``"auto"`` or ``"all"``; ``"tools"`` is an
    ///   accepted name that raises ``CogneeValidationError`` as not supported
    ///   yet)
    /// - ``neighborhood_depth`` / ``neighborhoodDepth``,
    ///   ``neighborhood_seed_top_k`` / ``neighborhoodSeedTopK``,
    ///   ``include_references`` / ``includeReferences`` — as for ``search``
    ///   (references land in each normalized result's ``metadata.evidence``)
    /// - ``context_profile`` / ``contextProfile`` — the profile the
    ///   ``"session_context"`` scope renders: ``"qa"`` (default) or ``"agent"``
    /// - ``record_context_usage`` / ``recordContextUsage`` — bool (default
    ///   ``False``): stamp the guidance ``"session_context"`` returns as used
    ///   and archive the unused agent guidance it hides; only your own
    ///   session is written
    /// - ``tools_trigger`` / ``toolsTrigger`` — ``"always"`` (default) or
    ///   ``"on_empty"``; anything else raises ``CogneeValidationError``. No
    ///   effect until the ``"tools"`` scope exists
    /// - ``node_type`` / ``nodeType``, ``node_name`` / ``nodeName``,
    ///   ``node_name_filter_operator`` / ``nodeNameFilterOperator``,
    ///   ``verbose`` — as for ``search``; they apply to the graph source, which
    ///   then routes only to search types that honour the node scope
    /// - ``llm_config`` / ``llmConfig``, ``embedding_config`` /
    ///   ``embeddingConfig`` — as for ``search``; the whole recall runs with
    ///   them, routing included (an LLM without a key answers completion
    ///   types with context only)
    /// - ``code_query`` / ``codeQuery`` — the operation the ``"code"`` scope
    ///   runs, as for ``search``; only valid when ``scope`` includes
    ///   ``"code"``. Its facts are items with ``source == "code"``; a seed the
    ///   code graph cannot resolve contributes nothing
    #[pyo3(signature = (query, opts=None))]
    fn recall<'py>(
        &self,
        py: Python<'py>,
        query: String,
        opts: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        py_sdk_recall(py, Arc::clone(&self.inner), query, opts)
    }
}
