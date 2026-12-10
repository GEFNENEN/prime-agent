//! The ledger Fix lifecycle and the two direct user actions (#72).
//!
//! One batch Fix is one normal host turn. The daemon moves every selected
//! open finding to `fixing` and increments its attempt counter in one locked
//! revision, then queues a host turn whose prompt lists those findings. The
//! turn's settle moves the still-fixing targets to `awaiting_verification`;
//! a failure or abort returns them to `open`. There is no continuation
//! record, continuation budget, or lifetime attempt cap.
//!
//! `Mark fixed` and `Won't fix` both delete the row immediately. Nothing is
//! persisted about the user's choice: a deleted finding id is never reused,
//! and a regression creates a new finding.

use std::collections::HashSet;
use std::fmt::Write as _;

use super::super::evidence::truncate_chars;
use super::super::schema::{now_ms, ReviewSeverity};
use super::schema::{LedgerFinding, LedgerFindingStatus, ReviewLedger};
use super::store::{LedgerStore, LedgerStoreError};

/// One committed ledger revision produced by a Fix or a user action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerMutation {
    pub revision: u64,
    pub generation: u64,
    pub session_id: String,
}

/// The result of one batch Fix start.
#[derive(Debug, Clone, PartialEq)]
pub struct FixStart {
    /// The rows that moved to `fixing`, in request order.
    pub findings: Vec<LedgerFinding>,
    /// Requested ids that are missing or no longer open.
    pub skipped: Vec<String>,
    /// `None` when no row changed and the ledger revision stayed put.
    pub mutation: Option<LedgerMutation>,
}

/// The result of one direct user delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerDelete {
    Deleted(LedgerMutation),
    NotFound,
}

/// Why a Fix or user action cannot reach the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerActionError {
    /// The runtime has no session binding.
    NotBound,
    /// The ledger cannot be read or written.
    Unavailable(String),
}

impl LedgerActionError {
    /// The client-facing reason.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::NotBound => "the review ledger is not bound to a session".to_string(),
            Self::Unavailable(reason) => reason.clone(),
        }
    }
}

fn unique_ids(finding_ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::with_capacity(finding_ids.len());
    for finding_id in finding_ids {
        let finding_id = finding_id.trim();
        if !finding_id.is_empty() && seen.insert(finding_id) {
            ids.push(finding_id.to_string());
        }
    }
    ids
}

fn ledger_mutation(ledger: &ReviewLedger, revision: u64) -> LedgerMutation {
    LedgerMutation {
        revision,
        generation: ledger.generation,
        session_id: ledger.session_id.clone(),
    }
}

/// Move every selected open finding to `fixing` and count the attempt.
///
/// A missing or non-open id is skipped, never started. When no selected row
/// is open, the ledger is left untouched and [`FixStart::mutation`] is
/// `None`; the caller answers `no_eligible_findings`.
///
/// # Errors
///
/// Returns [`LedgerStoreError`] when the ledger cannot be read or saved.
pub fn begin_fix(
    store: &LedgerStore,
    finding_ids: &[String],
) -> Result<FixStart, LedgerStoreError> {
    let ids = unique_ids(finding_ids);
    if ids.is_empty() {
        return Ok(FixStart {
            findings: Vec::new(),
            skipped: Vec::new(),
            mutation: None,
        });
    }
    let ledger = store.load()?;
    let has_open = ledger
        .findings
        .iter()
        .any(|finding| finding.status.is_open() && ids.iter().any(|id| id == &finding.finding_id));
    if !has_open {
        return Ok(FixStart {
            findings: Vec::new(),
            skipped: ids,
            mutation: None,
        });
    }
    store.update(|ledger| {
        let now = now_ms();
        let revision = ledger.revision.saturating_add(1);
        let mut findings = Vec::new();
        let mut skipped = Vec::new();
        for finding_id in &ids {
            let Some(finding) = ledger
                .findings
                .iter_mut()
                .find(|finding| &finding.finding_id == finding_id)
            else {
                skipped.push(finding_id.clone());
                continue;
            };
            if !finding.status.is_open() {
                skipped.push(finding_id.clone());
                continue;
            }
            finding.status = LedgerFindingStatus::Fixing;
            finding.fix_attempts = finding.fix_attempts.saturating_add(1);
            finding.updated_at = now;
            finding.updated_revision = revision;
            findings.push(finding.clone());
        }
        if findings.is_empty() {
            return Ok(FixStart {
                findings,
                skipped,
                mutation: None,
            });
        }
        ledger.revision = revision;
        ledger.updated_at = now;
        let mutation = ledger_mutation(ledger, revision);
        Ok(FixStart {
            findings,
            skipped,
            mutation: Some(mutation),
        })
    })
}

