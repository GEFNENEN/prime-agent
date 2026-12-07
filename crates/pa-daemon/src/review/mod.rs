//! Native review state: the versioned per-session `reviews/state.json`
//! ledger (#54).
//!
//! The store is the only source of truth: canonical findings, compact run
//! audit, and a separate user-decision ledger. Persistence is a locked
//! atomic write under the session artifact directory; the reviewer engine
//! (#55) and the lifecycle scheduler (#56) mutate it through
//! [`ReviewStore`], and the daemon RPC (#57) projects [`ReviewReadModel`].
//!
//! Deliberately out of scope here: reviewer execution, prompts/provider
//! calls, scheduling/delivery turns, RPC/Tauri, and UI.

mod merge;
mod schema;
mod store;

#[cfg(test)]
mod tests;

pub use merge::{
    advance_generation, begin_run, cancel_pending_deliveries, complete_run, enforce_caps,
    expire_deliveries, interrupt_running_runs, mark_delivered, record_decision, set_continuation,
    BeginReviewRun, CompleteReviewRun, ReviewDecisionInput, ReviewRunOutcome,
};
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
