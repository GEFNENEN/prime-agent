//! Review-state transitions and merge rules.
//!
//! The store runs every function here under the state lock. The merge is
//! revision-fenced: a run may apply a finding change only while the finding's
//! `updatedRevision` is at or below the run's `startedRevision`, and an active
//! user decision always wins. A generation or source-sequence mismatch marks
//! the run `stale` and applies nothing.

use std::collections::HashSet;

use pa_types::ai::Usage;

use super::prompt::normalize_slug;
use super::schema::{
    active_decision, ReviewChangeAction, ReviewClosure, ReviewClosureKind, ReviewContinuation,
    ReviewContinuationKind, ReviewDecision, ReviewDecisionKind, ReviewDelivery,
    ReviewDeliveryStatus, ReviewFailureKind, ReviewFinding, ReviewFindingCandidate,
    ReviewFindingStatus, ReviewRun, ReviewRunChange, ReviewRunStatus, ReviewSettingsSnapshot,
    ReviewState, ReviewTrigger, REVIEW_CLOSED_FINDING_CAP, REVIEW_DELIVERY_TTL_MS,
    REVIEW_PROMPT_VERSION, REVIEW_RUN_CAP, REVIEW_STATE_MAX_BYTES,
};
use super::store::ReviewStoreError;

/// Start one review run. `generation` and `source_seq` become the state's
/// current fencing values; a later [`advance_generation`] makes this run
/// stale.
#[derive(Debug, Clone)]
pub struct BeginReviewRun {
    pub trigger: ReviewTrigger,
    /// Set only when this attempt retries an existing terminal attempt.
    pub retry_of_run_id: Option<String>,
    pub generation: u64,
    pub source_seq: u64,
    /// The transcript turn this attempt reviewed, when known.
    pub source_turn_id: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// The connection settings captured for this attempt.
    pub settings: Option<ReviewSettingsSnapshot>,
    pub now_ms: i64,
}

/// Finish one review run with the reviewer's structured result.
#[derive(Debug, Clone)]
pub struct CompleteReviewRun {
    pub run_id: String,
    /// A terminal status: `Pass`, `Findings`, `Inconclusive`, `Failed`,
    /// `Unavailable`, `Stale`, `Cancelled`, or `Interrupted`.
    pub status: ReviewRunStatus,
    pub summary: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub failure_kind: Option<ReviewFailureKind>,
    pub failure_code: Option<String>,
    pub evidence_fingerprint: Option<String>,
    pub usage: Usage,
    pub error: Option<String>,
    pub missing_evidence: Vec<String>,
    pub findings: Vec<ReviewFindingCandidate>,
    pub resolved_keys: Vec<String>,
    pub withdrawn_keys: Vec<String>,
    pub now_ms: i64,
}

/// What the store actually did to the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRunOutcome {
    pub run_id: String,
    pub status: ReviewRunStatus,
    pub stale: bool,
    pub applied: bool,
    pub changes: Vec<ReviewRunChange>,
}

/// A user's explicit decision about one chain.
#[derive(Debug, Clone)]
pub struct ReviewDecisionInput {
    pub key: String,
    pub normalized: String,
    pub path: String,
    pub kind: ReviewDecisionKind,
    pub note: Option<String>,
    pub finding_id: Option<String>,
    pub now_ms: i64,
}

/// Record a new run and claim the session's one active slot.
///
/// # Errors
///
/// Returns [`ReviewStoreError::RunAlreadyActive`] when another run is active.
pub fn begin_run(
    state: &mut ReviewState,
    request: BeginReviewRun,
) -> Result<String, ReviewStoreError> {
    if let Some(active) = state.active_run_id.as_deref() {
        return Err(ReviewStoreError::RunAlreadyActive(active.to_string()));
    }
    let run_id = format!("r_{}", uuid::Uuid::new_v4());
    let retry_of_run_id = request.retry_of_run_id;
    let mut source_turn_id = request.source_turn_id;
    if request.trigger == ReviewTrigger::Retry && retry_of_run_id.is_none() {
        return Err(ReviewStoreError::InvalidRunStatus(
            "a retry run must name the source attempt".to_string(),
        ));
    }
    if request.trigger != ReviewTrigger::Retry && retry_of_run_id.is_some() {
        return Err(ReviewStoreError::InvalidRunStatus(
            "only a retry run may name a retry source".to_string(),
        ));
    }
    let (chain_id, attempt_number) = match retry_of_run_id.as_deref() {
        Some(source_id) => {
            let Some(source) = state.runs.iter().find(|run| run.run_id == source_id) else {
                return Err(ReviewStoreError::RunNotFound(source_id.to_string()));
            };
            if source.status != ReviewRunStatus::Failed {
                return Err(ReviewStoreError::InvalidRunStatus(format!(
                    "review run {source_id} is not a failed attempt and cannot be retried"
                )));
            }
            if source.generation != request.generation || source.source_seq != request.source_seq {
                return Err(ReviewStoreError::InvalidRunStatus(format!(
                    "review run {source_id} belongs to an earlier session state and cannot be retried"
                )));
            }
            if source.failure_kind.is_some_and(|kind| !kind.is_retryable()) {
                return Err(ReviewStoreError::InvalidRunStatus(format!(
                    "review run {source_id} has a failure that needs settings or a new review"
                )));
            }
            let chain_id = source
                .chain_id
                .clone()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| source.run_id.clone());
            source_turn_id = source.source_turn_id.clone();
            (Some(chain_id), source.attempt_number.saturating_add(1))
        }
        None => (Some(run_id.clone()), 1),
    };
    let revision = touch(state, request.now_ms);
    state.generation = state.generation.max(request.generation);
    state.source_seq = state.source_seq.max(request.source_seq);
    state.active_run_id = Some(run_id.clone());
    state.runs.push(ReviewRun {
        run_id: run_id.clone(),
        trigger: request.trigger,
        chain_id,
        attempt_number,
        retry_of_run_id,
        status: ReviewRunStatus::Running,
        failure_kind: None,
        failure_code: None,
        generation: request.generation,
        source_seq: request.source_seq,
        source_turn_id,
        started_at: request.now_ms,
        finished_at: None,
        started_revision: revision,
        applied_revision: None,
        summary: None,
        provider: request.provider,
        model: request.model,
        settings: request.settings,
        evidence_fingerprint: None,
        prompt_version: Some(REVIEW_PROMPT_VERSION),
        usage: Usage::default(),
        error: None,
        missing_evidence: Vec::new(),
        changes: Vec::new(),
    });
    Ok(run_id)
}

