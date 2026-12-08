//! The atomic, locked `reviews/state.json` store.
//!
//! One file per session under the session artifact directory; no SQLite and
//! no second source of truth. Writers take `state.json.lock` (the existing
//! directory-lock protocol) around a load/mutate/save cycle, and the save is
//! a temp-file + fsync + rename with owner-only permissions. Loads are
//! all-or-nothing: a corrupt, oversized, foreign-session, or unknown-version
//! file fails closed instead of merging a partial model.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pa_core::platform::perms::create_dir_all_private;
use pa_core::platform::LockDir;

use super::merge::{
    self, BeginReviewRun, CompleteReviewRun, ReviewDecisionInput, ReviewRunOutcome,
};
use super::schema::{
    now_ms, ReviewContinuationKind, ReviewReadModel, ReviewState, REVIEWS_DIR_NAME,
    REVIEW_STATE_FILE_NAME, REVIEW_STATE_MAX_BYTES, REVIEW_STATE_SCHEMA_VERSION,
};

/// Lock staleness: long enough for one reviewer merge, short enough that a
/// crashed worker does not wedge the session.
const LOCK_STALE: Duration = Duration::from_secs(10);
const LOCK_ATTEMPTS: u32 = 50;
const LOCK_INTERVAL: Duration = Duration::from_millis(20);

/// The typed store failure. A corrupt or oversized state is never treated as
/// an empty/`pass` state.
#[derive(Debug, thiserror::Error)]
pub enum ReviewStoreError {
    #[error("review state I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("review state is corrupt: {0}")]
    Corrupt(String),
    #[error("review state schema version {0} is not supported")]
    UnsupportedVersion(u32),
    #[error("review state belongs to session {found}, not {expected}")]
    SessionMismatch { expected: String, found: String },
    #[error("review state is {size} bytes, over the {limit}-byte cap")]
    TooLarge { size: usize, limit: usize },
    #[error("review state lock is unavailable: {0}")]
    Locked(String),
    #[error("review state is invalid: {0}")]
    Invalid(String),
    #[error("review state serialization failed: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("review run {0} was not found")]
    RunNotFound(String),
    #[error("review run {0} is already active")]
    RunAlreadyActive(String),
    #[error("review run status is invalid: {0}")]
    InvalidRunStatus(String),
    #[error("review finding {0} was not found")]
    FindingNotFound(String),
    #[error("review finding {0} already has a continuation")]
    ContinuationAlreadySet(String),
    #[error("review decision is invalid: {0}")]
    InvalidDecision(String),
}

/// One session's review store. The session id is informational in the file
/// and a consistency gate on load: it prevents copying one session's state
/// onto another.
#[derive(Debug, Clone)]
pub struct ReviewStore {
    artifact_dir: PathBuf,
    session_id: String,
}

impl ReviewStore {
    /// Build the store for one session artifact directory (the directory that
    /// also holds the session sidecars, not the session file).
    #[must_use]
    pub fn new(artifact_dir: impl Into<PathBuf>, session_id: impl Into<String>) -> Self {
        Self {
            artifact_dir: artifact_dir.into(),
            session_id: session_id.into(),
        }
    }

