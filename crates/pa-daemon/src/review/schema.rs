//! The versioned review state schema (`reviews/state.json`, schema version 1).
//!
//! Findings are the current state, runs are compact audit history, and user
//! decisions are a separate ledger: a pruned finding must never make the same
//! advice reappear. Every finding carries the state revision that last changed
//! it (`updatedRevision`), plus delivery and continuation state; every run
//! carries the session generation and source sequence it started under.
//!
//! Timestamps are epoch milliseconds. The schema follows the #47 decision:
//! `findings` is canonical, `runs` records what a reviewer did, and
//! `decisions` preserves the user's explicit suppressed/reopened chains.

use serde::{Deserialize, Serialize};

use pa_types::ai::Usage;
use pa_types::daemon::ReviewOutputLanguage;

/// The only schema version this build reads and writes.
///
/// Attempt/chain metadata is additive and defaulted, so older files load as
/// legacy one-attempt chains and newer files remain readable by older builds
/// that ignore unknown fields. Bump this only for an incompatible shape change.
pub const REVIEW_STATE_SCHEMA_VERSION: u32 = 1;

/// The state file's directory name under the session artifact directory.
pub const REVIEWS_DIR_NAME: &str = "reviews";

/// The state file's name inside [`REVIEWS_DIR_NAME`].
pub const REVIEW_STATE_FILE_NAME: &str = "state.json";

/// The hard cap for one serialized state file (2 MiB).
pub const REVIEW_STATE_MAX_BYTES: usize = 2 * 1024 * 1024;

/// The run-history cap. Open findings and active decisions are not runs.
pub const REVIEW_RUN_CAP: usize = 50;

/// The prompt/protocol version recorded on every new attempt. Bump it when a
/// prompt change can alter the meaning of a recorded run.
pub const REVIEW_PROMPT_VERSION: u32 = 1;

/// The closed-finding cap. Open findings are never pruned here.
pub const REVIEW_CLOSED_FINDING_CAP: usize = 200;

/// Pending advice expires after 24 hours without a user turn.
pub const REVIEW_DELIVERY_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// Current epoch milliseconds, the schema's only timestamp unit.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

/// One reviewer finding's severity. Ordering is `nit < concern < blocker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSeverity {
    Nit,
    Concern,
    Blocker,
}

impl ReviewSeverity {
    /// The total order used by "re-raising never softens": higher wins.
    #[must_use]
    pub fn rank(self) -> u8 {
        match self {
            Self::Nit => 0,
            Self::Concern => 1,
            Self::Blocker => 2,
        }
    }

    /// The stricter of the two severities.
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }
}

/// A finding's reviewer-side lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingStatus {
    Open,
    Resolved,
    Withdrawn,
    Closed,
}

/// How a finding was closed or withdrawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewClosureKind {
    Resolved,
    Withdrawn,
    NotIssue,
    WontFix,
}

/// A candidate finding as reported by one review run.
///
/// The store owns identity: `finding_id`, `chain_id`, `occurrence`, and
/// `repeat_count` are assigned during the merge, never supplied by the
/// reviewer output.
#[derive(Debug, Clone)]
pub struct ReviewFindingCandidate {
    pub key: String,
    pub normalized: String,
    pub path: String,
    pub severity: ReviewSeverity,
    pub summary: String,
    pub details: String,
    pub evidence: Vec<ReviewEvidence>,
    pub evidence_fingerprint: String,
}

impl ReviewFindingCandidate {
    /// Check the fields the merge indexes by. An invalid candidate fails the
    /// whole run before anything is applied.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when a required field is empty.
    pub fn validate(&self) -> Result<(), String> {
        if self.key.trim().is_empty() {
            return Err("finding key is empty".to_string());
        }
        if self.normalized.trim().is_empty() {
            return Err(format!("finding {} has an empty normalized key", self.key));
        }
        if self.path.trim().is_empty() {
            return Err(format!("finding {} has an empty path", self.key));
        }
        if self.summary.trim().is_empty() {
            return Err(format!("finding {} has an empty summary", self.key));
        }
        if self.evidence_fingerprint.trim().is_empty() {
            return Err(format!(
                "finding {} has an empty evidence fingerprint",
                self.key
            ));
        }
        Ok(())
    }
}

/// One bounded evidence reference attached to a finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewEvidence {
    pub kind: ReviewEvidenceKind,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line_start: Option<u32>,
    #[serde(default)]
    pub line_end: Option<u32>,
    #[serde(default)]
    pub seq: Option<u64>,
    #[serde(default)]
    pub excerpt: String,
    #[serde(default)]
    pub truncated: bool,
}