/// Finish a run and apply its result under the merge rules. A terminal run
/// is idempotent: repeating the call returns its recorded outcome and writes
/// nothing.
///
/// # Errors
///
/// Returns [`ReviewStoreError::RunNotFound`] for an unknown run and
/// [`ReviewStoreError::InvalidRunStatus`] when the completion asks to leave
/// the run `running`.
pub fn complete_run(
    state: &mut ReviewState,
    completion: CompleteReviewRun,
) -> Result<ReviewRunOutcome, ReviewStoreError> {
    let Some(index) = find_run_index(state, &completion.run_id) else {
        return Err(ReviewStoreError::RunNotFound(completion.run_id));
    };
    let recorded = &state.runs[index];
    if recorded.status.is_terminal() {
        return Ok(ReviewRunOutcome {
            run_id: recorded.run_id.clone(),
            status: recorded.status,
            stale: recorded.status == ReviewRunStatus::Stale,
            applied: recorded.applied_revision.is_some(),
            changes: recorded.changes.clone(),
        });
    }
    if completion.status.is_running() {
        return Err(ReviewStoreError::InvalidRunStatus(
            "a completed run cannot stay running".to_string(),
        ));
    }
    let run_generation = recorded.generation;
    let run_source_seq = recorded.source_seq;
    let started_revision = recorded.started_revision;
    let is_active = state.active_run_id.as_deref() == Some(completion.run_id.as_str());
    if !is_active || run_generation != state.generation || run_source_seq != state.source_seq {
        mark_stale(
            state,
            index,
            completion.now_ms,
            "review run started under a stale generation or source sequence",
        );
        return Ok(ReviewRunOutcome {
            run_id: completion.run_id,
            status: ReviewRunStatus::Stale,
            stale: true,
            applied: false,
            changes: Vec::new(),
        });
    }

    let validation = validate_completion(&completion);
    if let Err(reason) = validation {
        finish_failed(state, index, completion.now_ms, reason);
        return Ok(ReviewRunOutcome {
            run_id: completion.run_id,
            status: ReviewRunStatus::Failed,
            stale: false,
            applied: false,
            changes: Vec::new(),
        });
    }

    let revision = touch(state, completion.now_ms);
    let context = MergeContext {
        run_id: &completion.run_id,
        started_revision,
        revision,
        now: completion.now_ms,
    };
    let mut changes = Vec::new();
    if completion.status.applies_findings() {
        for candidate in &completion.findings {
            apply_candidate(state, &context, candidate, &mut changes);
        }
        for key in &completion.resolved_keys {
            apply_resolution(
                state,
                &context,
                key,
                ReviewFindingStatus::Resolved,
                &mut changes,
            );
        }
        for key in &completion.withdrawn_keys {
            apply_resolution(
                state,
                &context,
                key,
                ReviewFindingStatus::Withdrawn,
                &mut changes,
            );
        }
    }
    {
        let run = &mut state.runs[index];
        run.status = completion.status;
        run.finished_at = Some(completion.now_ms);
        run.applied_revision = completion.status.applies_findings().then_some(revision);
        run.summary.clone_from(&completion.summary);
        if completion.provider.is_some() {
            run.provider = completion.provider;
        }
        if completion.model.is_some() {
            run.model = completion.model;
        }
        run.usage = completion.usage;
        run.failure_kind = completion
            .failure_kind
            .or_else(|| status_failure_kind(completion.status));
        run.failure_code = completion
            .failure_code
            .or_else(|| status_failure_code(completion.status).map(str::to_string));
        run.evidence_fingerprint = completion
            .evidence_fingerprint
            .filter(|fingerprint| !fingerprint.is_empty());
        run.error.clone_from(&completion.error);
        run.missing_evidence
            .clone_from(&completion.missing_evidence);
        run.changes.clone_from(&changes);
    }
    state.active_run_id = None;
    Ok(ReviewRunOutcome {
        run_id: completion.run_id,
        status: completion.status,
        stale: false,
        applied: completion.status.applies_findings(),
        changes,
    })
}