    /// `<artifact-dir>/reviews/state.json`.
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        self.artifact_dir
            .join(REVIEWS_DIR_NAME)
            .join(REVIEW_STATE_FILE_NAME)
    }

    /// The session id this store enforces.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Load and validate the state. A missing file is an empty unwritten
    /// state; a corrupt, foreign, oversized, or unknown-version file is an
    /// error.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the file cannot be read or fails the
    /// schema/consistency checks.
    pub fn load(&self) -> Result<ReviewState, ReviewStoreError> {
        let path = self.state_path();
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ReviewState::empty(self.session_id.clone()));
            }
            Err(error) => return Err(ReviewStoreError::Io(error)),
        };
        let size = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
        if size > REVIEW_STATE_MAX_BYTES {
            return Err(ReviewStoreError::TooLarge {
                size,
                limit: REVIEW_STATE_MAX_BYTES,
            });
        }
        let bytes = std::fs::read(&path)?;
        if bytes.len() > REVIEW_STATE_MAX_BYTES {
            return Err(ReviewStoreError::TooLarge {
                size: bytes.len(),
                limit: REVIEW_STATE_MAX_BYTES,
            });
        }
        let state: ReviewState = serde_json::from_slice(&bytes)
            .map_err(|error| ReviewStoreError::Corrupt(error.to_string()))?;
        if state.schema_version != REVIEW_STATE_SCHEMA_VERSION {
            return Err(ReviewStoreError::UnsupportedVersion(state.schema_version));
        }
        if state.session_id != self.session_id {
            return Err(ReviewStoreError::SessionMismatch {
                expected: self.session_id.clone(),
                found: state.session_id,
            });
        }
        validate_state(&state)?;
        Ok(state)
    }

    /// Lock, load, mutate, cap, and atomically save. The closure's error
    /// aborts the write; caps run before the save, so the file never exceeds
    /// 2 MiB and a too-large open ledger fails closed.
    ///
    /// # Errors
    ///
    /// Returns the closure's [`ReviewStoreError`], a lock failure, or a
    /// load/save/schema failure.
    pub fn update<R>(
        &self,
        update: impl FnOnce(&mut ReviewState) -> Result<R, ReviewStoreError>,
    ) -> Result<R, ReviewStoreError> {
        let path = self.state_path();
        if let Some(parent) = path.parent() {
            create_dir_all_private(parent)?;
        }
        let lock = LockDir::acquire_owned_retrying(&path, LOCK_STALE, LOCK_ATTEMPTS, LOCK_INTERVAL)
            .map_err(|error| ReviewStoreError::Locked(error.to_string()))?;
        let mut state = self.load()?;
        let result = update(&mut state)?;
        merge::enforce_caps(&mut state)?;
        validate_state(&state)?;
        lock.ensure_owned()?;
        self.save(&state)?;
        Ok(result)
    }

    /// The client read model (findings with their decision projection).
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the file cannot be loaded.
    pub fn read_model(&self) -> Result<ReviewReadModel, ReviewStoreError> {
        Ok(self.load()?.read_model())
    }

    /// Start a run through the locked store.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn begin_run(&self, request: BeginReviewRun) -> Result<String, ReviewStoreError> {
        self.update(|state| merge::begin_run(state, request))
    }

    /// Complete a run through the locked store.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn complete_run(
        &self,
        completion: CompleteReviewRun,
    ) -> Result<ReviewRunOutcome, ReviewStoreError> {
        self.update(|state| merge::complete_run(state, completion))
    }

    /// Delete one failed or incomplete terminal run through the locked store.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn delete_run(&self, run_id: &str, now: i64) -> Result<(), ReviewStoreError> {
        self.update(|state| merge::delete_run(state, run_id, now))
    }

    /// Record a user decision through the locked store.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn record_decision(
        &self,
        input: ReviewDecisionInput,
    ) -> Result<Option<String>, ReviewStoreError> {
        self.update(|state| merge::record_decision(state, input))
    }

    /// Advance the generation/source-sequence fence.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn advance_generation(
        &self,
        generation: u64,
        source_seq: u64,
        now: i64,
    ) -> Result<bool, ReviewStoreError> {
        self.update(|state| {
            Ok(merge::advance_generation(
                state, generation, source_seq, now,
            ))
        })
    }

    /// Expire pending advice at the 24-hour TTL.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn expire_deliveries(&self, now: i64) -> Result<usize, ReviewStoreError> {
        self.update(|state| Ok(merge::expire_deliveries(state, now)))
    }

    /// Deliver pending advice that still matches the workspace fingerprint.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn mark_delivered(
        &self,
        now: i64,
        current_fingerprint: &str,
    ) -> Result<Vec<String>, ReviewStoreError> {
        self.update(|state| Ok(merge::mark_delivered(state, now, current_fingerprint)))
    }

    /// Mark pending advice stale after a review generation change.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn stale_pending_deliveries(&self, now: i64) -> Result<usize, ReviewStoreError> {
        self.update(|state| Ok(merge::stale_pending_deliveries(state, now)))
    }

    /// Re-arm cancelled or expired advice for open findings after re-enabling
    /// the reviewer.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn rearm_open_deliveries(&self, now: i64) -> Result<usize, ReviewStoreError> {
        self.update(|state| Ok(merge::rearm_open_deliveries(state, now)))
    }

    /// Cancel pending delivery (reviewer off).
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn cancel_pending_deliveries(&self, now: i64) -> Result<usize, ReviewStoreError> {
        self.update(|state| Ok(merge::cancel_pending_deliveries(state, now)))
    }

    /// Record the one continuation a finding chain may receive.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn set_continuation(
        &self,
        finding_id: &str,
        kind: ReviewContinuationKind,
        run_id: Option<String>,
        turn_id: Option<String>,
        now: i64,
    ) -> Result<(), ReviewStoreError> {
        self.update(|state| merge::set_continuation(state, finding_id, kind, run_id, turn_id, now))
    }

    /// Record one host continuation turn for several chains and mark their
    /// advice delivered in the same locked update.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn start_continuations(
        &self,
        finding_ids: &[String],
        kind: ReviewContinuationKind,
        turn_id: &str,
        now: i64,
    ) -> Result<Vec<String>, ReviewStoreError> {
        self.update(|state| {
            Ok(merge::start_continuations(
                state,
                finding_ids,
                kind,
                turn_id,
                now,
            ))
        })
    }

    /// Cancel the one active run (reviewer off) without applying anything.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn cancel_running_runs(&self, now: i64, reason: &str) -> Result<usize, ReviewStoreError> {
        self.update(|state| Ok(merge::cancel_running_runs(state, now, reason)))
    }

    /// On daemon restart, a running run with no live process becomes
    /// `interrupted` and applies nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn interrupt_running_runs(&self, now: i64) -> Result<usize, ReviewStoreError> {
        self.update(|state| Ok(merge::interrupt_running_runs(state, now)))
    }

    /// Record the workspace fingerprint accepted by a completed review.
    /// The lifecycle (#56) compares it with the current worktree before
    /// delivering findings; a pass updates it too, because the next review
    /// is diffed from the last accepted input.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] from the locked update.
    pub fn set_workspace_fingerprint(
        &self,
        fingerprint: &str,
        now: i64,
    ) -> Result<bool, ReviewStoreError> {
        if fingerprint.trim().is_empty() {
            return Ok(false);
        }
        self.update(|state| {
            if state.workspace_fingerprint.as_deref() == Some(fingerprint) {
                return Ok(false);
            }
            state.revision = state.revision.saturating_add(1);
            state.updated_at = now;
            state.workspace_fingerprint = Some(fingerprint.to_string());
            Ok(true)
        })
    }

    /// The current time in the schema's epoch-millisecond unit.
    #[must_use]
    pub fn now() -> i64 {
        now_ms()
    }

    fn save(&self, state: &ReviewState) -> Result<(), ReviewStoreError> {
        let mut content = serde_json::to_string_pretty(state)?;
        content.push('\n');
        if content.len() > REVIEW_STATE_MAX_BYTES {
            return Err(ReviewStoreError::TooLarge {
                size: content.len(),
                limit: REVIEW_STATE_MAX_BYTES,
            });
        }
        atomic_write_private(&self.state_path(), &content)?;
        Ok(())
    }
}

