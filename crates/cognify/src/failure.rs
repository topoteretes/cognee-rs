//! Failure handling vocabulary for the cognify pipeline.
//!
//! A stage that cannot process one chunk or one data item no longer aborts the
//! whole batch by propagating. It *records* what failed — which stage, which
//! file, which chunk, and why — into a [`FailureReport`] that rides along every
//! stage output to the run result. Whether the run then errors is a separate
//! decision, made once at the end of the run from the two configured axes.
//!
//! Two independent axes control it (see `docs/configuration.md`):
//!
//! * [`FailureStop`] — *when to stop*: [`FailureStop::FailFast`] (default) stops
//!   scheduling further work at the first stage-level failure;
//!   [`FailureStop::RunToEnd`] keeps going and decides at the end.
//! * [`RollbackScope`] — *what to sweep*: [`RollbackScope::WholeRun`],
//!   [`RollbackScope::FailedItems`], or — in code only, never from the
//!   environment — [`RollbackScope::Nothing`]. Unset, a cognify config uses
//!   `FailedItems` with `incremental_loading` and `WholeRun` without it
//!   ([`crate::CognifyConfig::effective_rollback_scope`], SDK-1694 D4).
//!
//! The default pair is Python's default behaviour in both execution and end
//! state: stop at the first failure, keep the documents the run completed
//! before it stopped, as Python's per-item rollback keeps the items it
//! stamped, and error the run, as Python's `run_tasks` does whenever a data
//! item errored.
//!
//! Failure policy is a property of the stage, not a user choice — with one
//! exception. Summarization failures are fatal by default (Python parity) and
//! become tolerated when
//! [`FailurePolicy::tolerate_summarization_failures`] is set. That flag governs
//! **fatality only**: summarization failures are *always* collected rather than
//! propagated, so the reported list is complete and no already-paid-for summary
//! is discarded.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Axis 1 — when a run stops scheduling further work.
///
/// Python's counterpart is the `RAISE_INCREMENTAL_LOADING_ERRORS` environment
/// variable (`run_tasks_data_item.py`, default `true`). Python runs one
/// per-item task chain per data item (`run_tasks.py`, at most
/// `data_per_batch` at once). With the flag set, an item's error re-raises out
/// of the `asyncio.gather` over the items: `run_tasks` cancels the items
/// still running and rolls back. Unset, the item's handler records the error
/// in its result, every item runs, and `run_tasks` raises afterwards because
/// one errored. Either way the run errors, and with `incremental_loading` the
/// rollback handler keeps the items the run had already stamped complete
/// (`cognify/rollback.py` `_kept_data_ids`) — the flag chooses *when to
/// stop*, and with it how many items finish first, never *what a finished
/// item keeps*, which is exactly this axis. The
/// `cognify.raise_incremental_loading_errors` setting binds that variable, so
/// one `.env` configures both SDKs identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FailureStop {
    /// Stop scheduling further work in the failing stage once a failure has
    /// been recorded. The survivors still travel down the rest of the pipeline
    /// — a later stage never aborts merely because an earlier one recorded a
    /// failure, or the files that did complete could never be persisted at all.
    ///
    /// The stop is not instantaneous, and it is not per file. The LLM stages —
    /// graph extraction and summarization — each run every chunk through one
    /// stream capped by `max_parallel_extractions`: after the first failure
    /// they dispatch nothing new, and the calls already in flight finish and
    /// are collected, failures included. So up to `max_parallel_extractions`
    /// calls can still be paid for after the failure. A graph backend is the
    /// exception: it is handed `chunks_per_batch` chunks per call and stops at
    /// the end of the failing call. This is an upper bound on wasted spend, not
    /// a promise of none; `docs/configuration.md` has the per-stage table.
    #[default]
    FailFast,

    /// Continue past failures, collecting them, and decide at the end. Costs a
    /// full run's worth of LLM calls but produces the complete failure list.
    RunToEnd,
}

impl FailureStop {
    /// The stop mode for Python's `RAISE_INCREMENTAL_LOADING_ERRORS` boolean
    /// (`cognify.raise_incremental_loading_errors`). Its polarity is inverted
    /// relative to the variant names: raising on the first error *is* stopping
    /// early.
    #[must_use]
    pub fn from_raise_errors(raise: bool) -> Self {
        if raise {
            Self::FailFast
        } else {
            Self::RunToEnd
        }
    }
}

/// Axis 2 — what a failed run removes.
///
/// Read twice: during the run for its execution consequences — most visibly
/// the abort-time partition of [`FailureStop::FailFast`] +
/// [`RollbackScope::FailedItems`] — and at the end by [`crate::rollback`],
/// which turns it into the scope handed to the sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RollbackScope {
    /// Remove everything this run created. The enum's default (and
    /// [`FailurePolicy::default`]'s); a cognify config left unset resolves
    /// to it only without `incremental_loading`
    /// ([`crate::CognifyConfig::effective_rollback_scope`]).
    #[default]
    WholeRun,

    /// Remove only the contributions of the files that failed; keep and mark
    /// the rest — Python's per-item rollback (`cognify/rollback.py`).
    ///
    /// Each document is saved as soon as all its results are in and, with
    /// `incremental_loading`, marked complete right after (SDK-1694 O5b), so a
    /// completed document survives whatever happens to the run afterwards:
    ///
    /// * **No item failed**: the run completes and returns `Ok`.
    /// * **An item failed**, a save outside a document failed, or the run was
    ///   cancelled: the run returns an error ([`FailureReport::is_fatal`]), as
    ///   Python's `run_tasks` raises whenever a data item errored, and
    ///   [`crate::rollback`] sweeps everything the run wrote *except* the
    ///   documents it completed, as Python's rollback keeps the items its
    ///   failed run stamped. Before O5b this swept the whole run whenever the
    ///   run failed, and a run below
    ///   [`FailurePolicy::chunk_failure_ratio_threshold`] returned `Ok`; the
    ///   threshold no longer decides anything. A caller who wants the pre-run
    ///   state back after a failure selects [`Self::WholeRun`].
    ///
    /// A failed save of one document fails that document only
    /// ([`FailureStage::Persistence`]). Without `incremental_loading` nothing
    /// is marked, so a completed document is still kept, but the next run
    /// processes it again.
    FailedItems,

    /// Remove nothing: whatever the run wrote before it failed stays.
    ///
    /// After a stop (a `FailFast` failure, or a failed save) the document
    /// stage saves nothing more: the documents saved before the stop keep
    /// their artifacts and get no completion marker, and the complete
    /// documents waiting behind the stop are discarded. A run that fails marks
    /// nothing, so the next run processes every item again.
    ///
    /// A library-level escape hatch, and deliberately **not selectable from
    /// configuration** — the config parser has no spelling for it — because
    /// what it leaves behind is not cleaned up by a retry. A run that wrote
    /// graph edges and died before the vector stage keeps those edges. The
    /// completion marker is unset, so a retry processes the item again, but
    /// [`crate::graph_integration::retrieve_existing_edges`] finds the
    /// orphaned edges and [`crate::graph_integration::Expansion::split_existing_edges`]
    /// turns them into claims: the retry records its ownership of them and
    /// does not write them again. Setting `incremental_loading = false` does
    /// not help either — that dedup filter is not the incremental one. Since
    /// edges are no longer embedded (SDK-2041, Python SDK-1613) a claimed edge
    /// misses no vector of its own: search ranks it by its endpoints' vectors.
    /// [`Self::WholeRun`] and [`Self::FailedItems`] both converge on a retry,
    /// because both remove the half-written artifacts first; this is the only
    /// scope that does not.
    Nothing,
}