/// Delete one failed or incomplete terminal run without touching findings,
/// decisions, or the run's audit links on older findings.
///
/// # Errors
///
/// Returns [`ReviewStoreError::RunNotFound`] for an unknown run and
/// [`ReviewStoreError::InvalidRunStatus`] for a running or verdict run.
pub fn delete_run(state: &mut ReviewState, run_id: &str, now: i64) -> Result<(), ReviewStoreError> {
    let Some(index) = find_run_index(state, run_id) else {
        return Err(ReviewStoreError::RunNotFound(run_id.to_string()));
    };
    let run = &state.runs[index];
    if run.status.is_running() || state.active_run_id.as_deref() == Some(run_id) {
        return Err(ReviewStoreError::InvalidRunStatus(format!(
            "review run {run_id} is still running"
        )));
    }
    if !run.status.is_deletable() {
        return Err(ReviewStoreError::InvalidRunStatus(format!(
            "review run {run_id} has a verdict and cannot be deleted"
        )));
    }
    if state
        .runs
        .iter()
        .any(|run| run.retry_of_run_id.as_deref() == Some(run_id))
    {
        return Err(ReviewStoreError::InvalidRunStatus(format!(
            "review run {run_id} is the source of a later retry and cannot be deleted"
        )));
    }
    if state.findings.iter().any(|finding| {
        finding.delivery.raised_run_id.as_deref() == Some(run_id)
            || finding
                .continuation
                .as_ref()
                .and_then(|continuation| continuation.run_id.as_deref())
                == Some(run_id)
            || finding
                .closure
                .as_ref()
                .and_then(|closure| closure.run_id.as_deref())
                == Some(run_id)
    }) {
        return Err(ReviewStoreError::InvalidRunStatus(format!(
            "review run {run_id} is still referenced by finding history and cannot be deleted"
        )));
    }
    state.runs.remove(index);
    touch(state, now);
    Ok(())
}

fn validate_completion(completion: &CompleteReviewRun) -> Result<(), String> {
    if completion.status == ReviewRunStatus::Pass
        && (!completion.findings.is_empty()
            || !completion.resolved_keys.is_empty()
            || !completion.withdrawn_keys.is_empty())
    {
        return Err("a pass result must not carry findings or lifecycle changes".to_string());
    }
    let mut seen = HashSet::new();
    for candidate in &completion.findings {
        candidate.validate()?;
        if !seen.insert(candidate.key.as_str()) {
            return Err(format!(
                "duplicate finding key {} in one run",
                candidate.key
            ));
        }
    }
    Ok(())
}

struct MergeContext<'a> {
    run_id: &'a str,
    started_revision: u64,
    revision: u64,
    now: i64,
}

/// The stable key prefix a file name contributes when a reviewer repeats the
/// path inside the key. The daemon already scopes keys by path, so
/// `README.md` plus a `readme-md-…` key is the same issue as the key without
/// that prefix, not a new chain.
fn path_key_prefix(path: &str) -> String {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    normalize_slug(file_name)
}

/// Canonicalize a reviewer key by removing the file-name prefix. The stored
/// key is left untouched; this is only a matching aid for a duplicate key.
fn canonical_normalized(path: &str, normalized: &str) -> String {
    let prefix = path_key_prefix(path);
    if prefix.is_empty() {
        return normalized.to_string();
    }
    let dashed = format!("{prefix}-");
    normalized
        .strip_prefix(&dashed)
        .filter(|rest| !rest.is_empty())
        .map_or_else(|| normalized.to_string(), ToString::to_string)
}

/// Find a finding on the same path whose key carries the file-name prefix this
/// candidate included. Exact keys are checked first by the caller. Any status
/// is matched so a prefixed duplicate of a closed chain stays suppressed and a
/// prefixed recurrence of a resolved chain rejoins that chain.
fn find_canonical_index(state: &ReviewState, candidate: &ReviewFindingCandidate) -> Option<usize> {
    let canonical = canonical_normalized(&candidate.path, &candidate.normalized);
    state.findings.iter().position(|finding| {
        finding.path.eq_ignore_ascii_case(&candidate.path)
            && canonical_normalized(&finding.path, &finding.normalized) == canonical
    })
}

/// Find a finding from a resolution key that still repeats the file-name
/// prefix. Resolution keys carry `path#normalized`; exact matching has already
/// failed when this runs.
fn find_canonical_key_index(state: &ReviewState, key: &str) -> Option<usize> {
    let (path, normalized) = key.rsplit_once('#')?;
    let canonical = canonical_normalized(path, normalized);
    state.findings.iter().rposition(|finding| {
        finding.path.eq_ignore_ascii_case(path)
            && canonical_normalized(&finding.path, &finding.normalized) == canonical
    })
}

