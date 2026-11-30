//! Session management and QA-history storage for Cognee.
//!
//! Tracks search/answer history and feedback per session so retrieval can use
//! prior context. Trait-based so the store backend is pluggable.
//!
//! - `SessionStore` — async trait for session persistence
//! - `CaptureStore` / `CaptureReceipt` — idempotent typed capture
//!   (`client_event_id` receipts, the `capture_idempotency_v1` capability)
//! - `SessionContextEntry` / `SessionContextRow` — session-context rows
//!   (guidance entries and internal state rows), and `StateRowWatermark`,
//!   the state-row watermark the improve stages share
//! - `build_active_context_block` — the deterministic ranker and renderer of
//!   the "Active session guidance" block a session turn serves;
//!   `apply_candidate_updates` — the deterministic applier that stores
//!   proposed guidance, and `extract_pending_agent_context`, the LLM pass
//!   that turns agent trace steps into agent-profile lessons
//! - `publish_session_summary` / `latest_session_summary` — the structured
//!   per-session summary `improve()` publishes and recall surfaces
//! - `FsSessionStore` (feature `fs`), `RedisSessionStore`, `RelationalSessionStore`
//!   (feature `relational-store`, over any `cognee_database::SessionQaDb`)
//!   — the backing implementations
//! - `map_session_entries_to_events` / `collect_session_events` (feature
//!   `session-events`) — session history as the visualization's Memory-tab
//!   events

mod agent_context_extraction;
mod capture;
mod context_builder;
mod context_entry;
mod disabled_store;
mod error;
mod feedback;
mod implicit_feedback;
mod improve_lock;
mod session_events;
mod session_manager;
mod session_store;
mod session_summary;
mod turn_lock;
mod types;
mod watermark;

#[cfg(feature = "fs")]
mod fs_store;

#[cfg(feature = "redis")]
mod redis_store;

#[cfg(feature = "relational-store")]
mod relational_store;

pub use agent_context_extraction::{
    AGENT_CONTEXT_EXTRACTION_PROMPT, AgentContextExtraction, AgentContextSection, AgentLesson,
    BATCH_TRACE_LIMIT, LIVE_FAILURE_CONFIDENCE, MAX_BATCH_LESSONS, TRACE_EXTRACTION_INTERVAL,
    TRACE_EXTRACTION_OVERLAP, build_extraction_input, build_live_agent_candidates,
    build_trace_batch, extract_batch_agent_context, extract_live_agent_context,
    extract_pending_agent_context, sanitize_error_text, trace_window_size,
};
pub use capture::{
    CAPTURE_CAPABILITY, CAPTURE_INDEX_LEASE, CAPTURE_INDEX_TIMEOUT, CAPTURE_INDEX_WAIT,
    CAPTURE_RECEIPT_RETENTION_DAYS, CAPTURE_SWEEP_INTERVAL, CAPTURE_TRACE_FEEDBACK_TIMEOUT,
    CaptureDataset, CaptureEntry, CaptureError, CaptureKey, CaptureLookup, CaptureOutcome,
    CaptureQa, CaptureQaIndexer, CaptureReceipt, CaptureStore, CaptureTrace, StoredCapture,
    capture_payload_hash, tenant_key,
};
pub use context_builder::{
    AGENT_SECTION_HEADINGS, ActiveContextSelection, BLOCK_TITLE, CONFLICT_INSTRUCTION,
    CandidateContextUpdate, ContextRanker, DEFAULT_PER_SECTION_CHAR_BUDGET,
    DEFAULT_TOTAL_CHAR_BUDGET, DeterministicRanker, MIN_CANDIDATE_CONFIDENCE, NET_HELP_CLAMP,
    SECTION_HEADINGS, apply_candidate_updates, apply_candidate_updates_for_user,
    build_active_context_block, build_active_context_block_for_profile_safe,
    build_active_context_block_safe, build_active_context_selection,
    build_active_context_selection_safe, clamped_net_helpfulness, filter_unused_entries,
    fit_preference_lines, headings_for_profile, render_preference_block, select_context_entries,
    stamp_served_entries, unused_entry,
};
pub use context_entry::{
    AGENT_CONTEXT_SECTIONS, CONTEXT_ENTRY_KIND, CONTEXT_PROFILE_AGENT, CONTEXT_PROFILE_QA,
    FEEDBACK_ENTRY_KIND, MAX_CONTEXT_CONTENT_CHARS, QA_CONTEXT_SECTIONS, SessionContextEntry,
    SessionContextRow, coerce_active_context_entries, normalize_content, valid_sections_for,
};
pub use disabled_store::DisabledSessionStore;
pub use error::SessionError;
pub use implicit_feedback::{build_implicit_rating_map, valid_rating};
pub use improve_lock::{ImproveClaim, acquire_improve_lock_many, improve_lock_keys};
#[cfg(feature = "session-events")]
pub use session_events::collect_session_events;
pub use session_events::{
    MAX_SESSIONS_SCANNED, map_session_entries_to_events, sort_session_events,
};
pub use session_manager::{DEFAULT_AGENT_CONTEXT_UNUSED_SESSIONS, SessionManager};
pub use session_store::{SessionQAUpdate, SessionStore};
pub use session_summary::{
    MAX_SUMMARY_EVIDENCE_CHARS, MAX_SUMMARY_ITEM_CHARS, MAX_SUMMARY_ITEMS, MAX_SUMMARY_TEXT_CHARS,
    SESSION_SUMMARY_FIELD, SESSION_SUMMARY_NODE_SET, SESSION_SUMMARY_PROMPT,
    SESSION_SUMMARY_STATE_ID_PREFIX, SESSION_SUMMARY_STATE_KIND, SUMMARY_EVIDENCE_HEAD_ROWS,
    SUMMARY_EVIDENCE_MAX_ROWS, SUMMARY_EVIDENCE_TAIL_ROWS, SessionSummary, SessionSummaryError,
    SessionSummaryPublisher, SummaryPublishError, SummaryReplace, latest_session_summary,
    publish_session_summary, render_summary_document, session_summary_node_set,
    session_summary_watermark, summary_evidence, summary_fingerprint, summary_from_rows,
    truth_session_node_set,
};
pub use turn_lock::lock_session_turn;
pub use types::{
    SessionContext, SessionQAEntry, SessionTraceStep, UsedGraphElementIds, qa_entry_uuid,
};
pub use watermark::{
    SESSION_DISTILL_FIELD, SESSION_DISTILL_STATE_ID_PREFIX, SESSION_DISTILL_STATE_KIND,
    SESSION_PERSIST_STATE_ID, SESSION_PERSIST_STATE_KIND, SESSION_PERSIST_WATERMARK,
    StateRowWatermark, TRACE_EXTRACTION_STATE_ID, TRACE_EXTRACTION_STATE_KIND,
    TRACE_EXTRACTION_WATERMARK, TRACE_PERSIST_STATE_ID, TRACE_PERSIST_STATE_KIND,
    TRACE_PERSIST_WATERMARK, distill_watermark, get_distilled_entry_ids, save_distilled_entry_ids,
};

#[cfg(feature = "fs")]
pub use fs_store::FsSessionStore;

#[cfg(feature = "redis")]
pub use redis_store::RedisSessionStore;

#[cfg(feature = "relational-store")]
#[allow(deprecated)]
pub use relational_store::{RelationalSessionStore, SeaOrmSessionStore};