impl RollbackScope {
    /// Parse the `cognify.rollback_scope` setting
    /// (`COGNEE_COGNIFY_ROLLBACK_SCOPE`).
    ///
    /// Prefixed and namespaced because this axis has no Python setting: Python
    /// keeps the items its failed run stamped complete when
    /// `incremental_loading` is on (`failed_items`) and rolls back the whole
    /// run when it is off (`whole_run`), so the name should read as a Rust
    /// extension rather than a parity feature.
    ///
    /// [`Self::Nothing`] has no spelling here on purpose: it is the one scope
    /// whose leftovers no retry can repair, so no deployment should be able to
    /// select it through configuration. `nothing` / `none` are rejected like
    /// any other unknown value, leaving the caller's default in place; a
    /// caller that really wants it asks for it in code, through
    /// [`crate::CognifyConfig::with_rollback_scope`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "whole_run" | "wholerun" | "run" => Some(Self::WholeRun),
            "failed_items" | "faileditems" | "items" => Some(Self::FailedItems),
            _ => None,
        }
    }
}

/// Which stage produced a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureStage {
    /// Reading or chunking a data item. Failure unit is the file.
    Chunking,
    /// LLM graph extraction. Failure unit is the chunk.
    GraphExtraction,
    /// LLM summarization. Failure unit is the chunk; fatality is configurable.
    Summarization,
    /// Loading a code repository's graph on the CODE_REPO route (SDK-1053).
    /// Failure unit is the repo item, as in Python's per-item run
    /// (`run_tasks_data_item.py`).
    CodeGraph,
    /// Saving one document — its ledger rows, graph writes, vector points or
    /// edge evidence (SDK-1694 O5b). Failure unit is the document, as an
    /// item's `add_data_points` fails its own item in Python. Recorded only
    /// under [`RollbackScope::FailedItems`]; every other scope fails the run
    /// on a failed save. Not charged to the chunk failure ratio, as a
    /// chunking failure is not.
    Persistence,
}

impl fmt::Display for FailureStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            FailureStage::Chunking => "chunking",
            FailureStage::GraphExtraction => "graph extraction",
            FailureStage::Summarization => "summarization",
            FailureStage::CodeGraph => "code graph",
            FailureStage::Persistence => "persistence",
        };
        f.write_str(name)
    }
}

/// One recorded failure: which stage, which file, which chunk, what error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageFailure {
    /// The stage that produced it.
    pub stage: FailureStage,

    /// The data item (file) it belongs to — `Document.base.id`, which equals
    /// `Document.data_id` and `Data.id`.
    pub data_id: Uuid,

    /// The chunk it belongs to. `None` for file-unit failures (chunking).
    pub chunk_id: Option<Uuid>,

    /// The rendered error. Rendered rather than typed because the report is
    /// carried through stage outputs and serialised to the caller.
    pub error: String,

    /// Whether this failure makes its data item fail. `false` only for
    /// tolerated summarization failures, which are recorded and reported but
    /// count toward nothing.
    pub fails_item: bool,
}

impl fmt::Display for StageFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.chunk_id {
            Some(chunk_id) => write!(
                f,
                "{} failed for data {} chunk {}: {}",
                self.stage, self.data_id, chunk_id, self.error
            ),
            None => write!(
                f,
                "{} failed for data {}: {}",
                self.stage, self.data_id, self.error
            ),
        }
    }
}

/// Everything a run learned about what went wrong.
///
/// The entry list is capped (a 100 000-chunk disaster must not become a
/// 100 000-line error message), but every counter and every id set is not: the
/// sweep selects by file, so truncating [`Self::failed_items`] would silently
/// under-sweep.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureReport {
    entries: Vec<StageFailure>,
    total: usize,
    failed_items: BTreeSet<Uuid>,
    unreached_items: BTreeSet<Uuid>,
    /// The distinct chunks at least one of whose failures fails its item — the
    /// numerator of [`Self::chunk_failure_ratio`].
    ///
    /// A **set**, not a counter, because one chunk can fail more than once: two
    /// stages both work the same chunk, so a chunk whose graph extraction *and*
    /// whose summarization failed produces two entries carrying the same
    /// `chunk_id`. Counting failures there would charge one chunk twice and
    /// hand `chunk_failure_ratio` a numerator that can exceed
    /// [`Self::total_chunks`] — enough, on its own, to escalate a run that is
    /// under the configured threshold into a fatal one.
    ///
    /// This changed the serialized shape of the field, from a number to an
    /// array of uuids, and **no compatibility shim accepts the old form**. A
    /// legacy `"failed_chunks": 1` carries no chunk ids, so it cannot populate
    /// the set; a deserializer that took it would produce a report whose ratio
    /// reads correctly but whose set cannot be unioned by [`Self::absorb`] —
    /// silently reintroducing the very miscount above, in the one direction
    /// (undercount) that hides a fatal run rather than inventing one. A hard
    /// failure on a stale payload is the better error. Nothing in this
    /// workspace serialises a report — [`crate::rollback`] writes the
    /// `run_info` row as a hand-built object carrying the *derived* ratio —
    /// so this reaches only an external caller who persisted one itself.
    failed_chunks: BTreeSet<Uuid>,
    summarization_failures: usize,
    total_chunks: usize,
    total_items: usize,
    cap: usize,
    /// At least one recorded failure was an exhausted LLM budget (HTTP 402,
    /// [`crate::CognifyError::PaymentRequired`]). The entries render their
    /// errors as text, so the typed signal is kept here for callers that
    /// stop on it — the improve orchestrator (Python's
    /// `StageResult.budget_exhausted`).
    #[serde(default)]
    budget_exhausted: bool,
    /// The first recorded failure that was a collection of another vector
    /// length ([`crate::CognifyError::CollectionVectorLengthMismatch`]). Kept
    /// typed for the same reason as [`Self::budget_exhausted`]: the HTTP
    /// layer answers it with 409 and its remediation, as Python's global
    /// handler answers the item's own `CollectionVectorLengthMismatchError`.
    ///
    /// Intentionally, a recorded mismatch takes precedence over the run's
    /// first failure cause. A [`crate::CognifyError::RunFailed`] whose report
    /// carries one answers as the mismatch
    /// ([`crate::CognifyError::collection_length_mismatch`],
    /// `ApiError::from_cognify`) even when another item failed first for
    /// another reason: it is the failure the caller has to act on, since no
    /// re-run succeeds until the setting or the collection changes. Reports
    /// merged by [`Self::absorb`] keep the first mismatch either recorded, and
    /// a caller running several datasets (the HTTP cognify and remember
    /// routes) answers the first dataset's mismatch in place of the other
    /// datasets' failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collection_length_mismatch: Option<cognee_vector::CollectionVectorLengthMismatch>,
    /// Items a cognify route outside the standard stages took on — the code
    /// repo items [`crate::tasks::run_code_routes`] loaded or failed. They
    /// never become documents, so the chunking stage adds them to the
    /// denominator it records: a repo item that loaded is a survivor, and a
    /// run whose only standard item failed is then not "no survivors".
    #[serde(default)]
    routed_items: usize,
    /// What became of each data item of the run, in input order — set only on
    /// the report a [`crate::CognifyError::RunFailed`] carries, once the run's
    /// rollback is done (SDK-1694 O8). A run that ends `Ok` carries the list
    /// on [`crate::CognifyResult::items`] instead. See
    /// [`Self::item_outcomes`].
    #[serde(default)]
    item_outcomes: Vec<crate::pipeline::ItemOutcome>,
}