fn apply_candidate(
    state: &mut ReviewState,
    context: &MergeContext<'_>,
    candidate: &ReviewFindingCandidate,
    changes: &mut Vec<ReviewRunChange>,
) {
    if let Some(decision) = active_decision(
        state,
        &candidate.key,
        &candidate.normalized,
        &candidate.path,
    ) {
        changes.push(change(
            ReviewChangeAction::SkippedUser,
            &candidate.key,
            format!("user decision {} wins", decision.kind_note()),
        ));
        return;
    }
    let Some(index) = find_finding_index(state, &candidate.key)
        .or_else(|| find_canonical_index(state, candidate))
    else {
        state.findings.push(new_finding(
            candidate,
            context.run_id,
            context.revision,
            context.now,
        ));
        changes.push(change(
            ReviewChangeAction::Raised,
            &candidate.key,
            candidate.summary.clone(),
        ));
        return;
    };
    let matched_key = state.findings[index].key.clone();
    let existing_status = state.findings[index].status;
    if state.findings[index].updated_revision > context.started_revision {
        changes.push(change(
            ReviewChangeAction::SkippedUser,
            &matched_key,
            "finding changed after the run started",
        ));
        return;
    }
    match existing_status {
        ReviewFindingStatus::Closed => {
            changes.push(change(
                ReviewChangeAction::Ignored,
                &matched_key,
                "closed chain stays suppressed",
            ));
        }
        ReviewFindingStatus::Open => {
            let finding = &mut state.findings[index];
            finding.severity = finding.severity.max(candidate.severity);
            finding.repeat_count = finding.repeat_count.saturating_add(1);
            finding.summary.clone_from(&candidate.summary);
            finding.details.clone_from(&candidate.details);
            finding.evidence.clone_from(&candidate.evidence);
            finding
                .evidence_fingerprint
                .clone_from(&candidate.evidence_fingerprint);
            finding.last_seen_at = context.now;
            finding.updated_at = context.now;
            finding.updated_revision = context.revision;
            arm_delivery(finding, context.run_id, context.now);
            changes.push(change(
                ReviewChangeAction::Updated,
                &matched_key,
                candidate.summary.clone(),
            ));
        }
        ReviewFindingStatus::Resolved | ReviewFindingStatus::Withdrawn => {
            let chain_id = state.findings[index].chain_id.clone();
            let occurrence = state.findings[index].occurrence.saturating_add(1);
            let continuation = state.findings[index].continuation.clone();
            let finding = &mut state.findings[index];
            *finding = new_finding(candidate, context.run_id, context.revision, context.now);
            finding.chain_id = chain_id;
            finding.occurrence = occurrence;
            finding.continuation = continuation;
            finding.reopened_at = Some(context.now);
            changes.push(change(
                ReviewChangeAction::Raised,
                &matched_key,
                candidate.summary.clone(),
            ));
        }
    }
}

fn apply_resolution(
    state: &mut ReviewState,
    context: &MergeContext<'_>,
    key: &str,
    status: ReviewFindingStatus,
    changes: &mut Vec<ReviewRunChange>,
) {
    let Some(index) =
        find_finding_index(state, key).or_else(|| find_canonical_key_index(state, key))
    else {
        changes.push(change(ReviewChangeAction::Ignored, key, "unknown finding"));
        return;
    };
    let existing_status = state.findings[index].status;
    let existing_revision = state.findings[index].updated_revision;
    let existing_key = state.findings[index].key.clone();
    let existing_normalized = state.findings[index].normalized.clone();
    let existing_path = state.findings[index].path.clone();
    if existing_status != ReviewFindingStatus::Open {
        changes.push(change(
            ReviewChangeAction::Ignored,
            &existing_key,
            "finding is not open",
        ));
        return;
    }
    if existing_revision > context.started_revision {
        changes.push(change(
            ReviewChangeAction::SkippedUser,
            &existing_key,
            "finding changed after the run started",
        ));
        return;
    }
    if let Some(decision) =
        active_decision(state, &existing_key, &existing_normalized, &existing_path)
    {
        changes.push(change(
            ReviewChangeAction::SkippedUser,
            &existing_key,
            format!("user decision {} wins", decision.kind_note()),
        ));
        return;
    }
    let closure_kind = match status {
        ReviewFindingStatus::Resolved => ReviewClosureKind::Resolved,
        ReviewFindingStatus::Withdrawn => ReviewClosureKind::Withdrawn,
        ReviewFindingStatus::Open | ReviewFindingStatus::Closed => {
            changes.push(change(
                ReviewChangeAction::Ignored,
                &existing_key,
                "no closure",
            ));
            return;
        }
    };
    let action = match status {
        ReviewFindingStatus::Resolved => ReviewChangeAction::Resolved,
        ReviewFindingStatus::Withdrawn => ReviewChangeAction::Withdrawn,
        ReviewFindingStatus::Open | ReviewFindingStatus::Closed => ReviewChangeAction::Ignored,
    };
    let finding = &mut state.findings[index];
    finding.status = status;
    finding.closure = Some(ReviewClosure {
        kind: closure_kind,
        at: context.now,
        run_id: Some(context.run_id.to_string()),
        reason: None,
    });
    finding.delivery = ReviewDelivery::default();
    finding.updated_at = context.now;
    finding.updated_revision = context.revision;
    changes.push(change(action, &existing_key, "reviewer closed the finding"));
}