/// Where a finding's evidence came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewEvidenceKind {
    Diff,
    File,
    Command,
    Test,
    Claim,
    Transcript,
}

/// Pending/delivered advice state for an open finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDeliveryStatus {
    #[serde(rename = "none")]
    NotDelivered,
    Pending,
    Delivered,
    Expired,
    Stale,
}

/// The delivery record. Only open findings may be `pending` or `delivered`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewDelivery {
    pub status: ReviewDeliveryStatus,
    #[serde(default)]
    pub raised_run_id: Option<String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub delivered_at: Option<i64>,
    #[serde(default)]
    pub delivered_count: u32,
}

impl Default for ReviewDelivery {
    fn default() -> Self {
        Self {
            status: ReviewDeliveryStatus::NotDelivered,
            raised_run_id: None,
            expires_at: None,
            delivered_at: None,
            delivered_count: 0,
        }
    }
}

/// The one host turn a finding chain may receive. `manual` covers "Fix in a
/// new turn"; `auto` covers opt-in auto-continue; both share this record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewContinuation {
    pub kind: ReviewContinuationKind,
    pub at: i64,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub turn_id: Option<String>,
}

/// Who started the continuation turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewContinuationKind {
    Manual,
    Auto,
}

/// How and when a finding left the open state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewClosure {
    pub kind: ReviewClosureKind,
    pub at: i64,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// One canonical finding. `key`/`normalized`/`path` identify a chain;
/// `chainId` survives a new occurrence, `findingId` does not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFinding {
    pub finding_id: String,
    pub chain_id: String,
    pub key: String,
    pub normalized: String,
    pub path: String,
    pub occurrence: u32,
    #[serde(default = "one")]
    pub repeat_count: u32,
    pub status: ReviewFindingStatus,
    pub severity: ReviewSeverity,
    pub summary: String,
    #[serde(default)]
    pub details: String,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub updated_at: i64,
    /// The state revision that last changed this finding. A review run may
    /// apply a change only while this is at or below `run.startedRevision`.
    pub updated_revision: u64,
    #[serde(default)]
    pub evidence_fingerprint: String,
    #[serde(default)]
    pub evidence: Vec<ReviewEvidence>,
    #[serde(default)]
    pub delivery: ReviewDelivery,
    #[serde(default)]
    pub continuation: Option<ReviewContinuation>,
    #[serde(default)]
    pub closure: Option<ReviewClosure>,
    #[serde(default)]
    pub reopened_at: Option<i64>,
}

const fn one() -> u32 {
    1
}

/// One run's lifecycle/outcome state.
///
/// `Pass`, `Findings`, and `Inconclusive` are the reviewer's terminal
/// verdicts (#47's `verdict`). `Failed`, `Unavailable`, and `Stale` are
/// failure outcomes; `Running`, `Cancelled`, and `Interrupted` are lifecycle
/// states. `Pass` is never synthesized from a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRunStatus {
    Running,
    Pass,
    Findings,
    Inconclusive,
    Failed,
    Unavailable,
    Stale,
    Cancelled,
    Interrupted,
}

impl ReviewRunStatus {
    /// Whether the run still owns the session's one active review slot.
    #[must_use]
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    /// Whether the run reached a state that never changes again.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        !self.is_running()
    }

    /// Whether the user may delete this terminal audit row. Verdict runs stay
    /// in history; only failed or incomplete attempts are removable.
    #[must_use]
    pub fn is_deletable(self) -> bool {
        matches!(
            self,
            Self::Failed | Self::Unavailable | Self::Stale | Self::Cancelled | Self::Interrupted
        )
    }

    /// Whether the run may apply findings (only supported verdicts).
    #[must_use]
    pub fn applies_findings(self) -> bool {
        matches!(self, Self::Findings | Self::Inconclusive)
    }
}

/// What scheduled the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewTrigger {
    PostTurn,
    Manual,
    Retry,
}

/// The typed cause of a failed or incomplete attempt. The client uses this
/// value to choose the recovery action; the raw error remains diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFailureKind {
    Protocol,
    Timeout,
    OutputLimit,
    ModelUnavailable,
    ProviderTransient,
    Capability,
    Evidence,
    Stale,
    Cancelled,
    Interrupted,
    Unknown,
}