impl Default for FailureReport {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            total: 0,
            failed_items: BTreeSet::new(),
            unreached_items: BTreeSet::new(),
            failed_chunks: BTreeSet::new(),
            summarization_failures: 0,
            total_chunks: 0,
            total_items: 0,
            cap: FailurePolicy::DEFAULT_REPORT_CAP,
            budget_exhausted: false,
            collection_length_mismatch: None,
            routed_items: 0,
            item_outcomes: Vec::new(),
        }
    }
}

impl FailureReport {
    /// An empty report that will honour `policy`'s entry cap.
    ///
    /// The cap travels with the report so every downstream stage pushes under
    /// the same bound without re-reading configuration.
    pub fn with_policy(policy: &FailurePolicy) -> Self {
        Self {
            cap: policy.report_cap,
            ..Self::default()
        }
    }

    /// Record one failure.
    ///
    /// The single mutation point, so the counters cannot drift from the entry
    /// list: it always bumps [`Self::total`], and only appends to the capped
    /// entry list while there is room.
    pub fn record(&mut self, failure: StageFailure) {
        self.total += 1;
        if failure.stage == FailureStage::Summarization {
            self.summarization_failures += 1;
        }
        if failure.fails_item {
            self.failed_items.insert(failure.data_id);
            // A file that failed is no longer "unreached" — a chunk of it was
            // attempted.
            self.unreached_items.remove(&failure.data_id);
            if let Some(chunk_id) = failure.chunk_id {
                self.failed_chunks.insert(chunk_id);
            }
        }
        if self.entries.len() < self.cap {
            self.entries.push(failure);
        }
    }

    /// Record one failure caused by `error`, noting an exhausted LLM budget
    /// and a collection of another vector length.
    ///
    /// [`Self::record`] for a site that still holds the typed error: the
    /// entry keeps only its rendering, so the typed signals are lifted onto
    /// the report before they are lost.
    pub fn record_error(&mut self, failure: StageFailure, error: &crate::CognifyError) {
        if error.is_budget_exhausted() {
            self.budget_exhausted = true;
        }
        if self.collection_length_mismatch.is_none() {
            self.collection_length_mismatch = error.collection_length_mismatch().cloned();
        }
        self.record(failure);
    }

    /// Whether any recorded failure was an exhausted LLM budget.
    pub fn budget_exhausted(&self) -> bool {
        self.budget_exhausted
    }

    /// The first recorded failure that was a collection of another vector
    /// length, if any (Python's `CollectionVectorLengthMismatchError`).
    pub fn collection_length_mismatch(
        &self,
    ) -> Option<&cognee_vector::CollectionVectorLengthMismatch> {
        self.collection_length_mismatch.as_ref()
    }

    /// Drop from the ratio numerator every chunk outside `keep`.
    ///
    /// For a report collected by a branch that ran **concurrently** with the
    /// branch that decides which chunks survive. Summarization works the full
    /// chunk list, so it can fail a chunk of a file graph extraction has just
    /// abandoned; counting that chunk would push
    /// [`Self::chunk_failure_ratio`] up on behalf of work the run has already
    /// given up on, and under [`RollbackScope::FailedItems`] the ratio is what
    /// decides whether the run is fatal. Sequentially this could not happen —
    /// summarization only ever saw the surviving chunks — so applying this
    /// before [`Self::absorb`] is what keeps the fused stage's fatality
    /// decision identical to the sequential one.
    ///
    /// Only the numerator is scoped. The entry stays in the list and the file
    /// stays in [`Self::failed_items`]: the failure really did happen and is
    /// worth reporting, and the file is outstanding either way — `is_fatal`'s
    /// survival backstop subtracts `failed_items` and `unreached_items`
    /// *together*, so moving an id between them changes nothing there.
    pub fn retain_failed_chunks(&mut self, keep: &BTreeSet<Uuid>) {
        self.failed_chunks.retain(|id| keep.contains(id));
    }

    /// Note that `data_id`'s work was never attempted, because an earlier
    /// failure stopped the run first. Unreached files are not failures — they
    /// are simply redone by the next run — but they must not be marked
    /// complete either.
    pub fn mark_unreached(&mut self, data_id: Uuid) {
        if self.failed_items.contains(&data_id) {
            return;
        }
        self.unreached_items.insert(data_id);
    }