/// Durable private write: a fresh temp file, fsync, rename onto the target,
/// then a directory sync. A torn write never replaces a loadable state, and
/// the rename carries the temp's owner-only mode onto the target.
pub(crate) fn atomic_write_private(path: &Path, content: &str) -> std::io::Result<()> {
    let temp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        pa_core::platform::perms::set_private_mode(&mut options);
        let mut file = options.open(&temp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        pa_core::platform::rename_onto(&temp, path)?;
        pa_core::platform::fs::sync_directory(path.parent().unwrap_or_else(|| Path::new(".")))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn validate_state(state: &ReviewState) -> Result<(), ReviewStoreError> {
    if state.schema_version != REVIEW_STATE_SCHEMA_VERSION {
        return Err(ReviewStoreError::UnsupportedVersion(state.schema_version));
    }
    let mut finding_ids = HashSet::new();
    for finding in &state.findings {
        if !finding_ids.insert(finding.finding_id.as_str()) {
            return Err(ReviewStoreError::Invalid(format!(
                "duplicate finding id {}",
                finding.finding_id
            )));
        }
        if finding.updated_revision > state.revision {
            return Err(ReviewStoreError::Invalid(format!(
                "finding {} is newer than the state revision",
                finding.finding_id
            )));
        }
        if finding.delivery.status == super::schema::ReviewDeliveryStatus::Pending {
            if finding.status != super::schema::ReviewFindingStatus::Open {
                return Err(ReviewStoreError::Invalid(format!(
                    "non-open finding {} has pending delivery",
                    finding.finding_id
                )));
            }
            if finding.delivery.expires_at.is_none() {
                return Err(ReviewStoreError::Invalid(format!(
                    "pending finding {} has no expiry",
                    finding.finding_id
                )));
            }
        }
    }
    let mut run_ids = HashSet::new();
    for run in &state.runs {
        if !run_ids.insert(run.run_id.as_str()) {
            return Err(ReviewStoreError::Invalid(format!(
                "duplicate run id {}",
                run.run_id
            )));
        }
        if run.status.is_running() != run.finished_at.is_none() {
            return Err(ReviewStoreError::Invalid(format!(
                "run {} has an inconsistent finish time",
                run.run_id
            )));
        }
    }
    if let Some(active_run_id) = &state.active_run_id {
        let active = state.runs.iter().find(|run| run.run_id == *active_run_id);
        if !active.is_some_and(|run| run.status.is_running()) {
            return Err(ReviewStoreError::Invalid(format!(
                "active run {active_run_id} is not running"
            )));
        }
    }
    Ok(())
}

/// The state file path for a session artifact directory; the lifecycle and
/// the read model share this one derivation.
#[must_use]
pub fn review_state_path(artifact_dir: &Path) -> PathBuf {
    artifact_dir
        .join(REVIEWS_DIR_NAME)
        .join(REVIEW_STATE_FILE_NAME)
}