/// Record a user decision. `not_issue`/`wont_fix` close the current finding
/// and suppress the chain; `reopen` revokes that suppression, reopens the
/// finding, and resets its one-continuation budget. Active decisions are never
/// removed here.
///
/// # Errors
///
/// Returns [`ReviewStoreError::InvalidDecision`] for an empty key.
pub fn record_decision(
    state: &mut ReviewState,
    input: ReviewDecisionInput,
) -> Result<Option<String>, ReviewStoreError> {
    if input.key.trim().is_empty() {
        return Err(ReviewStoreError::InvalidDecision(
            "finding key is empty".to_string(),
        ));
    }
    let revision = touch(state, input.now_ms);
    for decision in &mut state.decisions {
        if decision.revoked_at.is_none()
            && matches!(
                decision.kind,
                ReviewDecisionKind::NotIssue | ReviewDecisionKind::WontFix
            )
            && (decision.key == input.key
                || (decision.normalized == input.normalized && decision.path == input.path))
        {
            decision.revoked_at = Some(input.now_ms);
        }
    }
    let index = input
        .finding_id
        .as_deref()
        .and_then(|finding_id| find_finding_by_id(state, finding_id))
        .or_else(|| find_finding_index(state, &input.key));
    if let Some(index) = index {
        let finding = &mut state.findings[index];
        match input.kind {
            ReviewDecisionKind::Reopen => {
                finding.status = ReviewFindingStatus::Open;
                finding.closure = None;
                // Reopening is an explicit request to act again. A chain that
                // already spent its one continuation would otherwise show an
                // open finding with no legal Fix action, so give it a fresh
                // budget. Reviewer re-raises still preserve the budget.
                finding.continuation = None;
                finding.reopened_at = Some(input.now_ms);
                finding.delivery = ReviewDelivery::default();
            }
            ReviewDecisionKind::NotIssue | ReviewDecisionKind::WontFix => {
                finding.status = ReviewFindingStatus::Closed;
                finding.closure = Some(ReviewClosure {
                    kind: match input.kind {
                        ReviewDecisionKind::NotIssue => ReviewClosureKind::NotIssue,
                        ReviewDecisionKind::WontFix => ReviewClosureKind::WontFix,
                        ReviewDecisionKind::Reopen => ReviewClosureKind::Resolved,
                    },
                    at: input.now_ms,
                    run_id: None,
                    reason: input.note.clone(),
                });
                finding.delivery = ReviewDelivery::default();
            }
        }
        finding.updated_at = input.now_ms;
        finding.updated_revision = revision;
    }
    let finding_id = index.map(|index| state.findings[index].finding_id.clone());
    let severity = index.map(|index| state.findings[index].severity);
    state.decisions.push(ReviewDecision {
        key: input.key,
        normalized: input.normalized,
        path: input.path,
        kind: input.kind,
        severity,
        note: input.note,
        at: input.now_ms,
        finding_id: finding_id.clone(),
        revoked_at: None,
    });
    Ok(finding_id)
}

/// Advance the session fencing values. Any running review becomes `stale`
/// and applies nothing.
#[must_use]
pub fn advance_generation(
    state: &mut ReviewState,
    generation: u64,
    source_seq: u64,
    now: i64,
) -> bool {
    if state.generation == generation && state.source_seq == source_seq {
        return false;
    }
    touch(state, now);
    state.generation = generation;
    state.source_seq = source_seq;
    for run in &mut state.runs {
        if run.status.is_running() {
            run.status = ReviewRunStatus::Stale;
            run.failure_kind = Some(ReviewFailureKind::Stale);
            run.failure_code = Some("stale".to_string());
            run.finished_at = Some(now);
            run.error = Some("session generation advanced during review".to_string());
            run.applied_revision = None;
        }
    }
    state.active_run_id = None;
    true
}

/// On daemon restart, a running run with no live process becomes
/// `interrupted` and applies nothing.
pub fn interrupt_running_runs(state: &mut ReviewState, now: i64) -> usize {
    let mut interrupted = 0;
    for run in &mut state.runs {
        if run.status.is_running() {
            run.status = ReviewRunStatus::Interrupted;
            run.failure_kind = Some(ReviewFailureKind::Interrupted);
            run.failure_code = Some("interrupted".to_string());
            run.finished_at = Some(now);
            run.error = Some("daemon restart interrupted the review".to_string());
            run.applied_revision = None;
            interrupted += 1;
        }
    }
    if interrupted > 0 {
        touch(state, now);
        state.active_run_id = None;
    }
    interrupted
}

/// Expire pending delivery older than the 24-hour TTL. Expiry never closes
/// the finding; the next review may re-raise it.
pub fn expire_deliveries(state: &mut ReviewState, now: i64) -> usize {
    let mut expired = 0;
    for finding in &mut state.findings {
        if finding.delivery.status == ReviewDeliveryStatus::Pending
            && finding
                .delivery
                .expires_at
                .is_some_and(|expires_at| expires_at <= now)
        {
            finding.delivery.status = ReviewDeliveryStatus::Expired;
            expired += 1;
        }
    }
    if expired > 0 {
        touch(state, now);
    }
    expired
}

/// Mark open findings with pending delivery as delivered at the next user
/// turn. A finding whose evidence fingerprint no longer matches the current
/// workspace is marked `stale` and is not delivered.
pub fn mark_delivered(state: &mut ReviewState, now: i64, current_fingerprint: &str) -> Vec<String> {
    let mut delivered = Vec::new();
    let mut changed = false;
    for finding in &mut state.findings {
        if finding.status != ReviewFindingStatus::Open
            || finding.delivery.status != ReviewDeliveryStatus::Pending
        {
            continue;
        }
        changed = true;
        if finding.evidence_fingerprint != current_fingerprint {
            finding.delivery.status = ReviewDeliveryStatus::Stale;
            continue;
        }
        finding.delivery.status = ReviewDeliveryStatus::Delivered;
        finding.delivery.delivered_at = Some(now);
        finding.delivery.delivered_count = finding.delivery.delivered_count.saturating_add(1);
        delivered.push(finding.key.clone());
    }
    if changed {
        state.workspace_fingerprint = Some(current_fingerprint.to_string());
        touch(state, now);
    }
    delivered
}