    /// Fold a **sibling** report into this one.
    ///
    /// For stages that ran concurrently over the same input and therefore each
    /// collected their own failures — see
    /// [`make_extract_graph_and_summarize_task`](crate::tasks::make_extract_graph_and_summarize_task).
    /// Going through [`Self::record`] entry by entry would be wrong twice over:
    /// the entry list is capped, so a sibling that overflowed the cap would
    /// silently shrink [`Self::total`], and re-recording would re-derive
    /// counters the sibling has already computed.
    ///
    /// # The sibling must be independent
    ///
    /// `other` must have been built fresh (`with_policy`) rather than cloned
    /// from this report: the two *counters* here are added, so a shared history
    /// would be counted twice. The concurrent stage gives each branch its own
    /// empty report for exactly this reason.
    ///
    /// # What is added and what is unioned
    ///
    /// Only [`Self::total`] and [`Self::summarization_failures`] are sums —
    /// they count failures, and two failures are two failures even on one
    /// chunk. Every id set is unioned, which is what keeps the merge honest
    /// where the branches overlap: both work the *same* chunks, so a chunk that
    /// failed extraction and also failed summarization appears on both sides,
    /// and adding [`Self::failed_chunks`] would charge it twice and hand
    /// [`Self::chunk_failure_ratio`] a numerator that can exceed
    /// [`Self::total_chunks`].
    ///
    /// `failed_items` wins over `unreached_items` on both sides afterwards —
    /// the same precedence [`Self::mark_unreached`] applies, so a file one
    /// branch left undispatched and the other actually failed ends up a
    /// failure.
    ///
    /// [`Self::note_totals`] values are taken from `other` only where this
    /// report has none, since they are per-run denominators, not sums.
    pub fn absorb(&mut self, other: &FailureReport) {
        self.total += other.total;
        self.summarization_failures += other.summarization_failures;
        self.routed_items += other.routed_items;
        self.budget_exhausted |= other.budget_exhausted;
        if self.collection_length_mismatch.is_none() {
            self.collection_length_mismatch = other.collection_length_mismatch.clone();
        }
        // Unioned, not added: the two branches work the same chunks, so the
        // same `chunk_id` can appear on both sides.
        self.failed_chunks
            .extend(other.failed_chunks.iter().copied());
        self.failed_items.extend(other.failed_items.iter().copied());
        self.unreached_items
            .extend(other.unreached_items.iter().copied());
        self.unreached_items
            .retain(|id| !self.failed_items.contains(id));
        // The cap is this report's, so the merged entry list stays inside the
        // single bound the run was configured with. `truncated()` still reports
        // the difference honestly because `total` was summed above.
        let room = self.cap.saturating_sub(self.entries.len());
        self.entries
            .extend(other.entries.iter().take(room).cloned());
        if self.total_items == 0 {
            self.total_items = other.total_items;
        }
        if self.total_chunks == 0 {
            self.total_chunks = other.total_chunks;
        }
    }

    /// Record the denominators of the failure ratio, once per run, from the
    /// only stage that knows both counts.
    pub fn note_totals(&mut self, items: usize, chunks: usize) {
        self.total_items = items;
        self.total_chunks = chunks;
    }

    /// Note `count` more items handled by a non-standard cognify route (see
    /// [`Self::routed_items`]).
    pub fn note_routed_items(&mut self, count: usize) {
        self.routed_items += count;
    }

    /// How many items a non-standard cognify route took on, loaded or
    /// failed. Already included in [`Self::total_items`] once the chunking
    /// stage has recorded the totals.
    pub fn routed_items(&self) -> usize {
        self.routed_items
    }

    /// What became of each data item of an errored run, in input order:
    /// completed (kept), already completed by an earlier run, failed,
    /// unreached, or discarded with the run.
    ///
    /// Set by [`crate::cognify`] on the report of the
    /// [`crate::CognifyError::RunFailed`] it returns, after the rollback, so
    /// [`crate::ItemStatus::Completed`] names only documents the run kept.
    /// Empty on every other report, including
    /// [`crate::CognifyResult::failures`] (read
    /// [`crate::CognifyResult::items`] there).
    pub fn item_outcomes(&self) -> &[crate::pipeline::ItemOutcome] {
        &self.item_outcomes
    }

    /// Attach the run's per-item outcome (see [`Self::item_outcomes`]).
    pub(crate) fn set_item_outcomes(&mut self, outcomes: Vec<crate::pipeline::ItemOutcome>) {
        self.item_outcomes = outcomes;
    }

    /// `true` when nothing failed and nothing was left unreached.
    pub fn is_empty(&self) -> bool {
        self.total == 0 && self.unreached_items.is_empty()
    }

    /// The recorded failures, capped at the configured report cap.
    pub fn entries(&self) -> &[StageFailure] {
        &self.entries
    }

    /// How many failures happened in total, cap or no cap.
    pub fn total(&self) -> usize {
        self.total
    }

    /// How many failures the cap kept out of [`Self::entries`].
    pub fn truncated(&self) -> usize {
        self.total.saturating_sub(self.entries.len())
    }

    /// The data items at least one of whose failures fails the item. Never
    /// capped — a later sweep selects by exactly this set.
    pub fn failed_items(&self) -> &BTreeSet<Uuid> {
        &self.failed_items
    }

    /// The data items whose work was never attempted. Never capped.
    pub fn unreached_items(&self) -> &BTreeSet<Uuid> {
        &self.unreached_items
    }

    /// How many summarization failures were recorded, tolerated or not. Kept
    /// separate because tolerated ones count toward nothing else.
    pub fn summarization_failures(&self) -> usize {
        self.summarization_failures
    }

    /// Total items the run started with, as reported by the chunking stage.
    pub fn total_items(&self) -> usize {
        self.total_items
    }

    /// Total chunks the run produced, as reported by the chunking stage.
    pub fn total_chunks(&self) -> usize {
        self.total_chunks
    }

    /// Item-failing chunk failures over the run's chunk count.
    ///
    /// Distinct chunks, not failures — see [`Self::failed_chunks`]. A
    /// *tolerated* summarization failure is excluded, because
    /// `tolerate_summarization_failures` clears `fails_item` and only an
    /// item-failing entry reaches the set; an untolerated one is **not**,
    /// and `tolerate_summarization_failures` is off by default, so
    /// summarization ordinarily does move this ratio. (An earlier version of
    /// this comment said summarization was "excluded by construction", which
    /// was true of neither default.) The ratio only gates the `FailedItems`
    /// scope. `0.0` when the run produced no chunks.
    pub fn chunk_failure_ratio(&self) -> f64 {
        if self.total_chunks == 0 {
            return 0.0;
        }
        self.failed_chunks.len() as f64 / self.total_chunks as f64
    }