/// Settle the still-fixing targets after their host turn ended.
///
/// A normal settle moves them to `awaiting_verification`; a failure or abort
/// returns them to `open`. Targets no longer `fixing` (deleted or already
/// settled) are left alone.
///
/// # Errors
///
/// Returns [`LedgerStoreError`] when the ledger cannot be read or saved.
pub fn settle_fix(
    store: &LedgerStore,
    finding_ids: &[String],
    completed: bool,
) -> Result<Option<LedgerMutation>, LedgerStoreError> {
    let ids: HashSet<&str> = finding_ids.iter().map(String::as_str).collect();
    store.update(|ledger| {
        let now = now_ms();
        let revision = ledger.revision.saturating_add(1);
        let mut changed = 0usize;
        for finding in &mut ledger.findings {
            if ids.contains(finding.finding_id.as_str())
                && finding.status == LedgerFindingStatus::Fixing
            {
                finding.status = if completed {
                    LedgerFindingStatus::AwaitingVerification
                } else {
                    LedgerFindingStatus::Open
                };
                finding.updated_at = now;
                finding.updated_revision = revision;
                changed += 1;
            }
        }
        if changed == 0 {
            return Ok(None);
        }
        ledger.revision = revision;
        ledger.updated_at = now;
        Ok(Some(ledger_mutation(ledger, revision)))
    })
}

/// Delete one finding for `Mark fixed` or `Won't fix`.
///
/// Both actions are the same immediate delete, in any status. A deleted
/// finding id is never reused.
///
/// # Errors
///
/// Returns [`LedgerStoreError`] when the ledger cannot be read or saved.
pub fn delete_finding(
    store: &LedgerStore,
    finding_id: &str,
) -> Result<LedgerDelete, LedgerStoreError> {
    let finding_id = finding_id.trim().to_string();
    store.update(|ledger| {
        let Some(index) = ledger
            .findings
            .iter()
            .position(|finding| finding.finding_id == finding_id)
        else {
            return Ok(LedgerDelete::NotFound);
        };
        ledger.findings.remove(index);
        let now = now_ms();
        let revision = ledger.revision.saturating_add(1);
        ledger.revision = revision;
        ledger.updated_at = now;
        Ok(LedgerDelete::Deleted(ledger_mutation(ledger, revision)))
    })
}

fn severity_name(severity: ReviewSeverity) -> &'static str {
    match severity {
        ReviewSeverity::Blocker => "blocker",
        ReviewSeverity::Concern => "concern",
        ReviewSeverity::Nit => "nit",
    }
}

fn evidence_location(evidence: &super::super::schema::ReviewEvidence) -> String {
    let path = evidence.path.as_deref().unwrap_or("(no path)");
    match (evidence.line_start, evidence.line_end) {
        (Some(start), Some(end)) if start == end => format!("{path}:{start}"),
        (Some(start), Some(end)) => format!("{path}:{start}-{end}"),
        (Some(start), None) => format!("{path}:{start}"),
        _ => path.to_string(),
    }
}

/// The host turn's prompt: every selected finding with its evidence.
///
/// The ledger is read-only for the turn; the daemon records the settle.
#[must_use]
pub fn fix_turn_message(findings: &[LedgerFinding]) -> String {
    let mut text = String::from(
        "Fix the following review findings in this session.\n\n         The review ledger is read-only for this turn; the daemon records the result when the turn settles.\n         Change the workspace to address every item below, then summarize what changed.\n",
    );
    for (index, finding) in findings.iter().enumerate() {
        let _ = writeln!(
            text,
            "\n### {}. [{}] {} — {}",
            index + 1,
            severity_name(finding.severity),
            finding.path,
            finding.summary
        );
        let details = finding.details.trim();
        if !details.is_empty() {
            let _ = writeln!(text, "\n{details}");
        }
        if !finding.evidence.is_empty() {
            text.push_str("\nEvidence:\n");
            for evidence in &finding.evidence {
                let (excerpt, _) = truncate_chars(evidence.excerpt.trim(), 600);
                let _ = writeln!(text, "- {}: {}", evidence_location(evidence), excerpt);
            }
        }
    }
    text
}