/// Mark every open finding's pending advice stale after the review generation
/// moved. The finding stays open; the next review may re-raise it with fresh
/// evidence.
pub fn stale_pending_deliveries(state: &mut ReviewState, now: i64) -> usize {
    let mut stale = 0;
    for finding in &mut state.findings {
        if finding.status == ReviewFindingStatus::Open
            && finding.delivery.status == ReviewDeliveryStatus::Pending
        {
            finding.delivery.status = ReviewDeliveryStatus::Stale;
            finding.delivery.expires_at = None;
            stale += 1;
        }
    }
    if stale > 0 {
        touch(state, now);
    }
    stale
}

/// Reviewer off or an explicit cancellation: clear pending delivery without
/// touching the findings.
pub fn cancel_pending_deliveries(state: &mut ReviewState, now: i64) -> usize {
    let mut cancelled = 0;
    for finding in &mut state.findings {
        if finding.delivery.status == ReviewDeliveryStatus::Pending {
            finding.delivery.status = ReviewDeliveryStatus::NotDelivered;
            cancelled += 1;
        }
    }
    if cancelled > 0 {
        touch(state, now);
    }
    cancelled
}

/// Re-arm agent advice for open findings after the reviewer is re-enabled.
/// Only delivery that was cancelled (never delivered) or expired is re-armed;
/// delivered and fingerprint-stale advice waits for a fresh review.
pub fn rearm_open_deliveries(state: &mut ReviewState, now: i64) -> usize {
    let mut armed = 0;
    for finding in &mut state.findings {
        if finding.status == ReviewFindingStatus::Open
            && matches!(
                finding.delivery.status,
                ReviewDeliveryStatus::NotDelivered | ReviewDeliveryStatus::Expired
            )
        {
            let run_id = finding.delivery.raised_run_id.clone().unwrap_or_default();
            arm_delivery(finding, &run_id, now);
            armed += 1;
        }
    }
    if armed > 0 {
        touch(state, now);
    }
    armed
}

/// Clear a continuation that predates the latest explicit user reopen.
///
/// Older daemons recorded `reopen` without resetting the one-continuation
/// budget. An open finding in that shape would show a Fix action that the
/// daemon rejects, so normalize it on lifecycle open. Reviewer re-raises never
/// add a `reopen` decision and keep their budget.
#[must_use]
pub fn reset_reopened_continuations(state: &mut ReviewState, now: i64) -> bool {
    let indices: Vec<usize> = state
        .findings
        .iter()
        .enumerate()
        .filter_map(|(index, finding)| {
            let continuation = finding.continuation.as_ref()?;
            if finding.status != ReviewFindingStatus::Open {
                return None;
            }
            let reopened = state.decisions.iter().any(|decision| {
                decision.kind == ReviewDecisionKind::Reopen
                    && decision.revoked_at.is_none()
                    && decision.at > continuation.at
                    && (decision.finding_id.as_deref() == Some(finding.finding_id.as_str())
                        || decision.key == finding.key
                        || (decision.normalized == finding.normalized
                            && decision.path == finding.path))
            });
            reopened.then_some(index)
        })
        .collect();
    if indices.is_empty() {
        return false;
    }
    let revision = touch(state, now);
    for index in indices {
        let finding = &mut state.findings[index];
        finding.continuation = None;
        finding.updated_at = now;
        finding.updated_revision = revision;
    }
    true
}

/// Record the one host continuation a chain may receive. The record is copied
/// across a new occurrence, so a still-open chain cannot auto-continue twice.
///
/// # Errors
///
/// Returns [`ReviewStoreError::FindingNotFound`] for an unknown finding and
/// [`ReviewStoreError::ContinuationAlreadySet`] when the chain already had one.
pub fn set_continuation(
    state: &mut ReviewState,
    finding_id: &str,
    kind: ReviewContinuationKind,
    run_id: Option<String>,
    turn_id: Option<String>,
    now: i64,
) -> Result<(), ReviewStoreError> {
    let Some(index) = find_finding_by_id(state, finding_id) else {
        return Err(ReviewStoreError::FindingNotFound(finding_id.to_string()));
    };
    if state.findings[index].continuation.is_some() {
        return Err(ReviewStoreError::ContinuationAlreadySet(
            finding_id.to_string(),
        ));
    }
    touch(state, now);
    state.findings[index].continuation = Some(ReviewContinuation {
        kind,
        at: now,
        run_id,
        turn_id,
    });
    Ok(())
}