impl ReviewFailureKind {
    /// Whether a failed attempt may be retried as a new attempt in the same
    /// chain. Model/authentication/configuration and capability failures need
    /// a settings change; stale/cancelled/interrupted attempts start a new
    /// chain with Review current state.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Protocol
                | Self::Timeout
                | Self::OutputLimit
                | Self::ProviderTransient
                | Self::Unknown
        )
    }
}

/// The effective connection settings captured when an attempt started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ReviewSettingsSnapshot {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    pub timeout_seconds: u64,
    pub max_output_tokens: u64,
    pub format_retries: u64,
    /// Human-readable review prose language used by this attempt.
    #[serde(default)]
    pub output_language: ReviewOutputLanguage,
}

/// One summary of what the run did to the findings ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewRunChange {
    pub action: ReviewChangeAction,
    pub key: String,
    #[serde(default)]
    pub summary: String,
}

/// The merge decision for one candidate or resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewChangeAction {
    Raised,
    Updated,
    Resolved,
    Withdrawn,
    /// A user decision or a user-mutated finding won the race.
    SkippedUser,
    /// A closed/suppressed chain, or a no-op resolution.
    Ignored,
}

const fn default_attempt_number() -> u32 {
    1
}

/// One audit row of a review run. Findings are not copied here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewRun {
    pub run_id: String,
    pub trigger: ReviewTrigger,
    /// The intent this attempt belongs to. Legacy runs have no value and are
    /// grouped by their own run id.
    #[serde(default)]
    pub chain_id: Option<String>,
    /// One-based position inside the chain.
    #[serde(default = "default_attempt_number")]
    pub attempt_number: u32,
    /// The terminal attempt this one retries, when this is a retry.
    #[serde(default)]
    pub retry_of_run_id: Option<String>,
    pub status: ReviewRunStatus,
    /// Typed recovery cause for a failed or incomplete attempt.
    #[serde(default)]
    pub failure_kind: Option<ReviewFailureKind>,
    /// Stable machine code for the specific failure. The client localizes it;
    /// [`Self::error`] remains diagnostic only.
    #[serde(default)]
    pub failure_code: Option<String>,
    /// The session review generation this run started under.
    pub generation: u64,
    /// The transcript source sequence this run started under.
    pub source_seq: u64,
    /// The transcript turn this run reviewed, when the worker knew it.
    /// The client matches this to the turn card it scans.
    #[serde(default)]
    pub source_turn_id: Option<String>,
    pub started_at: i64,
    #[serde(default)]
    pub finished_at: Option<i64>,
    pub started_revision: u64,
    #[serde(default)]
    pub applied_revision: Option<u64>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// The effective connection settings this attempt used.
    #[serde(default)]
    pub settings: Option<ReviewSettingsSnapshot>,
    /// The workspace fingerprint captured for this attempt, when one exists.
    #[serde(default)]
    pub evidence_fingerprint: Option<String>,
    /// The prompt/protocol version that produced this attempt.
    #[serde(default)]
    pub prompt_version: Option<u32>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub missing_evidence: Vec<String>,
    #[serde(default)]
    pub changes: Vec<ReviewRunChange>,
}

/// A user's explicit decision about a finding chain. Active `not_issue` /
/// `wont_fix` rows suppress later reviewer noise for the same key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewDecision {
    pub key: String,
    #[serde(default)]
    pub normalized: String,
    #[serde(default)]
    pub path: String,
    pub kind: ReviewDecisionKind,
    #[serde(default)]
    pub severity: Option<ReviewSeverity>,
    #[serde(default)]
    pub note: Option<String>,
    pub at: i64,
    #[serde(default)]
    pub finding_id: Option<String>,
    /// Set when a later decision or an explicit reopen revokes this row.
    #[serde(default)]
    pub revoked_at: Option<i64>,
}

/// The user's decision vocabulary (#54: `not_issue|wont_fix|reopen`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecisionKind {
    NotIssue,
    WontFix,
    Reopen,
}

/// The whole `reviews/state.json` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewState {
    /// The schema gate. Serialized as `schemaVersion` (the #47 sketch) and
    /// accepted as `version` for the #54 wording.
    #[serde(rename = "schemaVersion", alias = "version")]
    pub schema_version: u32,
    /// Monotonic state revision. Every mutation that changes the document
    /// advances it; the client refreshes when it changes.
    pub revision: u64,
    /// The session review generation, advanced by the lifecycle.
    pub generation: u64,
    /// The transcript source sequence, advanced by the lifecycle.
    pub source_seq: u64,
    pub session_id: String,
    pub updated_at: i64,
    #[serde(default)]
    pub active_run_id: Option<String>,
    /// The workspace fingerprint of the last accepted review input.
    #[serde(default)]
    pub workspace_fingerprint: Option<String>,
    #[serde(default)]
    pub findings: Vec<ReviewFinding>,
    #[serde(default)]
    pub runs: Vec<ReviewRun>,
    #[serde(default)]
    pub decisions: Vec<ReviewDecision>,
}