    /// Whether this report makes the run fail, under `policy`: whenever any
    /// item failed, under every scope.
    ///
    /// * No failed item — only tolerated summarization failures, legacy
    ///   binary rows classification skipped as unreached
    ///   ([`cognee_models::is_legacy_binary_row`]), or nothing at all — is
    ///   never fatal. (A `FailFast` stop leaves items
    ///   unreached only together with the failed item that stopped it.)
    /// * `WholeRun` and `Nothing` sweep everything or knowingly leave an
    ///   incomplete dataset, so neither can honestly report success.
    /// * `FailedItems` errors too, as Python's `run_tasks` raises
    ///   `PipelineRunFailedError` whenever a data item errored ("If any data
    ///   item could not be processed propagate error") — and its rollback
    ///   still keeps the items the run completed, which `crate::rollback`
    ///   does here. Before the SDK-1694 O5b review a `FailedItems` run below
    ///   [`FailurePolicy::chunk_failure_ratio_threshold`] returned `Ok`, so a
    ///   re-run that stopped at the same bad document again reported success
    ///   every time. The ratio is still reported ([`Self::chunk_failure_ratio`])
    ///   but no longer decides anything; Python has no such threshold.
    pub fn is_fatal(&self, _policy: &FailurePolicy) -> bool {
        // Every scope is fatal on a failed item; the policy stays in the
        // signature so callers keep judging a report under their policy.
        !self.failed_items.is_empty()
    }
}

impl fmt::Display for FailureReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} failure(s) ({} shown, {} omitted)",
            self.total,
            self.entries.len(),
            self.truncated()
        )?;
        for entry in &self.entries {
            write!(f, "; {entry}")?;
        }
        if !self.unreached_items.is_empty() {
            write!(
                f,
                "; {} item(s) never attempted",
                self.unreached_items.len()
            )?;
        }
        Ok(())
    }
}

/// The two axes plus the knobs that qualify them, resolved from
/// [`crate::CognifyConfig`] once per run.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FailurePolicy {
    /// Axis 1 — when to stop.
    pub stop: FailureStop,

    /// Axis 2 — what to sweep.
    pub scope: RollbackScope,

    /// Whether a summarization failure leaves its data item intact. Collection
    /// is unconditional either way; this governs fatality only.
    pub tolerate_summarization_failures: bool,

    /// Kept for configuration compatibility; decides nothing since the
    /// SDK-1694 O5b review ([`FailureReport::is_fatal`] fails a run on any
    /// failed item, as Python does). It used to let a `FailedItems` run with
    /// few failed chunks complete.
    pub chunk_failure_ratio_threshold: f64,

    /// How many individual failures the report lists before it starts counting
    /// them only in the total.
    pub report_cap: usize,
}

impl FailurePolicy {
    /// Default share of failed chunks a `FailedItems` run tolerates.
    pub const DEFAULT_CHUNK_FAILURE_RATIO_THRESHOLD: f64 = 0.05;

    /// Default number of failures the report lists individually.
    pub const DEFAULT_REPORT_CAP: usize = 100;
}