/// Record one host continuation turn for several finding chains in one atomic
/// update, and mark their pending advice delivered in the same step. Findings
/// that are not open, already have a continuation, or do not exist are skipped,
/// so a chain can never consume the one-turn budget twice.
#[must_use]
pub fn start_continuations(
    state: &mut ReviewState,
    finding_ids: &[String],
    kind: ReviewContinuationKind,
    turn_id: &str,
    now: i64,
) -> Vec<String> {
    let mut started = Vec::new();
    for finding_id in finding_ids {
        let Some(index) = find_finding_by_id(state, finding_id) else {
            continue;
        };
        if state.findings[index].status != ReviewFindingStatus::Open
            || state.findings[index].continuation.is_some()
        {
            continue;
        }
        let finding = &mut state.findings[index];
        let raised_run_id = finding.delivery.raised_run_id.clone();
        finding.continuation = Some(ReviewContinuation {
            kind,
            at: now,
            run_id: raised_run_id,
            turn_id: Some(turn_id.to_string()),
        });
        if finding.delivery.status != ReviewDeliveryStatus::Delivered {
            finding.delivery.status = ReviewDeliveryStatus::Delivered;
            finding.delivery.delivered_at = Some(now);
            finding.delivery.expires_at = None;
            finding.delivery.delivered_count = finding.delivery.delivered_count.saturating_add(1);
        }
        started.push(finding_id.clone());
    }
    if !started.is_empty() {
        touch(state, now);
    }
    started
}

/// Cancel the one active run without applying anything. The engine's late
/// completion is idempotent for a terminal run, so a disabled reviewer can
/// never land findings.
pub fn cancel_running_runs(state: &mut ReviewState, now: i64, reason: &str) -> usize {
    let mut cancelled = 0;
    for run in &mut state.runs {
        if run.status.is_running() {
            run.status = ReviewRunStatus::Cancelled;
            run.failure_kind = Some(ReviewFailureKind::Cancelled);
            run.failure_code = Some("cancelled".to_string());
            run.finished_at = Some(now);
            run.error = Some(reason.to_string());
            run.applied_revision = None;
            cancelled += 1;
        }
    }
    if cancelled > 0 {
        touch(state, now);
        state.active_run_id = None;
    }
    cancelled
}

/// Enforce the retention caps before a write: 50 runs, 200 closed findings,
/// and the 2 MiB document cap. Open findings and active decisions are never
/// pruned; if they alone exceed the size cap the write fails closed.
///
/// # Errors
///
/// Returns [`ReviewStoreError::TooLarge`] when the pruned document still
/// exceeds [`REVIEW_STATE_MAX_BYTES`].
pub fn enforce_caps(state: &mut ReviewState) -> Result<(), ReviewStoreError> {
    prune_runs(state, REVIEW_RUN_CAP);
    prune_closed_findings(state, REVIEW_CLOSED_FINDING_CAP);
    if state_size(state)? <= REVIEW_STATE_MAX_BYTES {
        return Ok(());
    }
    prune_terminal_findings(state, 0);
    prune_terminal_runs(state, 1);
    state
        .decisions
        .retain(|decision| decision.revoked_at.is_none());
    let size = state_size(state)?;
    if size > REVIEW_STATE_MAX_BYTES {
        return Err(ReviewStoreError::TooLarge {
            size,
            limit: REVIEW_STATE_MAX_BYTES,
        });
    }
    Ok(())
}

fn state_size(state: &ReviewState) -> Result<usize, ReviewStoreError> {
    // Match the persisted form (pretty + newline), not the compact form: the
    // 2 MiB cap bounds the file on disk, so budgeting a smaller encoding
    // would let a write pass the cap check and fail in `save`.
    let mut content = serde_json::to_string_pretty(state)?;
    content.push('\n');
    Ok(content.len())
}

fn prune_runs(state: &mut ReviewState, cap: usize) {
    while state.runs.len() > cap {
        let Some(index) = state
            .runs
            .iter()
            .position(|run| state.active_run_id.as_deref() != Some(run.run_id.as_str()))
        else {
            break;
        };
        state.runs.remove(index);
    }
    clear_dangling_retry_links(state);
}

fn prune_terminal_runs(state: &mut ReviewState, keep: usize) {
    while state
        .runs
        .iter()
        .filter(|run| run.status.is_terminal())
        .count()
        > keep
    {
        let active = state.active_run_id.as_deref();
        let Some(index) = state
            .runs
            .iter()
            .enumerate()
            .filter(|(_, run)| run.status.is_terminal())
            .min_by_key(|(_, run)| run.started_at)
            .map(|(index, _)| index)
        else {
            break;
        };
        if active == Some(state.runs[index].run_id.as_str()) {
            break;
        }
        state.runs.remove(index);
    }
    clear_dangling_retry_links(state);
}

fn clear_dangling_retry_links(state: &mut ReviewState) {
    let live: HashSet<String> = state.runs.iter().map(|run| run.run_id.clone()).collect();
    for run in &mut state.runs {
        if run
            .retry_of_run_id
            .as_deref()
            .is_some_and(|source| !live.contains(source))
        {
            run.retry_of_run_id = None;
        }
    }
}

fn prune_closed_findings(state: &mut ReviewState, keep: usize) {
    while state
        .findings
        .iter()
        .filter(|finding| finding.status == ReviewFindingStatus::Closed)
        .count()
        > keep
    {
        let Some(index) = state
            .findings
            .iter()
            .enumerate()
            .filter(|(_, finding)| finding.status == ReviewFindingStatus::Closed)
            .min_by_key(|(_, finding)| finding.updated_at)
            .map(|(index, _)| index)
        else {
            break;
        };
        state.findings.remove(index);
    }
}

