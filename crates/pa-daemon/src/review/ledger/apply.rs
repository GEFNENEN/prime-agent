//! `ledger.apply`: the one validated, atomic ledger mutation path.
//!
//! The review child never writes the ledger file. Its final answer is a
//! proposal with a base revision and an operation list; this module validates
//! fields, ids, status transitions, and the apply policy, then the store
//! commits the whole proposal as one revision or rejects all of it.

use serde::{Deserialize, Serialize};

use super::super::evidence::truncate_chars;
use super::super::limits::{
    REVIEW_MAX_EVIDENCE_EXCERPT_CHARS, REVIEW_MAX_FINDING_DETAILS_CHARS,
    REVIEW_MAX_FINDING_SUMMARY_CHARS,
};
use super::super::schema::{ReviewEvidence, ReviewSeverity};
use super::schema::{
    canonical_ledger_key, dedupe_evidence, normalize_ledger_path, LedgerFinding,
    LedgerFindingStatus, ReviewLedger, REVIEW_LEDGER_SCHEMA_VERSION,
};

/// One `ledger.apply` proposal from the review child.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerApplyProposal {
    /// Protocol discriminator; when present it must be `ledger.apply`.
    #[serde(default)]
    pub tool: Option<String>,
    pub base_revision: u64,
    #[serde(default)]
    pub operations: Vec<LedgerOperation>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub missing_evidence: Vec<String>,
}

/// Why the reviewer deleted one finding. The reason is validated but not
/// persisted: closed work disappears from the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerClosureReason {
    Resolved,
    Withdrawn,
}

/// One proposed operation. Manual Audit may use all five.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum LedgerOperation {
    /// A candidate finding. The daemon derives the canonical key and either
    /// creates a new row or updates the one unambiguous match.
    Create {
        #[serde(default)]
        key_hint: Option<String>,
        path: String,
        severity: ReviewSeverity,
        summary: String,
        #[serde(default)]
        details: String,
        #[serde(default)]
        evidence: Vec<ReviewEvidence>,
        #[serde(default)]
        last_seen_turn_id: Option<String>,
    },
    /// Replace parts of one existing finding without changing its status.
    Update {
        finding_id: String,
        #[serde(default)]
        aliases: Vec<String>,
        #[serde(default)]
        severity: Option<ReviewSeverity>,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        details: Option<String>,
        #[serde(default)]
        evidence: Vec<ReviewEvidence>,
        #[serde(default)]
        last_seen_turn_id: Option<String>,
    },
    /// Merge two open findings. The survivor absorbs aliases and evidence and
    /// the loser is deleted.
    Merge {
        survivor_id: String,
        loser_id: String,
    },
    /// Delete a finding proven gone. A delete must carry current evidence.
    Delete {
        finding_id: String,
        reason: LedgerClosureReason,
        #[serde(default)]
        evidence: Vec<ReviewEvidence>,
    },
    /// Return an `awaiting_verification` finding to `open`.
    Reopen {
        finding_id: String,
        #[serde(default)]
        evidence: Vec<ReviewEvidence>,
        #[serde(default)]
        last_seen_turn_id: Option<String>,
    },
}

/// The authority a proposal runs under. A manual audit may curate the whole
/// ledger; the automatic last-turn review may only add or refresh findings;
/// automatic Fix verification may only close or reopen the Fix turn's targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerApplyPolicy {
    ManualAudit,
    AutomaticReview,
    FixVerification,
}

impl LedgerApplyPolicy {
    /// Human-readable policy name for the prompt and error messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ManualAudit => "manual_audit",
            Self::AutomaticReview => "automatic_review",
            Self::FixVerification => "fix_verification",
        }
    }

    /// Whether this policy may submit `operation`. Automatic review is
    /// create/update only: it cannot merge, delete, close, reopen, or change
    /// a finding's status. Fix verification may only delete or reopen, and
    /// only for the target ids supplied by the Fix turn.
    #[must_use]
    pub const fn allows(self, operation: &LedgerOperation) -> bool {
        match self {
            Self::ManualAudit => true,
            Self::AutomaticReview => matches!(
                operation,
                LedgerOperation::Create { .. } | LedgerOperation::Update { .. }
            ),
            Self::FixVerification => matches!(
                operation,
                LedgerOperation::Delete { .. } | LedgerOperation::Reopen { .. }
            ),
        }
    }

    /// Why this policy rejects an operation it does not allow.
    #[must_use]
    pub const fn disallowed_reason(self) -> &'static str {
        match self {
            Self::ManualAudit => "manual audit allows every operation",
            Self::AutomaticReview => "automatic review may only create and update findings",
            Self::FixVerification => {
                "fix verification may only delete or reopen the Fix turn's target findings"
            }
        }
    }

    /// The finding id an operation addresses, when it names one.
    #[must_use]
    fn operation_finding_id(operation: &LedgerOperation) -> Option<&str> {
        match operation {
            LedgerOperation::Create { .. } => None,
            LedgerOperation::Update { finding_id, .. }
            | LedgerOperation::Delete { finding_id, .. }
            | LedgerOperation::Reopen { finding_id, .. } => Some(finding_id),
            LedgerOperation::Merge { .. } => None,
        }
    }

    /// The operation's protocol name for a rejection message.
    #[must_use]
    pub const fn operation_name(operation: &LedgerOperation) -> &'static str {
        match operation {
            LedgerOperation::Create { .. } => "create",
            LedgerOperation::Update { .. } => "update",
            LedgerOperation::Merge { .. } => "merge",
            LedgerOperation::Delete { .. } => "delete",
            LedgerOperation::Reopen { .. } => "reopen",
        }
    }
}