impl Default for FailurePolicy {
    fn default() -> Self {
        Self {
            stop: FailureStop::default(),
            scope: RollbackScope::default(),
            tolerate_summarization_failures: false,
            chunk_failure_ratio_threshold: Self::DEFAULT_CHUNK_FAILURE_RATIO_THRESHOLD,
            report_cap: Self::DEFAULT_REPORT_CAP,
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

    fn item_failure(stage: FailureStage, data_id: Uuid, chunk_id: Option<Uuid>) -> StageFailure {
        StageFailure {
            stage,
            data_id,
            chunk_id,
            error: "boom".to_string(),
            fails_item: true,
        }
    }

    /// Every stage renders as prose, because a `StageFailure` is read by a
    /// user in an error message. Exhaustive on purpose: a new variant added
    /// without a `Display` arm would not compile, but one added with a
    /// copy-pasted arm would, and the report would then mislabel it.
    #[test]
    fn every_stage_renders_its_own_name() {
        let names = [
            (FailureStage::Chunking, "chunking"),
            (FailureStage::GraphExtraction, "graph extraction"),
            (FailureStage::Summarization, "summarization"),
            (FailureStage::CodeGraph, "code graph"),
            (FailureStage::Persistence, "persistence"),
        ];
        for (stage, expected) in names {
            assert_eq!(stage.to_string(), expected);
        }
    }

    #[test]
    fn record_caps_entries_but_never_the_totals() {
        let policy = FailurePolicy {
            report_cap: 2,
            ..FailurePolicy::default()
        };
        let mut report = FailureReport::with_policy(&policy);
        for _ in 0..5 {
            report.record(item_failure(
                FailureStage::GraphExtraction,
                Uuid::new_v4(),
                Some(Uuid::new_v4()),
            ));
        }

        assert_eq!(report.entries().len(), 2, "the entry list honours the cap");
        assert_eq!(report.total(), 5);
        assert_eq!(report.truncated(), 3);
        assert_eq!(
            report.failed_items().len(),
            5,
            "the failed-item set is never capped — a sweep selects by it"
        );
    }

    #[test]
    fn tolerated_summarization_failures_stay_out_of_every_denominator() {
        let mut report = FailureReport::default();
        report.note_totals(3, 60);
        for _ in 0..3 {
            report.record(StageFailure {
                stage: FailureStage::Summarization,
                data_id: Uuid::new_v4(),
                chunk_id: Some(Uuid::new_v4()),
                error: "429".to_string(),
                fails_item: false,
            });
        }

        assert_eq!(report.total(), 3, "they are still reported");
        assert_eq!(report.summarization_failures(), 3);
        assert!(report.failed_items().is_empty());
        assert_eq!(report.chunk_failure_ratio(), 0.0);
        assert!(!report.is_fatal(&FailurePolicy::default()));
    }

    #[test]
    fn untolerated_summarization_failures_fail_their_item() {
        let mut report = FailureReport::default();
        report.note_totals(3, 60);
        let data_id = Uuid::new_v4();
        report.record(StageFailure {
            stage: FailureStage::Summarization,
            data_id,
            chunk_id: Some(Uuid::new_v4()),
            error: "429".to_string(),
            fails_item: true,
        });

        assert_eq!(report.summarization_failures(), 1);
        assert_eq!(
            report.failed_items().iter().copied().collect::<Vec<_>>(),
            [data_id]
        );
        assert!(report.is_fatal(&FailurePolicy::default()));
    }

    #[test]
    fn chunk_failure_ratio_is_chunks_over_chunks() {
        let mut report = FailureReport::default();
        report.note_totals(10, 60);
        for _ in 0..3 {
            report.record(item_failure(
                FailureStage::GraphExtraction,
                Uuid::new_v4(),
                Some(Uuid::new_v4()),
            ));
        }
        assert!((report.chunk_failure_ratio() - 0.05).abs() < f64::EPSILON);

        let empty = FailureReport::default();
        assert_eq!(
            empty.chunk_failure_ratio(),
            0.0,
            "no chunks means no division"
        );
    }

    /// Python's flag is a boolean whose `true` means *stop early*, so the
    /// polarity is inverted relative to our variant names. Getting this
    /// backwards would silently turn every default run into a run-to-end.
    #[test]
    fn python_raise_flag_maps_onto_the_stop_axis() {
        assert_eq!(
            FailureStop::from_raise_errors(true),
            FailureStop::FailFast,
            "raising on the first error is stopping early"
        );
        assert_eq!(
            FailureStop::from_raise_errors(false),
            FailureStop::RunToEnd,
            "not raising means every item still runs"
        );
        // Parsing the env spelling (and ignoring an unrecognised one, which
        // keeps this default) is the config section's job:
        // `cognify.raise_incremental_loading_errors` is a `StrictBool`.
    }

    /// The default must equal Python's default, or a shared `.env` that sets
    /// nothing would still behave differently in the two SDKs.
    #[test]
    fn the_stop_default_matches_pythons_unset_default() {
        // Python: `os.getenv("RAISE_INCREMENTAL_LOADING_ERRORS", "true")`.
        assert_eq!(FailureStop::from_raise_errors(true), FailureStop::default());
    }

    #[test]
    fn rollback_scope_env_values_parse() {
        assert_eq!(
            RollbackScope::parse("whole_run"),
            Some(RollbackScope::WholeRun)
        );
        assert_eq!(
            RollbackScope::parse("failed-items"),
            Some(RollbackScope::FailedItems)
        );
        assert_eq!(RollbackScope::parse("everything"), None);
    }

    /// `Nothing` is a code-only escape hatch: the artifacts a run wrote before
    /// it failed stay in the graph, and the dedup filter hides them from every
    /// retry, so nothing ever repairs them. No deployment may reach that by
    /// setting a variable — every spelling of it must fall through to the
    /// caller's default, exactly like an unknown value.
    #[test]
    fn nothing_cannot_be_selected_from_the_environment() {
        for raw in ["nothing", "NOTHING", "Nothing", "none", "NONE", "no-thing"] {
            assert_eq!(
                RollbackScope::parse(raw),
                None,
                "the environment must not be able to select `Nothing`: {raw:?}"
            );
        }

        // The other two axis values keep working, so this rejection is not a
        // blanket break of the variable.
        assert_eq!(
            RollbackScope::parse("whole_run"),
            Some(RollbackScope::WholeRun)
        );
        assert_eq!(
            RollbackScope::parse("failed_items"),
            Some(RollbackScope::FailedItems)
        );
    }

    #[test]
    fn is_fatal_matrix() {
        // One failed chunk out of 60 — well under the 5 % default threshold —
        // across four surviving items. Every scope fails the run since the
        // SDK-1694 O5b review: Python errors whenever a data item errored, and
        // the ratio threshold decides nothing.
        let mut report = FailureReport::default();
        report.note_totals(4, 60);
        report.record(item_failure(
            FailureStage::GraphExtraction,
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
        ));

        for stop in [FailureStop::FailFast, FailureStop::RunToEnd] {
            for (scope, expected) in [
                (RollbackScope::WholeRun, true),
                (RollbackScope::Nothing, true),
                (RollbackScope::FailedItems, true),
            ] {
                let policy = FailurePolicy {
                    stop,
                    scope,
                    ..FailurePolicy::default()
                };
                assert_eq!(
                    report.is_fatal(&policy),
                    expected,
                    "stop={stop:?} scope={scope:?}"
                );
            }
        }

        // Neither is a threshold of 100 % any different.
        assert!(report.is_fatal(&FailurePolicy {
            scope: RollbackScope::FailedItems,
            chunk_failure_ratio_threshold: 1.0,
            ..FailurePolicy::default()
        }));

        // Items left unreached with no failed item (legacy binary rows
        // classification skipped) never fail a run.
        let mut unsupported = FailureReport::default();
        unsupported.note_totals(4, 10);
        unsupported.mark_unreached(Uuid::new_v4());
        for scope in [
            RollbackScope::WholeRun,
            RollbackScope::FailedItems,
            RollbackScope::Nothing,
        ] {
            assert!(!unsupported.is_fatal(&FailurePolicy {
                scope,
                ..FailurePolicy::default()
            }));
        }

        // A report with nothing in it is never fatal, under any scope.
        let clean = FailureReport::default();
        for scope in [
            RollbackScope::WholeRun,
            RollbackScope::FailedItems,
            RollbackScope::Nothing,
        ] {
            assert!(!clean.is_fatal(&FailurePolicy {
                scope,
                ..FailurePolicy::default()
            }));
        }
    }

    /// An early `FailFast` abort can complete nothing, so the run
    /// must not report success — even though its chunk ratio is tiny.
    #[test]
    fn a_run_that_completed_nothing_is_fatal_even_below_the_ratio() {
        let mut report = FailureReport::default();
        report.note_totals(100, 100);
        report.record(item_failure(
            FailureStage::GraphExtraction,
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
        ));
        for _ in 0..99 {
            report.mark_unreached(Uuid::new_v4());
        }

        assert!(
            report.chunk_failure_ratio() < 0.05,
            "precondition: the ratio alone would tolerate this"
        );
        assert!(
            report.is_fatal(&FailurePolicy {
                stop: FailureStop::FailFast,
                scope: RollbackScope::FailedItems,
                ..FailurePolicy::default()
            }),
            "no file completed, so the run failed"
        );
    }

    /// …and so is a run where some files did complete: Python errors the run
    /// whenever an item failed. What FailFast + FailedItems buys is that the
    /// completed files are kept (by the rollback), not that the run reports
    /// success (SDK-1694 O5b review).
    #[test]
    fn a_failfast_abort_that_completed_some_files_is_still_fatal() {
        let mut report = FailureReport::default();
        report.note_totals(100, 100);
        report.record(item_failure(
            FailureStage::GraphExtraction,
            Uuid::new_v4(),
            Some(Uuid::new_v4()),
        ));
        for _ in 0..50 {
            report.mark_unreached(Uuid::new_v4());
        }

        assert!(
            report.is_fatal(&FailurePolicy {
                stop: FailureStop::FailFast,
                scope: RollbackScope::FailedItems,
                ..FailurePolicy::default()
            }),
            "49 files completed, but an item failed: the run errors and keeps them"
        );
    }

    #[test]
    fn is_fatal_when_no_item_survives() {
        // Three files that all failed to open: zero chunks, so the ratio is
        // 0.0 and cannot catch this. The backstop must.
        let mut report = FailureReport::default();
        report.note_totals(3, 0);
        for _ in 0..3 {
            report.record(item_failure(FailureStage::Chunking, Uuid::new_v4(), None));
        }

        assert_eq!(report.chunk_failure_ratio(), 0.0);
        assert!(report.is_fatal(&FailurePolicy {
            scope: RollbackScope::FailedItems,
            ..FailurePolicy::default()
        }));
    }

    #[test]
    fn mark_unreached_never_shadows_a_real_failure() {
        let data_id = Uuid::new_v4();
        let mut report = FailureReport::default();
        report.record(item_failure(FailureStage::Chunking, data_id, None));
        report.mark_unreached(data_id);
        assert!(report.unreached_items().is_empty());

        // …and recording a failure later clears an earlier unreached mark.
        let other = Uuid::new_v4();
        let mut report = FailureReport::default();
        report.mark_unreached(other);
        assert_eq!(report.unreached_items().len(), 1);
        report.record(item_failure(FailureStage::GraphExtraction, other, None));
        assert!(report.unreached_items().is_empty());
        assert_eq!(report.failed_items().len(), 1);
    }

    #[test]
    fn display_is_bounded() {
        let policy = FailurePolicy {
            report_cap: 2,
            ..FailurePolicy::default()
        };
        let mut report = FailureReport::with_policy(&policy);
        for _ in 0..500 {
            report.record(item_failure(
                FailureStage::GraphExtraction,
                Uuid::new_v4(),
                Some(Uuid::new_v4()),
            ));
        }

        let rendered = report.to_string();
        assert!(rendered.starts_with("500 failure(s) (2 shown, 498 omitted)"));
        assert!(
            rendered.len() < 500,
            "the error message must stay bounded, got {} chars",
            rendered.len()
        );
    }

    #[test]
    fn is_empty_sees_unreached_items() {
        let mut report = FailureReport::default();
        assert!(report.is_empty());
        report.mark_unreached(Uuid::new_v4());
        assert!(!report.is_empty());
    }

    // ── absorb: folding a concurrent sibling's report back in ────────────────

    /// The ratio's numerator counts *chunks*, not failures carrying a chunk id.
    ///
    /// Two stages work the same chunk, so one chunk can fail twice. Counting
    /// the failures gave a numerator that can exceed `total_chunks` — a ratio
    /// above 1.0, which under `FailedItems` escalates a run that is under its
    /// configured threshold into a fatal one that sweeps everything.
    ///
    /// Reachable within a single report, and so predates the concurrent stage:
    /// under `RunToEnd` extraction drops nothing, so summarization has always
    /// been able to fail a chunk extraction had already failed.
    #[test]
    fn one_chunk_failing_in_two_stages_counts_once_toward_the_ratio() {
        let data_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();

        let mut report = FailureReport::default();
        report.note_totals(1, 1);
        report.record(item_failure(
            FailureStage::GraphExtraction,
            data_id,
            Some(chunk_id),
        ));
        report.record(item_failure(
            FailureStage::Summarization,
            data_id,
            Some(chunk_id),
        ));

        assert_eq!(report.total(), 2, "two failures really did happen");
        assert!(
            (report.chunk_failure_ratio() - 1.0).abs() < f64::EPSILON,
            "but only one chunk failed, so the ratio is 1/1, got {}",
            report.chunk_failure_ratio()
        );
    }

    /// The same chunk, failed once on each side of a concurrent stage. This is
    /// the path the fused extract-and-summarize stage opened: summarization no
    /// longer runs on extraction's filtered chunk list, so under the default
    /// `FailFast` both branches can fail the same chunk.
    #[test]
    fn absorb_counts_a_chunk_both_branches_failed_only_once() {
        let data_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();

        let mut extraction = FailureReport::default();
        extraction.note_totals(1, 2);
        extraction.record(item_failure(
            FailureStage::GraphExtraction,
            data_id,
            Some(chunk_id),
        ));

        let mut summarization = FailureReport::default();
        summarization.record(item_failure(
            FailureStage::Summarization,
            data_id,
            Some(chunk_id),
        ));

        extraction.absorb(&summarization);

        assert_eq!(extraction.total(), 2);
        assert!(
            (extraction.chunk_failure_ratio() - 0.5).abs() < f64::EPSILON,
            "one distinct chunk of two, got {}",
            extraction.chunk_failure_ratio()
        );
    }

    #[test]
    fn absorb_sums_counters_and_unions_the_id_sets() {
        let extraction_item = Uuid::new_v4();
        let summarization_item = Uuid::new_v4();

        let mut extraction = FailureReport::default();
        extraction.note_totals(4, 9);
        extraction.record(item_failure(
            FailureStage::GraphExtraction,
            extraction_item,
            Some(Uuid::new_v4()),
        ));

        let mut summarization = FailureReport::default();
        summarization.record(item_failure(
            FailureStage::Summarization,
            summarization_item,
            Some(Uuid::new_v4()),
        ));

        extraction.absorb(&summarization);

        assert_eq!(extraction.total(), 2);
        assert_eq!(extraction.entries().len(), 2);
        assert_eq!(extraction.truncated(), 0);
        assert_eq!(extraction.summarization_failures(), 1);
        // Both item-failing chunk failures count toward the ratio denominator
        // the chunking stage recorded, which `absorb` must not disturb.
        assert_eq!(extraction.total_items(), 4);
        assert_eq!(extraction.total_chunks(), 9);
        assert!((extraction.chunk_failure_ratio() - 2.0 / 9.0).abs() < f64::EPSILON);
        assert_eq!(
            extraction
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            {
                let mut ids = vec![extraction_item, summarization_item];
                ids.sort();
                ids
            }
        );
    }

    /// A file one branch left undispatched and the other actually failed is a
    /// failure, whichever order the two reports are merged in — the same
    /// precedence `mark_unreached` applies within one report.
    #[test]
    fn absorb_lets_a_failure_on_either_side_win_over_unreached() {
        let contested = Uuid::new_v4();

        // Failed here, unreached there.
        let mut failed_side = FailureReport::default();
        failed_side.record(item_failure(FailureStage::GraphExtraction, contested, None));
        let mut unreached_side = FailureReport::default();
        unreached_side.mark_unreached(contested);
        failed_side.absorb(&unreached_side);
        assert!(failed_side.failed_items().contains(&contested));
        assert!(failed_side.unreached_items().is_empty());

        // And the other way round.
        let mut unreached_side = FailureReport::default();
        unreached_side.mark_unreached(contested);
        let mut failed_side = FailureReport::default();
        failed_side.record(item_failure(FailureStage::Summarization, contested, None));
        unreached_side.absorb(&failed_side);
        assert!(unreached_side.failed_items().contains(&contested));
        assert!(unreached_side.unreached_items().is_empty());
    }

    /// The merged entry list stays under *one* cap, and `total` keeps counting
    /// past it — the reason `absorb` exists rather than replaying `record`.
    #[test]
    fn absorb_respects_the_cap_without_losing_the_total() {
        let policy = FailurePolicy {
            report_cap: 3,
            ..FailurePolicy::default()
        };
        let mut left = FailureReport::with_policy(&policy);
        let mut right = FailureReport::with_policy(&policy);
        for _ in 0..2 {
            left.record(item_failure(
                FailureStage::GraphExtraction,
                Uuid::new_v4(),
                None,
            ));
        }
        for _ in 0..4 {
            right.record(item_failure(
                FailureStage::Summarization,
                Uuid::new_v4(),
                None,
            ));
        }
        assert_eq!(right.entries().len(), 3, "the sibling capped its own list");
        assert_eq!(right.total(), 4);

        left.absorb(&right);

        assert_eq!(left.total(), 6, "every failure is still counted");
        assert_eq!(left.entries().len(), 3, "one cap, not two");
        assert_eq!(left.truncated(), 3);
        assert_eq!(left.failed_items().len(), 6);
    }

    /// `note_totals` values are per-run denominators, not sums: absorbing a
    /// sibling that never saw them must not zero them, and absorbing into a
    /// report that never saw them must pick them up.
    #[test]
    fn absorb_takes_the_run_totals_from_whichever_side_has_them() {
        let mut with_totals = FailureReport::default();
        with_totals.note_totals(7, 21);
        let without = FailureReport::default();

        let mut left = with_totals.clone();
        left.absorb(&without);
        assert_eq!((left.total_items(), left.total_chunks()), (7, 21));

        let mut right = without;
        right.absorb(&with_totals);
        assert_eq!((right.total_items(), right.total_chunks()), (7, 21));
    }

    // An exhausted budget survives the rendering of the entry: the report
    // keeps the typed signal, a sibling's absorb carries it, and the run's
    // `RunFailed` classifies as budget exhaustion.
    #[test]
    fn record_error_lifts_the_budget_signal_onto_the_report() {
        let mut report = FailureReport::default();
        report.record_error(
            item_failure(FailureStage::GraphExtraction, Uuid::new_v4(), None),
            &crate::CognifyError::LlmError("timeout".into()),
        );
        assert!(!report.budget_exhausted());

        let mut sibling = FailureReport::default();
        sibling.record_error(
            item_failure(FailureStage::Summarization, Uuid::new_v4(), None),
            &crate::CognifyError::PaymentRequired("402".into()),
        );
        assert!(sibling.budget_exhausted());
        report.absorb(&sibling);
        assert!(report.budget_exhausted());
        assert_eq!(report.total(), 2);

        let run_failed = crate::CognifyError::RunFailed {
            report: Box::new(report),
        };
        assert!(run_failed.is_budget_exhausted());
        assert!(
            !crate::CognifyError::RunFailed {
                report: Box::default()
            }
            .is_budget_exhausted()
        );
    }

    fn mismatch(collection: &str, stored: usize) -> cognee_vector::CollectionVectorLengthMismatch {
        cognee_vector::CollectionVectorLengthMismatch {
            collection: collection.to_string(),
            stored,
            configured: 8,
        }
    }

    // A collection of another vector length survives the rendering of the
    // entry like an exhausted budget: the first one recorded is kept, a
    // sibling's absorb carries it, the run's `RunFailed` names it, and a
    // serialized report keeps it.
    #[test]
    fn record_error_lifts_a_collection_length_mismatch_onto_the_report() {
        let mut report = FailureReport::default();
        report.record_error(
            item_failure(FailureStage::GraphExtraction, Uuid::new_v4(), None),
            &crate::CognifyError::LlmError("timeout".into()),
        );
        assert_eq!(report.collection_length_mismatch(), None);

        let mut sibling = FailureReport::default();
        for stored in [3, 5] {
            sibling.record_error(
                item_failure(FailureStage::Persistence, Uuid::new_v4(), None),
                &crate::CognifyError::from_vector(
                    cognee_vector::VectorDBError::DimensionMismatch {
                        collection: "Entity_name".into(),
                        expected: stored,
                        actual: 8,
                    },
                ),
            );
        }
        assert_eq!(
            sibling.collection_length_mismatch(),
            Some(&mismatch("Entity_name", 3)),
            "the first one recorded is kept"
        );
        report.absorb(&sibling);
        assert_eq!(
            report.collection_length_mismatch(),
            Some(&mismatch("Entity_name", 3))
        );

        // A later sibling does not replace the one already held.
        let mut later = FailureReport::default();
        later.record_error(
            item_failure(FailureStage::Persistence, Uuid::new_v4(), None),
            &crate::CognifyError::CollectionVectorLengthMismatch(mismatch("TextSummary_text", 4)),
        );
        report.absorb(&later);
        assert_eq!(
            report.collection_length_mismatch(),
            Some(&mismatch("Entity_name", 3))
        );

        let round_trip: FailureReport =
            serde_json::from_value(serde_json::to_value(&report).unwrap()).unwrap();
        assert_eq!(
            round_trip.collection_length_mismatch(),
            Some(&mismatch("Entity_name", 3))
        );

        let run_failed = crate::CognifyError::RunFailed {
            report: Box::new(report),
        };
        assert_eq!(
            run_failed.collection_length_mismatch(),
            Some(&mismatch("Entity_name", 3))
        );
        assert_eq!(
            crate::CognifyError::RunFailed {
                report: Box::default()
            }
            .collection_length_mismatch(),
            None
        );
    }

    // Only a `DimensionMismatch` becomes the typed variant; every other
    // vector store failure stays the text-only `VectorDBError`. A code
    // graph's own mismatch is read through `CognifyError::CodeGraph`.
    #[test]
    fn from_vector_keeps_only_the_length_mismatch_typed() {
        let typed =
            crate::CognifyError::from_vector(cognee_vector::VectorDBError::DimensionMismatch {
                collection: "DocumentChunk_text".into(),
                expected: 3,
                actual: 8,
            });
        assert!(
            matches!(&typed, crate::CognifyError::CollectionVectorLengthMismatch(m)
                if *m == mismatch("DocumentChunk_text", 3)),
            "{typed:?}"
        );

        let other = crate::CognifyError::from_vector(cognee_vector::VectorDBError::StorageError(
            "down".into(),
        ));
        assert!(
            matches!(&other, crate::CognifyError::VectorDBError(message)
                if message == "Storage error: down"),
            "{other:?}"
        );
        assert_eq!(other.collection_length_mismatch(), None);

        let code = crate::CognifyError::from(cognee_code_graph::CodeGraphError::from_vector(
            cognee_vector::VectorDBError::DimensionMismatch {
                collection: "CodeNode_text".into(),
                expected: 3,
                actual: 8,
            },
        ));
        assert_eq!(
            code.collection_length_mismatch(),
            Some(&mismatch("CodeNode_text", 3))
        );
    }
}
