//! Native review: the versioned per-session `reviews/state.json` ledger
//! (#54) and the stateless read-only execution engine (#55).
//!
//! The store is the only source of truth: canonical findings, compact run
//! audit, and a separate user-decision ledger. Persistence is a locked
//! atomic write under the session artifact directory; the reviewer engine
//! and the lifecycle scheduler (#56) mutate it through [`ReviewStore`], and
//! the daemon RPC (#57) projects [`ReviewReadModel`].
//!
//! Deliberately out of scope here: scheduling/delivery turns (#56),
//! RPC/Tauri (#57), client UI (#58-#60), and integration/UAT (#61).

mod engine;
mod evidence;
mod limits;
mod merge;
mod prompt;
mod schema;
mod store;

#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod tests;

pub use engine::{
    ReviewEngine, ReviewEngineConfig, ReviewEngineError, ReviewModelSelection, ReviewRunInput,
    ReviewRunReport,
};
pub use evidence::current_workspace_fingerprint;
pub use limits::{
    REVIEW_DEFAULT_TIMEOUT_SECONDS, REVIEW_DIFF_CHAR_CAP, REVIEW_DOCS_CHAR_CAP,
    REVIEW_FILE_READ_CHAR_CAP, REVIEW_FINAL_RESERVE_SECONDS, REVIEW_MAX_FILE_READS,
    REVIEW_MAX_OUTPUT_TOKENS, REVIEW_MAX_TIMEOUT_SECONDS, REVIEW_MIN_TIMEOUT_SECONDS,
    REVIEW_TIMELINE_CHAR_CAP, REVIEW_TOTAL_INPUT_CHAR_CAP,
};
pub use merge::{
    advance_generation, begin_run, cancel_pending_deliveries, complete_run, enforce_caps,
    expire_deliveries, interrupt_running_runs, mark_delivered, record_decision, set_continuation,
    BeginReviewRun, CompleteReviewRun, ReviewDecisionInput, ReviewRunOutcome,
};
pub use prompt::REVIEW_SYSTEM_PROMPT;
pub use schema::{
    active_decision, now_ms, ReviewChangeAction, ReviewClosure, ReviewClosureKind,
    ReviewContinuation, ReviewContinuationKind, ReviewDecision, ReviewDecisionKind, ReviewDelivery,
    ReviewDeliveryStatus, ReviewEvidence, ReviewEvidenceKind, ReviewFinding,
    ReviewFindingCandidate, ReviewFindingStatus, ReviewFindingView, ReviewReadModel, ReviewRun,
    ReviewRunChange, ReviewRunStatus, ReviewSeverity, ReviewState, ReviewTrigger, REVIEWS_DIR_NAME,
    REVIEW_CLOSED_FINDING_CAP, REVIEW_DELIVERY_TTL_MS, REVIEW_RUN_CAP, REVIEW_STATE_FILE_NAME,
    REVIEW_STATE_MAX_BYTES, REVIEW_STATE_SCHEMA_VERSION,
};
pub use store::{review_state_path, ReviewStore, ReviewStoreError};