fn prune_terminal_findings(state: &mut ReviewState, keep: usize) {
    while state
        .findings
        .iter()
        .filter(|finding| finding.status != ReviewFindingStatus::Open)
        .count()
        > keep
    {
        let Some(index) = state
            .findings
            .iter()
            .enumerate()
            .filter(|(_, finding)| finding.status != ReviewFindingStatus::Open)
            .min_by_key(|(_, finding)| finding.updated_at)
            .map(|(index, _)| index)
        else {
            break;
        };
        state.findings.remove(index);
    }
}

fn new_finding(
    candidate: &ReviewFindingCandidate,
    run_id: &str,
    revision: u64,
    now: i64,
) -> ReviewFinding {
    let mut finding = ReviewFinding {
        finding_id: format!("f_{}", uuid::Uuid::new_v4()),
        chain_id: format!("c_{}", uuid::Uuid::new_v4()),
        key: candidate.key.clone(),
        normalized: candidate.normalized.clone(),
        path: candidate.path.clone(),
        occurrence: 1,
        repeat_count: 1,
        status: ReviewFindingStatus::Open,
        severity: candidate.severity,
        summary: candidate.summary.clone(),
        details: candidate.details.clone(),
        first_seen_at: now,
        last_seen_at: now,
        updated_at: now,
        updated_revision: revision,
        evidence_fingerprint: candidate.evidence_fingerprint.clone(),
        evidence: candidate.evidence.clone(),
        delivery: ReviewDelivery::default(),
        continuation: None,
        closure: None,
        reopened_at: None,
    };
    arm_delivery(&mut finding, run_id, now);
    finding
}

fn arm_delivery(finding: &mut ReviewFinding, run_id: &str, now: i64) {
    finding.delivery = ReviewDelivery {
        status: ReviewDeliveryStatus::Pending,
        raised_run_id: (!run_id.is_empty()).then(|| run_id.to_string()),
        expires_at: Some(now.saturating_add(REVIEW_DELIVERY_TTL_MS)),
        delivered_at: None,
        delivered_count: finding.delivery.delivered_count,
    };
}

fn find_run_index(state: &ReviewState, run_id: &str) -> Option<usize> {
    state.runs.iter().position(|run| run.run_id == run_id)
}

fn find_finding_index(state: &ReviewState, key: &str) -> Option<usize> {
    state
        .findings
        .iter()
        .rposition(|finding| finding.key == key)
}

fn find_finding_by_id(state: &ReviewState, finding_id: &str) -> Option<usize> {
    state
        .findings
        .iter()
        .position(|finding| finding.finding_id == finding_id)
}

fn mark_stale(state: &mut ReviewState, index: usize, now: i64, reason: &str) {
    touch(state, now);
    let run = &mut state.runs[index];
    run.status = ReviewRunStatus::Stale;
    run.failure_kind = Some(ReviewFailureKind::Stale);
    run.failure_code = Some("stale".to_string());
    run.finished_at = Some(now);
    run.error = Some(reason.to_string());
    run.applied_revision = None;
    run.changes.clear();
    state.active_run_id = None;
}

fn finish_failed(state: &mut ReviewState, index: usize, now: i64, reason: String) {
    touch(state, now);
    let run = &mut state.runs[index];
    run.status = ReviewRunStatus::Failed;
    run.failure_kind = Some(ReviewFailureKind::Protocol);
    run.failure_code = Some("invalid_reply".to_string());
    run.finished_at = Some(now);
    run.error = Some(reason);
    run.applied_revision = None;
    run.changes.clear();
    state.active_run_id = None;
}

const fn status_failure_code(status: ReviewRunStatus) -> Option<&'static str> {
    match status {
        ReviewRunStatus::Failed => Some("internal"),
        ReviewRunStatus::Unavailable => Some("model_unavailable"),
        ReviewRunStatus::Stale => Some("stale"),
        ReviewRunStatus::Cancelled => Some("cancelled"),
        ReviewRunStatus::Interrupted => Some("interrupted"),
        ReviewRunStatus::Pass | ReviewRunStatus::Findings | ReviewRunStatus::Inconclusive => None,
        ReviewRunStatus::Running => None,
    }
}

const fn status_failure_kind(status: ReviewRunStatus) -> Option<ReviewFailureKind> {
    match status {
        ReviewRunStatus::Failed => Some(ReviewFailureKind::Unknown),
        ReviewRunStatus::Unavailable => Some(ReviewFailureKind::ModelUnavailable),
        ReviewRunStatus::Stale => Some(ReviewFailureKind::Stale),
        ReviewRunStatus::Cancelled => Some(ReviewFailureKind::Cancelled),
        ReviewRunStatus::Interrupted => Some(ReviewFailureKind::Interrupted),
        ReviewRunStatus::Pass | ReviewRunStatus::Findings | ReviewRunStatus::Inconclusive => None,
        ReviewRunStatus::Running => None,
    }
}

fn change(action: ReviewChangeAction, key: &str, summary: impl Into<String>) -> ReviewRunChange {
    ReviewRunChange {
        action,
        key: key.to_string(),
        summary: summary.into(),
    }
}

fn touch(state: &mut ReviewState, now: i64) -> u64 {
    state.revision = state.revision.saturating_add(1);
    state.updated_at = now;
    state.revision
}

impl ReviewDecision {
    fn kind_note(&self) -> &'static str {
        match self.kind {
            ReviewDecisionKind::NotIssue => "not_issue",
            ReviewDecisionKind::WontFix => "wont_fix",
            ReviewDecisionKind::Reopen => "reopen",
        }
    }
}
