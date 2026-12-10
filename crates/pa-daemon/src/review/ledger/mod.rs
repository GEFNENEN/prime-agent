//! The active-only session review ledger (schema version 2) and the manual
//! audit runner (#71).
//!
//! The ledger holds current findings only: no runs, attempts, chains,
//! decisions, deliveries, or continuations are persisted. The store is the
//! single source of truth and every write is one locked, atomic revision.
//! A manual audit spawns one hidden review child through the #70 runner; the
//! child's only ledger write is a final `ledger.apply` proposal, which this
//! module validates and commits atomically.

mod apply;
mod audit;
mod schema;
mod store;

pub use apply::{
    apply_proposal, ApplyOutcome, LedgerApplyPolicy, LedgerApplyProposal, LedgerClosureReason,
    LedgerOperation,
};
pub use audit::{
    audit_transcript, build_context, parse_proposal, LedgerAuditError, LedgerAuditResult,
    LedgerAuditStart, LedgerAuditStatus, LedgerRuntime, MANUAL_AUDIT_PROMPT,
};
pub use schema::{
    canonical_ledger_key, dedupe_evidence, finding_is_stale, migrate_legacy_state,
    LedgerActiveAudit, LedgerFinding, LedgerFindingStatus, LedgerFindingView, LedgerLastAudit,
    LedgerSnapshot, ReviewLedger, REVIEW_AUDIT_WINDOW_TURNS, REVIEW_LEDGER_EVIDENCE_CAP,
    REVIEW_LEDGER_MAX_BYTES, REVIEW_LEDGER_SCHEMA_VERSION,
};
pub use store::{LedgerStore, LedgerStoreError};