/// The committed effect of one proposal.
#[derive(Debug, Clone, PartialEq)]
pub struct ApplyOutcome {
    /// The ledger revision after the proposal; unchanged for a no-op.
    pub revision: u64,
    /// True when at least one operation was committed.
    pub applied: bool,
    pub operations: usize,
    pub summary: Option<String>,
}

struct ApplyContext<'a> {
    workspace_fingerprint: &'a str,
    now: i64,
    revision_after: u64,
    summary: Option<String>,
    applied: usize,
}

impl ApplyContext<'_> {
    fn touch(&mut self, finding: &mut LedgerFinding) {
        finding.updated_at = self.now;
        finding.updated_revision = self.revision_after;
        if !self.workspace_fingerprint.is_empty() {
            finding.evidence_fingerprint = self.workspace_fingerprint.to_string();
        }
        self.applied += 1;
    }
}

fn bounded_text(text: &str, max: usize) -> String {
    truncate_chars(text, max).0
}

fn validate_evidence(evidence: Vec<ReviewEvidence>) -> Vec<ReviewEvidence> {
    let evidence = evidence
        .into_iter()
        .map(|mut entry| {
            entry.excerpt = bounded_text(&entry.excerpt, REVIEW_MAX_EVIDENCE_EXCERPT_CHARS);
            entry.path = entry
                .path
                .map(|path| normalize_ledger_path(&path))
                .filter(|path| !path.is_empty());
            entry
        })
        .collect();
    dedupe_evidence(evidence)
}

fn push_alias(finding: &mut LedgerFinding, alias: &str) {
    let alias = alias.trim();
    if alias.is_empty() || alias == finding.canonical_key || alias == finding.finding_id {
        return;
    }
    if !finding.aliases.iter().any(|existing| existing == alias) {
        finding.aliases.push(alias.to_string());
    }
}

fn finding_index(ledger: &ReviewLedger, finding_id: &str) -> Result<usize, String> {
    ledger
        .findings
        .iter()
        .position(|finding| finding.finding_id == finding_id)
        .ok_or_else(|| format!("finding {finding_id} was not found in the current ledger"))
}

fn key_used_by_other(ledger: &ReviewLedger, canonical_key: &str, finding_id: &str) -> bool {
    ledger
        .findings
        .iter()
        .any(|finding| finding.finding_id != finding_id && finding.canonical_key == canonical_key)
}

fn matched_finding_index(
    ledger: &ReviewLedger,
    canonical_key: &str,
    key_hint: Option<&str>,
) -> Option<usize> {
    let exact: Vec<usize> = ledger
        .findings
        .iter()
        .enumerate()
        .filter(|(_, finding)| finding.canonical_key == canonical_key)
        .map(|(index, _)| index)
        .collect();
    if exact.len() == 1 {
        return exact.first().copied();
    }
    if !exact.is_empty() {
        return None;
    }
    let hint = key_hint?.trim();
    if hint.is_empty() {
        return None;
    }
    let hinted: Vec<usize> = ledger
        .findings
        .iter()
        .enumerate()
        .filter(|(_, finding)| {
            finding.finding_id == hint
                || finding.canonical_key == hint
                || finding.aliases.iter().any(|alias| alias == hint)
        })
        .map(|(index, _)| index)
        .collect();
    (hinted.len() == 1).then(|| hinted[0])
}

