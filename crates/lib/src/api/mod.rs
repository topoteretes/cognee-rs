//! High-level API functions for Cognee-Rust.
//!
//! These are the top-level convenience functions that compose the lower-level
//! pipeline primitives (add, cognify, search, delete) into
//! user-friendly operations matching the Python SDK.
//!
//! - [`cleanup`] -- Delete documents no search has touched for a while
//! - [`forget`] -- Unified deletion API
//! - [`update`] -- Data replacement (delete + re-add + re-cognify)
//! - [`prune`] -- Selective backend cleanup
//! - [`recall`] -- Smart search with session routing
//! - [`remember`] -- One-call add + cognify + optional improve
//! - [`remember_code`] -- `remember(content_type="code")`: keyless code graph of local repositories
//! - [`improve`] -- Staged self-improvement orchestrator
//! - [`reembed`] -- Re-embed a dataset's stored vectors with the configured model

pub mod auto_improve_debounce;
pub mod cleanup;
pub(crate) mod dataset_access;
pub mod datasets;
pub mod error;
pub mod forget;
pub mod improve;
pub mod prune;
pub mod recall;
pub mod reembed;
pub mod remember;
pub mod remember_code;
pub mod update;
pub mod user;

pub use cleanup::{
    CleanupDeletedCount, CleanupError, CleanupParams, CleanupPreview, CleanupResult, CleanupStatus,
    REASON_NOTHING_TRACKED, REASON_TRACKING_DISABLED, cleanup_unused_data,
};
/// The refusal of a dataset whose re-embed has not finished, for callers that
/// map it (Python's `DatasetReembedIncompleteError`).
pub use cognee_components::DatasetReembedIncomplete;
pub use datasets::{DatasetDb, DatasetManager};
pub use error::{ApiError, DatasetError};
pub use forget::{DatasetRef, ForgetResult, ForgetTarget, forget};
pub use improve::{
    DEFAULT_FEEDBACK_ALPHA, DEFAULT_STAGES, ImproveConfig, ImproveConfigError, ImproveParams,
    ImproveResult, ImproveStatus, OwnedImproveParams, REASON_ABORTED_BY_FATAL_STAGE,
    REASON_BACKEND_UNSUPPORTED, REASON_BUDGET_EXHAUSTED, REASON_DISABLED_BY_CONFIG,
    REASON_NO_SESSION_IDS, REASON_OPT_IN_DISABLED, REASON_TURNED_OFF, StageKind, StageResult,
    StageRunInfo, StageStatus, TRUTH_SUBSPACE_STAGE, improve, improve_in_background,
    improve_in_background_then,
};
pub use prune::{PruneResult, PruneTarget, prune_data, prune_system, prune_system_with_storage};
pub use recall::{
    RecallItem, RecallOptions, RecallResult, RecallScope, RecallSource, ScopeInput,
    normalize_scope, recall,
};
pub use reembed::{ReembedError, ReembeddedDataset, reembed_dataset};
pub use remember::{
    AutoImproveAdmission, AutoImproveContext, CODE_REPOSITORY_ITEM_KIND, RememberItemInfo,
    RememberResult, RememberStatus, SessionAutoImprove, SessionAutoImproveLaunch, SessionDataset,
    auto_improve_skip_reason, bind_session_dataset, clear_auto_improve_admission,
    launch_session_auto_improve, register_auto_improve_admission, remember, remember_entry,
    remember_entry_with_parent, remember_with_params, resolve_session_dataset,
};
pub use remember_code::{
    RememberCodeParams, RememberContentType, RememberOptionCheck, remember_code,
    remember_code_with_user_email, validate_remember_options,
};
pub use update::{UpdateResult, update};
pub use user::get_or_create_default_user;