impl ReviewState {
    /// An empty, never-written state for `session_id`.
    #[must_use]
    pub fn empty(session_id: impl Into<String>) -> Self {
        Self {
            schema_version: REVIEW_STATE_SCHEMA_VERSION,
            revision: 0,
            generation: 0,
            source_seq: 0,
            session_id: session_id.into(),
            updated_at: 0,
            active_run_id: None,
            workspace_fingerprint: None,
            findings: Vec::new(),
            runs: Vec::new(),
            decisions: Vec::new(),
        }
    }

    /// Advance the revision and stamp `updatedAt`; returns the new revision.
    #[must_use]
    pub fn next_revision(&mut self) -> u64 {
        self.revision = self.revision.saturating_add(1);
        self.updated_at = now_ms();
        self.revision
    }

    /// The open findings, in ledger order.
    #[must_use]
    pub fn open_findings(&self) -> impl Iterator<Item = &ReviewFinding> {
        self.findings
            .iter()
            .filter(|finding| finding.status == ReviewFindingStatus::Open)
    }

    /// Open findings with `blocker` or `concern` severity.
    #[must_use]
    pub fn open_actionable_findings(&self) -> impl Iterator<Item = &ReviewFinding> {
        self.open_findings()
            .filter(|finding| finding.severity != ReviewSeverity::Nit)
    }

    /// The number of open findings (the status chip's count, #53).
    #[must_use]
    pub fn open_finding_count(&self) -> usize {
        self.open_findings().count()
    }

    /// The number of open findings at `severity`.
    #[must_use]
    pub fn open_finding_count_at(&self, severity: ReviewSeverity) -> usize {
        self.open_findings()
            .filter(|finding| finding.severity == severity)
            .count()
    }

    /// The read model the client consumes (#54): findings plus their active
    /// decision projection, the audit runs, and the raw decision ledger.
    #[must_use]
    pub fn read_model(&self) -> ReviewReadModel {
        ReviewReadModel {
            schema_version: self.schema_version,
            revision: self.revision,
            generation: self.generation,
            source_seq: self.source_seq,
            session_id: self.session_id.clone(),
            updated_at: self.updated_at,
            active_run_id: self.active_run_id.clone(),
            workspace_fingerprint: self.workspace_fingerprint.clone(),
            findings: self
                .findings
                .iter()
                .map(|finding| ReviewFindingView {
                    decision: active_decision(
                        self,
                        &finding.key,
                        &finding.normalized,
                        &finding.path,
                    )
                    .cloned(),
                    finding: finding.clone(),
                })
                .collect(),
            runs: self.runs.clone(),
            decisions: self.decisions.clone(),
        }
    }
}

/// The latest active suppression/reopen decision for one chain identity.
#[must_use]
pub fn active_decision<'a>(
    state: &'a ReviewState,
    key: &str,
    normalized: &str,
    path: &str,
) -> Option<&'a ReviewDecision> {
    state.decisions.iter().rev().find(|decision| {
        decision.revoked_at.is_none()
            && matches!(
                decision.kind,
                ReviewDecisionKind::NotIssue | ReviewDecisionKind::WontFix
            )
            && (decision.key == key || (decision.normalized == normalized && decision.path == path))
    })
}

/// One finding plus its current decision projection for the read model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFindingView {
    #[serde(flatten)]
    pub finding: ReviewFinding,
    #[serde(default)]
    pub decision: Option<ReviewDecision>,
}

/// The client read model. It is a projection of the one state file, never a
/// second source of truth.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewReadModel {
    pub schema_version: u32,
    pub revision: u64,
    pub generation: u64,
    pub source_seq: u64,
    pub session_id: String,
    pub updated_at: i64,
    #[serde(default)]
    pub active_run_id: Option<String>,
    #[serde(default)]
    pub workspace_fingerprint: Option<String>,
    pub findings: Vec<ReviewFindingView>,
    pub runs: Vec<ReviewRun>,
    pub decisions: Vec<ReviewDecision>,
}