fn apply_create(
    ledger: &mut ReviewLedger,
    context: &mut ApplyContext<'_>,
    key_hint: Option<String>,
    path: String,
    severity: ReviewSeverity,
    summary: String,
    details: String,
    evidence: Vec<ReviewEvidence>,
    last_seen_turn_id: Option<String>,
) -> Result<(), String> {
    let path = normalize_ledger_path(&path);
    if path.is_empty() {
        return Err("create requires a non-empty path".to_string());
    }
    let summary = bounded_text(summary.trim(), REVIEW_MAX_FINDING_SUMMARY_CHARS);
    if summary.is_empty() {
        return Err(format!("create for {path} has an empty summary"));
    }
    let details = bounded_text(details.trim(), REVIEW_MAX_FINDING_DETAILS_CHARS);
    let evidence = validate_evidence(evidence);
    let canonical_key = canonical_ledger_key(&path, &summary);
    let exact_matches = ledger
        .findings
        .iter()
        .filter(|finding| finding.canonical_key == canonical_key)
        .count();
    if exact_matches > 1 {
        return Err(format!(
            "create for {canonical_key} matches {exact_matches} findings; the canonical key is ambiguous"
        ));
    }
    if let Some(index) = matched_finding_index(ledger, &canonical_key, key_hint.as_deref()) {
        let matched_id = ledger.findings[index].finding_id.clone();
        let matched_key = ledger.findings[index].canonical_key.clone();
        if matched_key != canonical_key && key_used_by_other(ledger, &canonical_key, &matched_id) {
            return Err(format!(
                "create for {canonical_key} collides with another finding's canonical key"
            ));
        }
        let finding = &mut ledger.findings[index];
        if let Some(key_hint) = key_hint.as_deref() {
            push_alias(finding, key_hint);
        }
        if finding.canonical_key != canonical_key {
            let previous = finding.canonical_key.clone();
            finding.canonical_key = canonical_key;
            push_alias(finding, &previous);
        }
        finding.path = path;
        finding.severity = finding.severity.max(severity);
        finding.summary = summary;
        if !details.is_empty() {
            finding.details = details;
        }
        if !evidence.is_empty() {
            let mut merged = finding.evidence.clone();
            merged.extend(evidence);
            finding.evidence = dedupe_evidence(merged);
        }
        if last_seen_turn_id.is_some() {
            finding.last_seen_turn_id = last_seen_turn_id;
        }
        context.touch(finding);
        return Ok(());
    }
    let mut aliases = Vec::new();
    if let Some(key_hint) = key_hint
        .as_deref()
        .map(str::trim)
        .filter(|hint| !hint.is_empty())
    {
        if key_hint != canonical_key {
            aliases.push(key_hint.to_string());
        }
    }
    let finding = LedgerFinding {
        finding_id: format!("f_{}", uuid::Uuid::new_v4().simple()),
        canonical_key,
        aliases,
        path,
        severity,
        status: LedgerFindingStatus::Open,
        summary,
        details,
        evidence,
        evidence_fingerprint: context.workspace_fingerprint.to_string(),
        fix_attempts: 0,
        last_seen_turn_id,
        created_at: context.now,
        updated_at: context.now,
        updated_revision: context.revision_after,
    };
    ledger.findings.push(finding);
    context.applied += 1;
    Ok(())
}

fn apply_update(
    ledger: &mut ReviewLedger,
    context: &mut ApplyContext<'_>,
    finding_id: &str,
    aliases: Vec<String>,
    severity: Option<ReviewSeverity>,
    summary: Option<String>,
    details: Option<String>,
    evidence: Vec<ReviewEvidence>,
    last_seen_turn_id: Option<String>,
) -> Result<(), String> {
    let index = finding_index(ledger, finding_id)?;
    let (path, current_key) = (
        ledger.findings[index].path.clone(),
        ledger.findings[index].canonical_key.clone(),
    );
    let mut renamed = None;
    if let Some(summary) = summary {
        let summary = bounded_text(summary.trim(), REVIEW_MAX_FINDING_SUMMARY_CHARS);
        if summary.is_empty() {
            return Err(format!("update for {finding_id} has an empty summary"));
        }
        let canonical_key = canonical_ledger_key(&path, &summary);
        if canonical_key != current_key && key_used_by_other(ledger, &canonical_key, finding_id) {
            return Err(format!(
                "update for {finding_id} would collide with another finding's canonical key"
            ));
        }
        renamed = Some((summary, canonical_key));
    }
    let finding = &mut ledger.findings[index];
    for alias in aliases {
        push_alias(finding, &alias);
    }
    if let Some(severity) = severity {
        finding.severity = severity;
    }
    if let Some((summary, canonical_key)) = renamed {
        if summary != finding.summary {
            finding.summary = summary;
            let previous = finding.canonical_key.clone();
            finding.canonical_key = canonical_key;
            push_alias(finding, &previous);
        }
    }
    if let Some(details) = details {
        finding.details = bounded_text(details.trim(), REVIEW_MAX_FINDING_DETAILS_CHARS);
    }
    let evidence = validate_evidence(evidence);
    if !evidence.is_empty() {
        let mut merged = finding.evidence.clone();
        merged.extend(evidence);
        finding.evidence = dedupe_evidence(merged);
    }
    if last_seen_turn_id.is_some() {
        finding.last_seen_turn_id = last_seen_turn_id;
    }
    context.touch(finding);
    Ok(())
}

