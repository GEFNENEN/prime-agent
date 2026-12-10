//! Native review: the versioned per-session `reviews/state.json` ledger
//! (#54), the stateless read-only execution engine (#55), and the lifecycle
//! scheduler with delivery/auto-continue (#56).
//!
//! The store is the only source of truth: canonical findings, compact run
//! audit, and a separate user-decision ledger. Persistence is a locked
//! atomic write under the session artifact directory; the reviewer engine
//! and the lifecycle scheduler mutate it through [`ReviewStore`], and the
//! daemon RPC (#57) projects [`ReviewReadModel`].
//!
//! Deliberately out of scope here: RPC/Tauri (#57), client UI (#58-#60), and
//! integration/UAT (#61). The worker connects the scheduler's actions and
//! probes in #57.

mod child;
mod engine;
mod evidence;
pub mod ledger;
mod lifecycle;
mod limits;
mod merge;
mod prompt;
mod runtime;
mod schema;
mod settings;
mod store;

#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod tests;

pub use child::{ReviewChildOutcome, ReviewChildRequest, ReviewChildRunner, ReviewChildStatus};
pub use engine::{
    ReviewEngine, ReviewEngineConfig, ReviewEngineError, ReviewModelSelection, ReviewRunInput,
    ReviewRunReport,
};
pub use evidence::current_workspace_fingerprint;
pub use lifecycle::{
    FixInNewTurnOutcome, FixInNewTurnResult, ManualReviewResult, ManualReviewStatus,
    RetryReviewResult, RetryReviewStatus, ReviewCancellationReason, ReviewContinuationTurn,
    ReviewDeliveryBatch, ReviewLifecycle, ReviewLifecycleAction, ReviewLifecycleConfig,
    ReviewLifecycleEffect, ReviewLifecycleEvent, ReviewLifecycleState, ReviewObservation,
    ReviewStartRequest, ReviewTurnKind, ReviewTurnWork, REVIEW_SUBSTANTIVE_ANSWER_CHARS,
};
pub use limits::{
    REVIEW_DEFAULT_OUTPUT_TOKENS, REVIEW_DEFAULT_TIMEOUT_SECONDS, REVIEW_DIFF_CHAR_CAP,
    REVIEW_DOCS_CHAR_CAP, REVIEW_FILE_READ_CHAR_CAP, REVIEW_FINAL_RESERVE_SECONDS,
    REVIEW_MAX_FILE_READS, REVIEW_MAX_TIMEOUT_SECONDS, REVIEW_MIN_TIMEOUT_SECONDS,
    REVIEW_TIMELINE_CHAR_CAP, REVIEW_TOTAL_INPUT_CHAR_CAP,
};
pub use merge::{
    advance_generation, begin_run, cancel_pending_deliveries, cancel_running_runs, complete_run,
    enforce_caps, expire_deliveries, interrupt_running_runs, mark_delivered, rearm_open_deliveries,
    record_decision, set_continuation, stale_pending_deliveries, start_continuations,
    BeginReviewRun, CompleteReviewRun, ReviewDecisionInput, ReviewRunOutcome,
};
pub use prompt::REVIEW_SYSTEM_PROMPT;
pub use runtime::{
    decision_kind, fix_status_text, manual_status_text, retry_status_text, run_status_text,
    ReviewBinding, ReviewEffectPayload, ReviewFixInNewTurn, ReviewRunPlan, ReviewRuntime,
    ReviewSink, ReviewStateSnapshot,
};
pub use schema::{
    active_decision, now_ms, ReviewChangeAction, ReviewClosure, ReviewClosureKind,
    ReviewContinuation, ReviewContinuationKind, ReviewDecision, ReviewDecisionKind, ReviewDelivery,
    ReviewDeliveryStatus, ReviewEvidence, ReviewEvidenceKind, ReviewFailureKind, ReviewFinding,
    ReviewFindingCandidate, ReviewFindingStatus, ReviewFindingView, ReviewReadModel, ReviewRun,
    ReviewRunChange, ReviewRunStatus, ReviewSettingsSnapshot, ReviewSeverity, ReviewState,
    ReviewTrigger, REVIEWS_DIR_NAME, REVIEW_CLOSED_FINDING_CAP, REVIEW_DELIVERY_TTL_MS,
    REVIEW_PROMPT_VERSION, REVIEW_RUN_CAP, REVIEW_STATE_FILE_NAME, REVIEW_STATE_MAX_BYTES,
    REVIEW_STATE_SCHEMA_VERSION,
};
pub use settings::{
    connection_settings_path, model_from_wire, read_connection_settings, read_session_settings,
    session_settings_path, update_connection_settings, update_session_settings, validate_timeout,
    ConnectionReviewSettings, ReviewEnableOverride, ReviewModelSetting, ReviewSettingsUpdate,
    ReviewSettingsView, SessionReviewSettings, REVIEW_SETTINGS_FILE_NAME,
    REVIEW_SETTINGS_SCHEMA_VERSION,
};
pub use store::{review_state_path, ReviewStore, ReviewStoreError};