fn apply_merge(
    ledger: &mut ReviewLedger,
    context: &mut ApplyContext<'_>,
    survivor_id: &str,
    loser_id: &str,
) -> Result<(), String> {
    if survivor_id == loser_id {
        return Err("merge requires two different finding ids".to_string());
    }
    let survivor_index = finding_index(ledger, survivor_id)?;
    let loser_index = finding_index(ledger, loser_id)?;
    if !ledger.findings[survivor_index].status.is_open()
        || !ledger.findings[loser_index].status.is_open()
    {
        return Err(format!(
            "merge requires two open findings; {survivor_id} and {loser_id} are not both open"
        ));
    }
    let loser = ledger.findings.remove(loser_index);
    let survivor_index = if loser_index < survivor_index {
        survivor_index - 1
    } else {
        survivor_index
    };
    let survivor = &mut ledger.findings[survivor_index];
    let mut merged = survivor.evidence.clone();
    merged.extend(loser.evidence);
    survivor.evidence = dedupe_evidence(merged);
    let loser_key = loser.canonical_key.clone();
    for alias in loser.aliases {
        push_alias(survivor, &alias);
    }
    push_alias(survivor, &loser_key);
    if loser.last_seen_turn_id.is_some() {
        survivor.last_seen_turn_id = loser.last_seen_turn_id;
    }
    survivor.fix_attempts = survivor.fix_attempts.saturating_add(loser.fix_attempts);
    context.touch(survivor);
    Ok(())
}

fn apply_delete(
    ledger: &mut ReviewLedger,
    context: &mut ApplyContext<'_>,
    finding_id: &str,
    _reason: LedgerClosureReason,
    evidence: Vec<ReviewEvidence>,
) -> Result<(), String> {
    let index = finding_index(ledger, finding_id)?;
    if ledger.findings[index].status == LedgerFindingStatus::Fixing {
        return Err(format!(
            "finding {finding_id} has an active fix and cannot be deleted"
        ));
    }
    if validate_evidence(evidence).is_empty() {
        return Err(format!(
            "delete for {finding_id} requires current evidence that the finding is gone"
        ));
    }
    ledger.findings.remove(index);
    context.applied += 1;
    Ok(())
}

fn apply_reopen(
    ledger: &mut ReviewLedger,
    context: &mut ApplyContext<'_>,
    finding_id: &str,
    evidence: Vec<ReviewEvidence>,
    last_seen_turn_id: Option<String>,
) -> Result<(), String> {
    let index = finding_index(ledger, finding_id)?;
    let finding = &mut ledger.findings[index];
    if finding.status != LedgerFindingStatus::AwaitingVerification {
        return Err(format!(
            "finding {finding_id} is not awaiting verification and cannot be reopened"
        ));
    }
    let evidence = validate_evidence(evidence);
    if evidence.is_empty() {
        return Err(format!(
            "reopen for {finding_id} requires current evidence the finding is still present"
        ));
    }
    let mut merged = finding.evidence.clone();
    merged.extend(evidence);
    finding.evidence = dedupe_evidence(merged);
    finding.status = LedgerFindingStatus::Open;
    if last_seen_turn_id.is_some() {
        finding.last_seen_turn_id = last_seen_turn_id;
    }
    context.touch(finding);
    Ok(())
}

fn apply_operation(
    ledger: &mut ReviewLedger,
    context: &mut ApplyContext<'_>,
    operation: LedgerOperation,
) -> Result<(), String> {
    match operation {
        LedgerOperation::Create {
            key_hint,
            path,
            severity,
            summary,
            details,
            evidence,
            last_seen_turn_id,
        } => apply_create(
            ledger,
            context,
            key_hint,
            path,
            severity,
            summary,
            details,
            evidence,
            last_seen_turn_id,
        ),
        LedgerOperation::Update {
            finding_id,
            aliases,
            severity,
            summary,
            details,
            evidence,
            last_seen_turn_id,
        } => apply_update(
            ledger,
            context,
            &finding_id,
            aliases,
            severity,
            summary,
            details,
            evidence,
            last_seen_turn_id,
        ),
        LedgerOperation::Merge {
            survivor_id,
            loser_id,
        } => apply_merge(ledger, context, &survivor_id, &loser_id),
        LedgerOperation::Delete {
            finding_id,
            reason,
            evidence,
        } => apply_delete(ledger, context, &finding_id, reason, evidence),
        LedgerOperation::Reopen {
            finding_id,
            evidence,
            last_seen_turn_id,
        } => apply_reopen(ledger, context, &finding_id, evidence, last_seen_turn_id),
    }
}

/// Validate and apply one proposal to a ledger clone.
///
/// `targets` carries the Fix turn's finding ids for
/// [`LedgerApplyPolicy::FixVerification`] and is `None` for every other
/// policy. A verification operation naming an id outside the target list is
/// rejected.
///
/// # Errors
///
/// Returns a human-readable validation error. The caller must not commit the
/// ledger on an error: the proposal is all-or-nothing.
pub fn apply_proposal(
    ledger: &ReviewLedger,
    proposal: &LedgerApplyProposal,
    policy: LedgerApplyPolicy,
    targets: Option<&[String]>,
    workspace_fingerprint: &str,
    now: i64,
) -> Result<(ReviewLedger, ApplyOutcome), String> {
    if ledger.schema_version != REVIEW_LEDGER_SCHEMA_VERSION {
        return Err(format!(
            "ledger schema {} is not supported",
            ledger.schema_version
        ));
    }
    if let Some(tool) = proposal.tool.as_deref() {
        if tool != "ledger.apply" {
            return Err(format!(
                "unknown proposal tool {tool:?}; expected ledger.apply"
            ));
        }
    }
    if proposal.base_revision != ledger.revision {
        return Err(format!(
            "stale base revision {}; the ledger is at {}",
            proposal.base_revision, ledger.revision
        ));
    }
    if proposal.operations.is_empty() {
        return Ok((
            ledger.clone(),
            ApplyOutcome {
                revision: ledger.revision,
                applied: false,
                operations: 0,
                summary: proposal.summary.clone(),
            },
        ));
    }
    let mut next = ledger.clone();
    let mut context = ApplyContext {
        workspace_fingerprint,
        now,
        revision_after: ledger.revision.saturating_add(1),
        summary: proposal.summary.clone(),
        applied: 0,
    };
    for operation in &proposal.operations {
        if !policy.allows(operation) {
            return Err(format!(
                "{}: {} is not allowed; {}",
                policy.name(),
                LedgerApplyPolicy::operation_name(operation),
                policy.disallowed_reason()
            ));
        }
        if policy == LedgerApplyPolicy::FixVerification {
            let finding_id =
                LedgerApplyPolicy::operation_finding_id(operation).ok_or_else(|| {
                    format!(
                        "{}: {} does not name one target finding",
                        policy.name(),
                        LedgerApplyPolicy::operation_name(operation)
                    )
                })?;
            let is_target = targets
                .is_some_and(|targets| targets.iter().any(|target| target.as_str() == finding_id));
            if !is_target {
                return Err(format!(
                    "{}: finding {finding_id} is not a target of this Fix turn",
                    policy.name()
                ));
            }
        }
        apply_operation(&mut next, &mut context, operation.clone())
            .map_err(|error| format!("{}: {error}", policy.name()))?;
    }
    next.revision = context.revision_after;
    next.updated_at = now;
    if !workspace_fingerprint.is_empty() {
        next.workspace_fingerprint = Some(workspace_fingerprint.to_string());
    }
    let revision = next.revision;
    Ok((
        next,
        ApplyOutcome {
            revision,
            applied: true,
            operations: proposal.operations.len(),
            summary: context.summary,
        },
    ))
}

/// The proposal validator for the parse boundary: reject an empty answer and
/// unknown top-level shapes before any ledger read.
///
/// # Errors
///
/// Returns the protocol error when the proposal is structurally unusable.
pub fn validate_proposal_shape(proposal: &LedgerApplyProposal) -> Result<(), String> {
    if proposal.operations.len() > 512 {
        return Err(format!(
            "proposal has {} operations; the cap is 512",
            proposal.operations.len()
        ));
    }
    if proposal.missing_evidence.len() > 20 {
        return Err("proposal has more than 20 missing-evidence rows".to_string());
    }
    Ok(())
}
