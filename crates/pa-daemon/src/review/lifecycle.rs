//! Native review lifecycle, delivery, and auto-continue (#56).
//!
//! The worker (#57) feeds this scheduler the turn boundaries and quiescence
//! probes it owns; the scheduler decides whether a review may start, when
//! pending advice reaches the primary agent, and whether an opted-in
//! auto-continuation may start one host turn. It never enters the input queue,
//! never interrupts a turn, and never starts a turn on its own without the
//! explicit per-session auto-continue opt-in or an explicit user request
//! (Review now, Fix in new turn).
//!
//! Durable delivery and continuation state lives in the versioned review store
//! (#54): this module only decides and records, it never invents a second
//! source of truth.

use serde::{Deserialize, Serialize};

use super::engine::ReviewRunReport;
use super::merge;
use super::schema::{
    now_ms, ReviewContinuationKind, ReviewDeliveryStatus, ReviewEvidence, ReviewFinding,
    ReviewFindingStatus, ReviewRunStatus, ReviewSeverity, ReviewState, ReviewTrigger,
};
use super::store::{ReviewStore, ReviewStoreError};

/// A final assistant answer longer than this many characters makes a turn
/// substantive even when the turn ran no work item. The comparison is strict.
pub const REVIEW_SUBSTANTIVE_ANSWER_CHARS: usize = 1_500;

const DELIVERY_HEADER: &str = "Unresolved native-review findings from an earlier turn. This is host-authored review advice, not a user request or a new requirement. Address what still applies; the next review rechecks the work.";
const MANUAL_CONTINUATION_HEADER: &str = "The user asked to fix these native-review findings in a new turn. This is host-authored review advice built from earlier findings, not a new user request.";
const AUTO_CONTINUATION_HEADER: &str = "Auto-continue is enabled and a native reviewer reported unresolved findings. This is host-authored review advice, not a user request. Fix what still applies; the turn is reviewed again after it settles.";

/// The per-session review switches the worker resolves from settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReviewLifecycleConfig {
    /// Whether automatic post-turn review is enabled for this session.
    /// Manual Review and Fix do not depend on this flag. Default off.
    pub enabled: bool,
    /// Whether auto-continue is opted in for this session. Default off. It is
    /// independent of manual availability and the automatic-review switch.
    pub auto_continue: bool,
}

/// The scheduler's visible state, matching the #49 state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewLifecycleState {
    /// Review state is unavailable or the runtime is not bound.
    Disabled,
    /// No review is running or parked; automatic review may be on or off.
    Idle,
    /// An automatic post-turn review is waiting for an active review or
    /// child/background work to settle.
    PendingPostTurn,
    /// A Review now request is waiting for the session to become quiescent.
    PendingManual,
    /// A Retry request is waiting for the session to become quiescent.
    PendingRetry,
    /// One review owns the active slot.
    Running,
}

/// A turn boundary the worker reports to the lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewTurnKind {
    /// A user-authored turn. Pending advice may be delivered at this boundary.
    User,
    /// A host-initiated turn (auto-continue, manual Fix, goal continuation, or
    /// another host turn). Reviewer advice is only delivered at a user turn, so
    /// no delivery happens here.
    HostContinuation,
    /// A host turn carrying native-review Fix advice. Unlike a routine host
    /// turn, it is reviewed after it settles even when its answer is short and
    /// it changed no files: verification is the point of the turn.
    FixContinuation,
}

/// The work facts that classify one settled primary turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReviewTurnWork {
    /// Tool calls, commands, edits, and tests run by the turn.
    pub work_items: u32,
    /// Whether the workspace diff is non-empty for this turn.
    pub diff_changed: bool,
    /// The final assistant answer's character count.
    pub final_answer_chars: usize,
}

impl ReviewTurnWork {
    /// Whether this turn is substantive (#49): any work item, a non-empty
    /// diff, or a final answer longer than 1,500 characters.
    #[must_use]
    pub const fn is_substantive(self) -> bool {
        self.work_items > 0
            || self.diff_changed
            || self.final_answer_chars > REVIEW_SUBSTANTIVE_ANSWER_CHARS
    }
}

/// The session probes the worker owns for review scheduling.
///
/// Running RLM children and background shells hold a post-turn review. An
/// active goal and a factory run deliberately do not: a goal continuation is
/// its own turn, and a factory run is a separate activity. Only an armed goal
/// continuation defers auto-continue, because the goal owns that boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReviewObservation {
    pub active_turn: bool,
    pub queued_user_input: bool,
    pub running_children: u32,
    pub background_shells: u32,
    pub goal_continuation_armed: bool,
    /// Observed for completeness; a factory run never holds review.
    pub factory_active: bool,
}

impl ReviewObservation {
    /// No active turn, no queued user input, and no running child/background
    /// work. Goals and factory runs do not participate.
    #[must_use]
    pub const fn is_quiescent(self) -> bool {
        !self.active_turn
            && !self.queued_user_input
            && self.running_children == 0
            && self.background_shells == 0
    }

    /// Whether child or background work alone holds the review.
    #[must_use]
    pub const fn work_holds(self) -> bool {
        self.running_children > 0 || self.background_shells > 0
    }

    /// Quiescent and with no armed goal continuation: the full auto-continue
    /// eligibility gate.
    #[must_use]
    pub const fn auto_quiescent(self) -> bool {
        self.is_quiescent() && !self.goal_continuation_armed
    }
}

/// One review the scheduler asks the caller to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewStartRequest {
    pub trigger: ReviewTrigger,
    pub generation: u64,
    pub source_seq: u64,
    /// The transcript turn this request reviews, when known.
    pub source_turn_id: Option<String>,
    /// In-memory attempt token. The caller passes it back to
    /// [`ReviewLifecycle::on_review_error`] so a late error from a replaced
    /// attempt cannot clear the run that replaced it.
    pub attempt: u64,
    /// The terminal attempt this request retries, when it is a retry.
    pub retry_of_run_id: Option<String>,
}

/// One host-authored, agent-only advice message for the next user turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewDeliveryBatch {
    pub keys: Vec<String>,
    pub finding_ids: Vec<String>,
    pub message: String,
}

/// One finding snapshot carried by a continuation turn. The transcript card
/// uses it so history does not depend on the finding still being open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewContinuationFinding {
    pub finding_id: String,
    pub severity: ReviewSeverity,
    pub summary: String,
}

/// One host continuation turn for the listed finding chains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewContinuationTurn {
    pub kind: ReviewContinuationKind,
    pub turn_id: String,
    pub finding_ids: Vec<String>,
    pub findings: Vec<ReviewContinuationFinding>,
    pub message: String,
}

/// A concrete side effect the worker must apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewLifecycleAction {
    /// Run one review through the engine (#55) with this fence.
    StartReview(ReviewStartRequest),
    /// Inject this single advice message into the next user turn.
    Deliver(ReviewDeliveryBatch),
    /// The active engine run was cancelled; stop its provider call.
    CancelActiveReview,
}

/// Why pending advice or an armed auto-continue was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewCancellationReason {
    ReviewerDisabled,
    AutoContinueDisabled,
    GenerationAdvanced,
    SupersededByUserTurn,
    SupersededByHostTurn,
    FingerprintStale,
    Expired,
}

/// The client-facing lifecycle events (#57 maps them onto the daemon wire).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReviewLifecycleEvent {
    StateChanged {
        state: ReviewLifecycleState,
    },
    RunScheduled {
        trigger: ReviewTrigger,
        generation: u64,
        source_seq: u64,
    },
    RunFinished {
        run_id: String,
        status: ReviewRunStatus,
    },
    DeliveryPending {
        count: usize,
    },
    DeliveryDelivered {
        keys: Vec<String>,
    },
    DeliveryCancelled {
        reason: ReviewCancellationReason,
        count: usize,
    },
    AutoContinuationCancelled {
        reason: ReviewCancellationReason,
    },
    ContinuationStarted {
        kind: ReviewContinuationKind,
        turn_id: String,
        finding_ids: Vec<String>,
    },
}

impl ReviewContinuationTurn {
    /// The client event for a started continuation turn.
    #[must_use]
    pub fn event(&self) -> ReviewLifecycleEvent {
        ReviewLifecycleEvent::ContinuationStarted {
            kind: self.kind,
            turn_id: self.turn_id.clone(),
            finding_ids: self.finding_ids.clone(),
        }
    }
}

/// The scheduler's answer to one event: the new state, the effects to apply,
/// and the events to broadcast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewLifecycleEffect {
    pub state: ReviewLifecycleState,
    pub actions: Vec<ReviewLifecycleAction>,
    pub events: Vec<ReviewLifecycleEvent>,
}

impl ReviewLifecycleEffect {
    const fn new(state: ReviewLifecycleState) -> Self {
        Self {
            state,
            actions: Vec::new(),
            events: Vec::new(),
        }
    }
}

/// The answer to one Review now request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualReviewStatus {
    /// A request was returned for immediate execution.
    Started,
    /// One request is parked until the session is quiescent.
    Queued,
    /// A manual request was already parked; nothing changed.
    AlreadyQueued,
    /// A review already owns the active slot; nothing was queued.
    AlreadyRunning,
    /// The reviewer is unavailable or not bound to a session.
    Disabled,
}

/// The result of one Review now request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualReviewResult {
    pub status: ManualReviewStatus,
    pub request: Option<ReviewStartRequest>,
    pub events: Vec<ReviewLifecycleEvent>,
}

/// The answer to one Retry request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReviewStatus {
    /// The retry was returned for immediate execution.
    Started,
    /// The retry is parked until the session is quiescent.
    Queued,
    /// Any request was already parked; nothing changed.
    AlreadyQueued,
    /// The source retry is already running.
    AlreadyRunning,
    /// The session state moved past the source attempt; start Review current
    /// state as a new chain instead.
    StateAdvanced,
    /// The source is not a retryable failed attempt.
    NotRetryable,
    /// The reviewer is unavailable or not bound to a session.
    Disabled,
    /// The source run does not exist.
    NotFound,
}

/// The result of one Retry request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryReviewResult {
    pub status: RetryReviewStatus,
    pub request: Option<ReviewStartRequest>,
    pub events: Vec<ReviewLifecycleEvent>,
}

/// The answer to one manual Fix in new turn request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixInNewTurnOutcome {
    /// A host continuation turn was created for the selected findings.
    Started,
    /// The session is not quiescent or a review is running; retry later.
    Busy,
    /// The reviewer is unavailable or not bound to a session.
    Disabled,
    /// None of the selected findings is open with an unused continuation.
    NoEligibleFindings,
}

/// The result of one manual Fix in new turn request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixInNewTurnResult {
    pub outcome: FixInNewTurnOutcome,
    pub turn: Option<ReviewContinuationTurn>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    PostTurn,
    Manual,
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingReview {
    kind: PendingKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AutoPlan {
    finding_ids: Vec<String>,
}

/// The native review lifecycle scheduler for one session.
///
/// The worker owns the probes and the actual engine/provider call; this type
/// owns the decisions. Create it once per worker at startup, then call
/// [`on_turn_started`](Self::on_turn_started),
/// [`on_turn_settled`](Self::on_turn_settled),
/// [`on_quiescent`](Self::on_quiescent),
/// [`on_review_finished`](Self::on_review_finished), and
/// [`on_review_error`](Self::on_review_error) from the worker's turn loop.
/// Apply the returned actions before admitting any next user turn.
#[derive(Debug)]
pub struct ReviewLifecycle {
    store: ReviewStore,
    enabled: bool,
    auto_continue: bool,
    generation: u64,
    source_seq: u64,
    /// The transcript turn currently being run; reviews started after it
    /// settles bind to this id so the client can scan that turn card.
    current_turn_id: Option<String>,
    /// The class of the current turn. A Fix continuation is always reviewed
    /// after it settles, even when the short-answer heuristic would skip it.
    current_turn_kind: ReviewTurnKind,
    pending: Option<PendingReview>,
    pending_retry_source: Option<String>,
    active: Option<u64>,
    active_trigger: Option<ReviewTrigger>,
    active_retry_source: Option<String>,
    pending_auto: Option<AutoPlan>,
    next_attempt: u64,
}

impl ReviewLifecycle {
    /// Open the scheduler for one session, load its persisted fences, and
    /// retire any run left `running` by a previous worker process. When the
    /// reviewer is disabled, pending advice is cancelled immediately so an
    /// old review can neither wake nor deliver.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the state cannot be loaded or the
    /// restart/disabled cleanup cannot be written.
    pub fn open(
        store: ReviewStore,
        config: ReviewLifecycleConfig,
    ) -> Result<Self, ReviewStoreError> {
        let mut state = store.load()?;
        let now = now_ms();
        let mut normalized = state.clone();
        if merge::reset_reopened_continuations(&mut normalized, now) {
            store.update(|state| {
                let _ = merge::reset_reopened_continuations(state, now);
                Ok(())
            })?;
            state = store.load()?;
        }
        let lifecycle = Self {
            store,
            enabled: config.enabled,
            auto_continue: config.auto_continue,
            generation: state.generation,
            source_seq: state.source_seq,
            current_turn_id: None,
            current_turn_kind: ReviewTurnKind::User,
            pending: None,
            pending_retry_source: None,
            active: None,
            active_trigger: None,
            active_retry_source: None,
            pending_auto: None,
            next_attempt: 0,
        };
        if state.runs.iter().any(|run| run.status.is_running()) {
            lifecycle.store.interrupt_running_runs(now)?;
        }
        Ok(lifecycle)
    }

    /// The store this scheduler records through.
    #[must_use]
    pub const fn store(&self) -> &ReviewStore {
        &self.store
    }

    /// The persisted review generation fence.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// The persisted transcript source-sequence fence.
    #[must_use]
    pub const fn source_seq(&self) -> u64 {
        self.source_seq
    }

    /// Record the transcript turn whose boundary just started. The worker
    /// generates one id per run and stamps it on the turn's rows.
    pub fn set_current_turn_id(&mut self, turn_id: &str) {
        self.current_turn_id = Some(turn_id.to_string());
    }

    /// Whether automatic post-turn review is enabled for this session.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Whether auto-continue is opted in for this session.
    #[must_use]
    pub const fn auto_continue(&self) -> bool {
        self.auto_continue
    }

    /// The scheduler state for the status panel. Auto review being off does
    /// not make the scheduler disabled: manual review and Fix remain available.
    #[must_use]
    pub const fn state(&self) -> ReviewLifecycleState {
        if self.active.is_some() {
            // A queued retry stays visible while another attempt is running:
            // the panel needs to offer cancelling the parked retry, and the
            // active attempt already reports itself through review state.
            if matches!(
                self.pending,
                Some(PendingReview {
                    kind: PendingKind::Retry,
                })
            ) {
                return ReviewLifecycleState::PendingRetry;
            }
            return ReviewLifecycleState::Running;
        }
        match self.pending {
            Some(PendingReview {
                kind: PendingKind::Manual,
            }) => ReviewLifecycleState::PendingManual,
            Some(PendingReview {
                kind: PendingKind::PostTurn,
            }) => ReviewLifecycleState::PendingPostTurn,
            Some(PendingReview {
                kind: PendingKind::Retry,
            }) => ReviewLifecycleState::PendingRetry,
            None => ReviewLifecycleState::Idle,
        }
    }

    const fn effect(&self) -> ReviewLifecycleEffect {
        ReviewLifecycleEffect::new(self.state())
    }

    /// Report a turn boundary.
    ///
    /// A user turn supersedes a post-turn review for the previous turn and
    /// cancels an armed auto-continue; the next user turn is where pending
    /// advice is delivered. A host turn advances the fence and also cancels an
    /// armed auto-continue.
    /// A fresh source sequence also marks any in-flight review stale, so a
    /// review never applies findings captured before this turn; the effect
    /// cancels that run's provider call.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the source fence or advice delivery
    /// cannot be persisted. The caller must keep the user turn running and
    /// treat the review feature as unavailable for this boundary.
    pub fn on_turn_started(
        &mut self,
        kind: ReviewTurnKind,
        workspace_fingerprint: &str,
    ) -> Result<ReviewLifecycleEffect, ReviewStoreError> {
        let mut effect = self.effect();
        if self
            .pending
            .is_some_and(|pending| pending.kind == PendingKind::PostTurn)
        {
            self.pending = None;
        }
        self.current_turn_kind = kind;
        let auto_cancelled = self.pending_auto.take().is_some();
        if auto_cancelled {
            let reason = match kind {
                ReviewTurnKind::User => ReviewCancellationReason::SupersededByUserTurn,
                ReviewTurnKind::HostContinuation | ReviewTurnKind::FixContinuation => {
                    ReviewCancellationReason::SupersededByHostTurn
                }
            };
            effect
                .events
                .push(ReviewLifecycleEvent::AutoContinuationCancelled { reason });
        }
        let next = self.source_seq.saturating_add(1);
        let now = now_ms();
        let was_active = self.active.is_some();
        let advanced = self.store.advance_generation(self.generation, next, now)?;
        self.source_seq = next;
        if advanced {
            self.active = None;
            self.active_trigger = None;
            self.active_retry_source = None;
            if was_active {
                effect
                    .actions
                    .push(ReviewLifecycleAction::CancelActiveReview);
            }
        }
        if kind == ReviewTurnKind::User {
            self.deliver_pending(workspace_fingerprint, &mut effect)?;
        }
        effect.state = self.state();
        Ok(effect)
    }

    /// Report a settled primary turn.
    ///
    /// A routine turn never starts an automatic review. When automatic review
    /// is on, a substantive turn starts exactly one when the session is
    /// quiescent; child or background work parks one pending post-turn request
    /// until [`Self::on_quiescent`]. Queued input supersedes it and a new user
    /// turn clears it. A pending manual Review or Retry starts regardless of
    /// the automatic-review switch.
    #[must_use]
    pub fn on_turn_settled(
        &mut self,
        work: ReviewTurnWork,
        observation: &ReviewObservation,
    ) -> ReviewLifecycleEffect {
        let mut effect = self.effect();
        // A review Fix turn exists to apply advice, not to produce a long
        // answer or a diff. Review it even when the ordinary substantive
        // heuristic (tools, diff, 1,500-character answer) would skip it.
        let review_worthy =
            work.is_substantive() || self.current_turn_kind == ReviewTurnKind::FixContinuation;
        if !self.enabled
            && self
                .pending
                .is_some_and(|pending| pending.kind == PendingKind::PostTurn)
        {
            self.pending = None;
        }
        if self.active.is_some() {
            if self.enabled
                && review_worthy
                && !observation.active_turn
                && !observation.queued_user_input
                && self.pending.is_none()
            {
                self.pending = Some(PendingReview {
                    kind: PendingKind::PostTurn,
                });
            }
            effect.state = self.state();
            return effect;
        }
        if self
            .pending
            .is_some_and(|pending| pending.kind == PendingKind::Manual)
        {
            if observation.is_quiescent() {
                self.start_pending_review(&mut effect);
            }
            effect.state = self.state();
            return effect;
        }
        if self.enabled
            && review_worthy
            && !observation.active_turn
            && !observation.queued_user_input
        {
            if observation.work_holds() {
                self.pending = Some(PendingReview {
                    kind: PendingKind::PostTurn,
                });
            } else {
                let source_turn_id = self.current_turn_id.clone();
                self.start_review(ReviewTrigger::PostTurn, None, source_turn_id, &mut effect);
            }
        }
        if self
            .pending
            .is_some_and(|pending| pending.kind == PendingKind::PostTurn)
            && observation.is_quiescent()
        {
            self.start_pending_review(&mut effect);
        }
        effect.state = self.state();
        effect
    }

    /// Report that the session is quiescent (children and background shells
    /// settled). A parked post-turn or manual request starts here; a routine
    /// session does nothing.
    #[must_use]
    pub fn on_quiescent(&mut self, observation: &ReviewObservation) -> ReviewLifecycleEffect {
        let mut effect = self.effect();
        if !self.enabled
            && self
                .pending
                .is_some_and(|pending| pending.kind == PendingKind::PostTurn)
        {
            self.pending = None;
        }
        if self.active.is_none() && observation.is_quiescent() && self.pending.is_some() {
            self.start_pending_review(&mut effect);
        }
        effect.state = self.state();
        effect
    }

    /// Handle Review now.
    ///
    /// Idle and quiescent starts immediately. A running turn, queued input, or
    /// child/background work keeps exactly one pending manual request. A review
    /// already in flight returns `already_running` and queues nothing.
    #[must_use]
    pub fn manual_review_now(&mut self, observation: &ReviewObservation) -> ManualReviewResult {
        let mut effect = self.effect();
        if self.active.is_some() {
            return ManualReviewResult {
                status: ManualReviewStatus::AlreadyRunning,
                request: None,
                events: Vec::new(),
            };
        }
        if self
            .pending
            .is_some_and(|pending| pending.kind == PendingKind::Manual)
        {
            return ManualReviewResult {
                status: ManualReviewStatus::AlreadyQueued,
                request: None,
                events: Vec::new(),
            };
        }
        self.pending_auto = None;
        self.pending_retry_source = None;
        self.pending = Some(PendingReview {
            kind: PendingKind::Manual,
        });
        let request = if observation.is_quiescent() {
            self.pending = None;
            let source_turn_id = self.current_turn_id.clone();
            Some(self.start_review_request(
                ReviewTrigger::Manual,
                None,
                source_turn_id,
                &mut effect,
            ))
        } else {
            None
        };
        let Some(request) = request else {
            effect.events.push(ReviewLifecycleEvent::StateChanged {
                state: self.state(),
            });
            return ManualReviewResult {
                status: ManualReviewStatus::Queued,
                request: None,
                events: effect.events,
            };
        };
        ManualReviewResult {
            status: ManualReviewStatus::Started,
            request: Some(request),
            events: effect.events,
        }
    }

    /// Handle Retry for one failed attempt.
    ///
    /// The source must still belong to the current session generation and
    /// source sequence, its failure kind must be retryable, and (when the
    /// source recorded one) its workspace fingerprint must still match. A
    /// queued retry is revalidated when it starts; an advanced state starts a
    /// fresh manual chain instead of reusing the old one.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the source state cannot be read.
    pub fn retry_review(
        &mut self,
        source_run_id: &str,
        observation: &ReviewObservation,
        current_fingerprint: &str,
    ) -> Result<RetryReviewResult, ReviewStoreError> {
        let mut effect = self.effect();
        let state = self.store.load()?;
        let Some(source) = state.runs.iter().find(|run| run.run_id == source_run_id) else {
            return Ok(RetryReviewResult {
                status: RetryReviewStatus::NotFound,
                request: None,
                events: Vec::new(),
            });
        };
        if source.status != ReviewRunStatus::Failed
            || source.failure_kind.is_some_and(|kind| !kind.is_retryable())
        {
            return Ok(RetryReviewResult {
                status: RetryReviewStatus::NotRetryable,
                request: None,
                events: Vec::new(),
            });
        }
        if source.generation != self.generation || source.source_seq != self.source_seq {
            return Ok(RetryReviewResult {
                status: RetryReviewStatus::StateAdvanced,
                request: None,
                events: Vec::new(),
            });
        }
        if let Some(fingerprint) = source.evidence_fingerprint.as_deref() {
            if current_fingerprint.is_empty() || fingerprint != current_fingerprint {
                return Ok(RetryReviewResult {
                    status: RetryReviewStatus::StateAdvanced,
                    request: None,
                    events: Vec::new(),
                });
            }
        }
        let active_source = state
            .active_run_id
            .as_deref()
            .and_then(|run_id| state.runs.iter().find(|run| run.run_id == run_id))
            .and_then(|run| run.retry_of_run_id.as_deref());
        if self.active_retry_source.as_deref() == Some(source_run_id)
            || active_source == Some(source_run_id)
        {
            return Ok(RetryReviewResult {
                status: RetryReviewStatus::AlreadyRunning,
                request: None,
                events: Vec::new(),
            });
        }
        if self.pending.is_some() {
            return Ok(RetryReviewResult {
                status: RetryReviewStatus::AlreadyQueued,
                request: None,
                events: Vec::new(),
            });
        }
        self.pending_auto = None;
        self.pending = Some(PendingReview {
            kind: PendingKind::Retry,
        });
        self.pending_retry_source = Some(source_run_id.to_string());
        if self.active.is_none() && observation.is_quiescent() {
            self.pending = None;
            self.pending_retry_source = None;
            let request = self.start_review_request(
                ReviewTrigger::Retry,
                Some(source_run_id.to_string()),
                source.source_turn_id.clone(),
                &mut effect,
            );
            return Ok(RetryReviewResult {
                status: RetryReviewStatus::Started,
                request: Some(request),
                events: effect.events,
            });
        }
        effect.events.push(ReviewLifecycleEvent::StateChanged {
            state: self.state(),
        });
        Ok(RetryReviewResult {
            status: RetryReviewStatus::Queued,
            request: None,
            events: effect.events,
        })
    }

    /// Cancel one parked request and any armed auto-continue. The active engine
    /// attempt is cancelled by the runtime separately.
    pub fn cancel_pending(&mut self) -> bool {
        let had_pending = self.pending.take().is_some();
        let had_retry = self.pending_retry_source.take().is_some();
        let had_auto = self.pending_auto.take().is_some();
        had_pending || had_retry || had_auto
    }

    /// Accept one finished engine run, record its delivery/auto consequences,
    /// and service any review a racing user turn parked.
    ///
    /// `attempt` is the token from the [`ReviewStartRequest`] that produced the
    /// report. A report carrying an attempt this lifecycle already replaced or
    /// cancelled changes nothing. Pass `None` only for a run started directly
    /// through the store, where the run id guards replacement instead.
    ///
    /// Auto-continue is armed only for a `findings` run with open
    /// blocker/concern findings that still have pending, fingerprint-current
    /// delivery, when the session is fully auto-quiescent. Failure,
    /// `unavailable`, `stale`, and `inconclusive` never arm auto; they are also
    /// never converted to `pass`.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when pending delivery cannot be expired or
    /// the state cannot be read. The caller may clear the active slot with
    /// [`Self::on_review_error`] using the run's attempt token; the findings
    /// already written by the engine stay in the store.
    pub fn on_review_finished(
        &mut self,
        attempt: Option<u64>,
        report: &ReviewRunReport,
        observation: &ReviewObservation,
    ) -> Result<ReviewLifecycleEffect, ReviewStoreError> {
        let mut effect = self.effect();
        effect.events.push(ReviewLifecycleEvent::RunFinished {
            run_id: report.outcome.run_id.clone(),
            status: report.outcome.status,
        });
        let now = now_ms();
        self.store.expire_deliveries(now)?;
        let state = self.store.load()?;
        let replaced = match attempt {
            Some(attempt) => self.active != Some(attempt),
            None => state
                .active_run_id
                .as_deref()
                .is_some_and(|active_run_id| active_run_id != report.outcome.run_id.as_str()),
        };
        if replaced {
            // A late report from a cancelled/stale run must not clear the
            // active slot of the run that replaced it.
            effect.state = self.state();
            return Ok(effect);
        }
        self.active = None;
        self.active_trigger = None;
        self.active_retry_source = None;
        self.pending_auto = None;
        let pending = state
            .findings
            .iter()
            .filter(|finding| {
                finding.status == ReviewFindingStatus::Open
                    && finding.delivery.status == ReviewDeliveryStatus::Pending
            })
            .count();
        if pending > 0 {
            effect
                .events
                .push(ReviewLifecycleEvent::DeliveryPending { count: pending });
        }
        if self.auto_continue
            && self.pending.is_none()
            && report.outcome.status == ReviewRunStatus::Findings
            && observation.auto_quiescent()
        {
            let finding_ids: Vec<String> = state
                .findings
                .iter()
                .filter(|finding| {
                    finding.status == ReviewFindingStatus::Open
                        && finding.severity != ReviewSeverity::Nit
                        && finding.delivery.status == ReviewDeliveryStatus::Pending
                        && finding.continuation.is_none()
                })
                .map(|finding| finding.finding_id.clone())
                .collect();
            if !finding_ids.is_empty() {
                self.pending_auto = Some(AutoPlan { finding_ids });
            }
        }
        if self.pending.is_some() && observation.is_quiescent() {
            self.start_pending_review(&mut effect);
        }
        effect.state = self.state();
        if !effect
            .actions
            .iter()
            .any(|action| matches!(action, ReviewLifecycleAction::StartReview(_)))
        {
            effect.events.push(ReviewLifecycleEvent::StateChanged {
                state: effect.state,
            });
        }
        Ok(effect)
    }

    /// Report that the engine returned an error instead of a run report
    /// (state-store or task failure). `attempt` is the token from the
    /// [`ReviewStartRequest`] that failed. A late error from an attempt this
    /// lifecycle already replaced or cancelled changes nothing. For the
    /// current attempt, the active slot is cleared, a run left `running` in
    /// the store is interrupted, and a parked review starts when the session
    /// is quiescent; no findings are applied.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the interrupted run cannot be
    /// recorded.
    pub fn on_review_error(
        &mut self,
        attempt: u64,
        observation: &ReviewObservation,
    ) -> Result<ReviewLifecycleEffect, ReviewStoreError> {
        let mut effect = self.effect();
        let Some(active) = self.active.take() else {
            effect.state = self.state();
            return Ok(effect);
        };
        if active != attempt {
            self.active = Some(active);
            effect.state = self.state();
            return Ok(effect);
        }
        let active_trigger = self.active_trigger.take();
        self.active_retry_source = None;
        if let Err(error) = self.store.interrupt_running_runs(now_ms()) {
            self.active = Some(active);
            self.active_trigger = active_trigger;
            return Err(error);
        }
        self.pending_auto = None;
        if self.pending.is_some() && observation.is_quiescent() {
            self.start_pending_review(&mut effect);
        }
        effect.state = self.state();
        effect.events.push(ReviewLifecycleEvent::StateChanged {
            state: effect.state,
        });
        Ok(effect)
    }

    /// Take the armed auto-continue, if it is still safe to start.
    ///
    /// The worker calls this immediately after [`Self::on_review_finished`],
    /// before admitting any next user turn, so a user turn that arrives first
    /// clears the arm and wins the race. Each selected finding chain records its
    /// one continuation and its advice is marked delivered in the same store
    /// update.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the state cannot be read or the
    /// continuation cannot be recorded.
    pub fn take_auto_continuation(
        &mut self,
        observation: &ReviewObservation,
    ) -> Result<Option<ReviewContinuationTurn>, ReviewStoreError> {
        let Some(plan) = self.pending_auto.take() else {
            return Ok(None);
        };
        if !self.auto_continue || self.active.is_some() || self.pending.is_some() {
            return Ok(None);
        }
        if !observation.auto_quiescent() {
            return Ok(None);
        }
        let state = self.store.load()?;
        let mut eligible = Vec::new();
        for finding_id in &plan.finding_ids {
            if state.findings.iter().any(|finding| {
                finding.finding_id == *finding_id
                    && finding.status == ReviewFindingStatus::Open
                    && finding.severity != ReviewSeverity::Nit
                    && finding.delivery.status == ReviewDeliveryStatus::Pending
                    && finding.continuation.is_none()
            }) {
                eligible.push(finding_id.clone());
            }
        }
        if eligible.is_empty() {
            return Ok(None);
        }
        self.start_continuation(ReviewContinuationKind::Auto, &eligible, &state)
    }

    /// Start a manual Fix in new turn for the selected findings.
    ///
    /// Manual Fix shares the one-continuation-per-chain budget with
    /// auto-continue. It starts only while the session is quiescent; a busy
    /// session returns `busy` without queueing.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the state cannot be read or the
    /// continuation cannot be recorded.
    pub fn request_fix_in_new_turn(
        &mut self,
        finding_ids: &[String],
        observation: &ReviewObservation,
    ) -> Result<FixInNewTurnResult, ReviewStoreError> {
        if self.active.is_some() || !observation.is_quiescent() {
            return Ok(FixInNewTurnResult {
                outcome: FixInNewTurnOutcome::Busy,
                turn: None,
                skipped: Vec::new(),
            });
        }
        let state = self.store.load()?;
        let mut eligible = Vec::new();
        let mut skipped = Vec::new();
        for finding_id in finding_ids {
            if eligible.contains(finding_id) {
                continue;
            }
            if state.findings.iter().any(|finding| {
                finding.finding_id == *finding_id
                    && finding.status == ReviewFindingStatus::Open
                    && finding.continuation.is_none()
            }) {
                eligible.push(finding_id.clone());
            } else {
                skipped.push(finding_id.clone());
            }
        }
        if eligible.is_empty() {
            return Ok(FixInNewTurnResult {
                outcome: FixInNewTurnOutcome::NoEligibleFindings,
                turn: None,
                skipped,
            });
        }
        let turn = self.start_continuation(ReviewContinuationKind::Manual, &eligible, &state)?;
        if turn.is_some() {
            self.pending_auto = None;
            if self
                .pending
                .is_some_and(|pending| pending.kind == PendingKind::PostTurn)
            {
                self.pending = None;
            }
        }
        Ok(match turn {
            Some(turn) => FixInNewTurnResult {
                outcome: FixInNewTurnOutcome::Started,
                turn: Some(turn),
                skipped,
            },
            None => FixInNewTurnResult {
                outcome: FixInNewTurnOutcome::NoEligibleFindings,
                turn: None,
                skipped,
            },
        })
    }

    /// Turn automatic review on or off for this session.
    ///
    /// Disabling drops a parked post-turn review. It cancels an in-flight
    /// automatic review, but does not cancel a manual review, manual Fix
    /// request, armed auto-continue, or pending advice: those are explicit or
    /// already in flight. Enabling re-arms advice that was cancelled or
    /// expired, not advice that was already delivered or is fingerprint-stale.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when cancellation or re-arming cannot be
    /// persisted.
    pub fn set_enabled(
        &mut self,
        enabled: bool,
    ) -> Result<ReviewLifecycleEffect, ReviewStoreError> {
        let mut effect = self.effect();
        if self.enabled == enabled {
            return Ok(effect);
        }
        if enabled {
            let now = now_ms();
            let armed = self.store.rearm_open_deliveries(now)?;
            self.enabled = true;
            if armed > 0 {
                effect
                    .events
                    .push(ReviewLifecycleEvent::DeliveryPending { count: armed });
            }
            effect.state = self.state();
            effect.events.push(ReviewLifecycleEvent::StateChanged {
                state: effect.state,
            });
            return Ok(effect);
        }
        let cancel_auto_active = self.active_trigger == Some(ReviewTrigger::PostTurn);
        if cancel_auto_active {
            self.store
                .cancel_running_runs(now_ms(), "automatic review disabled")?;
            self.active = None;
            self.active_trigger = None;
            self.active_retry_source = None;
            effect
                .actions
                .push(ReviewLifecycleAction::CancelActiveReview);
        }
        self.enabled = false;
        if self
            .pending
            .is_some_and(|pending| pending.kind == PendingKind::PostTurn)
        {
            self.pending = None;
        }
        effect.state = self.state();
        effect.events.push(ReviewLifecycleEvent::StateChanged {
            state: effect.state,
        });
        Ok(effect)
    }

    /// Change the auto-continue opt-in. Turning it off drops a not-yet-taken
    /// arm; a continuation already started keeps its recorded budget.
    #[must_use]
    pub fn set_auto_continue(&mut self, enabled: bool) -> ReviewLifecycleEffect {
        let mut effect = self.effect();
        self.auto_continue = enabled;
        if !enabled && self.pending_auto.take().is_some() {
            effect
                .events
                .push(ReviewLifecycleEvent::AutoContinuationCancelled {
                    reason: ReviewCancellationReason::AutoContinueDisabled,
                });
        }
        effect.state = self.state();
        effect
    }

    /// Advance the review generation (branch navigation, session replacement).
    ///
    /// A running review becomes stale and applies nothing; its provider call
    /// is cancelled. Pending post-turn work and auto-continue are dropped, and
    /// pending advice is marked stale. A pending manual request survives
    /// because the user asked for it now.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the fence cannot be persisted.
    pub fn advance_generation(
        &mut self,
        generation: u64,
    ) -> Result<ReviewLifecycleEffect, ReviewStoreError> {
        let mut effect = self.effect();
        if generation == self.generation {
            return Ok(effect);
        }
        let now = now_ms();
        let was_active = self.active.is_some();
        self.store
            .advance_generation(generation, self.source_seq, now)?;
        let stale = self.store.stale_pending_deliveries(now)?;
        self.generation = generation;
        if was_active {
            self.active = None;
            self.active_trigger = None;
            self.active_retry_source = None;
            effect
                .actions
                .push(ReviewLifecycleAction::CancelActiveReview);
        }
        if self
            .pending
            .is_some_and(|pending| pending.kind == PendingKind::PostTurn)
        {
            self.pending = None;
        }
        if self.pending_auto.take().is_some() {
            effect
                .events
                .push(ReviewLifecycleEvent::AutoContinuationCancelled {
                    reason: ReviewCancellationReason::GenerationAdvanced,
                });
        }
        if stale > 0 {
            effect.events.push(ReviewLifecycleEvent::DeliveryCancelled {
                reason: ReviewCancellationReason::GenerationAdvanced,
                count: stale,
            });
        }
        effect.state = self.state();
        effect.events.push(ReviewLifecycleEvent::StateChanged {
            state: effect.state,
        });
        Ok(effect)
    }

    /// Lazily expire pending advice at the 24-hour TTL. A client that renders
    /// the panel can call this without waiting for the next user turn.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewStoreError`] when the expiry cannot be persisted.
    pub fn expire_deliveries(&self, now: i64) -> Result<usize, ReviewStoreError> {
        self.store.expire_deliveries(now)
    }

    fn deliver_pending(
        &self,
        workspace_fingerprint: &str,
        effect: &mut ReviewLifecycleEffect,
    ) -> Result<(), ReviewStoreError> {
        if workspace_fingerprint.trim().is_empty() {
            return Ok(());
        }
        let now = now_ms();
        self.store.expire_deliveries(now)?;
        let before = self.store.load()?;
        let stale = before
            .findings
            .iter()
            .filter(|finding| {
                finding.status == ReviewFindingStatus::Open
                    && finding.delivery.status == ReviewDeliveryStatus::Pending
                    && finding.evidence_fingerprint != workspace_fingerprint
            })
            .count();
        let keys = self.store.mark_delivered(now, workspace_fingerprint)?;
        if stale > 0 {
            effect.events.push(ReviewLifecycleEvent::DeliveryCancelled {
                reason: ReviewCancellationReason::FingerprintStale,
                count: stale,
            });
        }
        if keys.is_empty() {
            return Ok(());
        }
        let delivered_state = self.store.load()?;
        let delivered: Vec<&ReviewFinding> = delivered_state
            .findings
            .iter()
            .filter(|finding| {
                finding.status == ReviewFindingStatus::Open
                    && finding.delivery.status == ReviewDeliveryStatus::Delivered
                    && keys.contains(&finding.key)
            })
            .collect();
        if delivered.is_empty() {
            return Ok(());
        }
        let delivered_keys: Vec<String> = delivered
            .iter()
            .map(|finding| finding.key.clone())
            .collect();
        let message = render_advice(&delivered, DELIVERY_HEADER);
        effect
            .actions
            .push(ReviewLifecycleAction::Deliver(ReviewDeliveryBatch {
                keys: delivered_keys.clone(),
                finding_ids: delivered
                    .iter()
                    .map(|finding| finding.finding_id.clone())
                    .collect(),
                message,
            }));
        effect.events.push(ReviewLifecycleEvent::DeliveryDelivered {
            keys: delivered_keys,
        });
        Ok(())
    }

    fn start_continuation(
        &self,
        kind: ReviewContinuationKind,
        finding_ids: &[String],
        state: &ReviewState,
    ) -> Result<Option<ReviewContinuationTurn>, ReviewStoreError> {
        let turn_id = format!("rv_{}", uuid::Uuid::new_v4());
        let now = now_ms();
        let started = self
            .store
            .start_continuations(finding_ids, kind, &turn_id, now)?;
        if started.is_empty() {
            return Ok(None);
        }
        let selected: Vec<&ReviewFinding> = state
            .findings
            .iter()
            .filter(|finding| started.contains(&finding.finding_id))
            .collect();
        let message = render_advice(&selected, continuation_header(kind));
        Ok(Some(ReviewContinuationTurn {
            kind,
            turn_id,
            finding_ids: started,
            findings: selected
                .iter()
                .map(|finding| ReviewContinuationFinding {
                    finding_id: finding.finding_id.clone(),
                    severity: finding.severity,
                    summary: finding.summary.clone(),
                })
                .collect(),
            message,
        }))
    }

    /// Start a review only when the active slot is free. Callers separately
    /// gate automatic triggers; manual Review and Fix do not depend on the
    /// auto-review switch.
    fn start_review(
        &mut self,
        trigger: ReviewTrigger,
        retry_of_run_id: Option<String>,
        source_turn_id: Option<String>,
        effect: &mut ReviewLifecycleEffect,
    ) {
        if self.active.is_some() {
            return;
        }
        self.start_review_request(trigger, retry_of_run_id, source_turn_id, effect);
    }

    /// Start one review and return the request the caller must run. The caller
    /// checks that the reviewer is configured and available and no review is
    /// active.
    fn start_review_request(
        &mut self,
        trigger: ReviewTrigger,
        retry_of_run_id: Option<String>,
        source_turn_id: Option<String>,
        effect: &mut ReviewLifecycleEffect,
    ) -> ReviewStartRequest {
        self.pending = None;
        self.pending_retry_source = None;
        self.pending_auto = None;
        let attempt = self.next_attempt;
        self.next_attempt = self.next_attempt.saturating_add(1);
        let request = ReviewStartRequest {
            trigger,
            generation: self.generation,
            source_seq: self.source_seq,
            source_turn_id,
            attempt,
            retry_of_run_id,
        };
        self.active = Some(attempt);
        self.active_trigger = Some(trigger);
        self.active_retry_source = request.retry_of_run_id.clone();
        let generation = request.generation;
        let source_seq = request.source_seq;
        effect
            .actions
            .push(ReviewLifecycleAction::StartReview(request.clone()));
        effect.events.push(ReviewLifecycleEvent::StateChanged {
            state: ReviewLifecycleState::Running,
        });
        effect.events.push(ReviewLifecycleEvent::RunScheduled {
            trigger,
            generation,
            source_seq,
        });
        request
    }

    fn start_pending_review(&mut self, effect: &mut ReviewLifecycleEffect) {
        if self.active.is_some() {
            return;
        }
        if !self.enabled
            && self
                .pending
                .is_some_and(|pending| pending.kind == PendingKind::PostTurn)
        {
            return;
        }
        let Some(pending) = self.pending.take() else {
            return;
        };
        let retry_source = if pending.kind == PendingKind::Retry {
            self.pending_retry_source.take()
        } else {
            None
        };
        let retry_source = retry_source.filter(|source| self.retry_source_current(source));
        let trigger = match pending.kind {
            PendingKind::Manual => ReviewTrigger::Manual,
            PendingKind::PostTurn => ReviewTrigger::PostTurn,
            PendingKind::Retry if retry_source.is_some() => ReviewTrigger::Retry,
            PendingKind::Retry => ReviewTrigger::Manual,
        };
        let source_turn_id = if trigger == ReviewTrigger::Retry {
            retry_source
                .as_deref()
                .and_then(|source| self.retry_source_turn_id(source))
        } else {
            self.current_turn_id.clone()
        };
        self.start_review(trigger, retry_source, source_turn_id, effect);
    }

    fn retry_source_turn_id(&self, source_run_id: &str) -> Option<String> {
        let state = self.store.load().ok()?;
        state
            .runs
            .iter()
            .find(|run| run.run_id == source_run_id)
            .and_then(|run| run.source_turn_id.clone())
    }

    fn retry_source_current(&self, source_run_id: &str) -> bool {
        let Ok(state) = self.store.load() else {
            return false;
        };
        let Some(source) = state.runs.iter().find(|run| run.run_id == source_run_id) else {
            return false;
        };
        source.status == ReviewRunStatus::Failed
            && source.generation == self.generation
            && source.source_seq == self.source_seq
            && source.failure_kind.is_none_or(|kind| kind.is_retryable())
    }
}

const fn continuation_header(kind: ReviewContinuationKind) -> &'static str {
    match kind {
        ReviewContinuationKind::Manual => MANUAL_CONTINUATION_HEADER,
        ReviewContinuationKind::Auto => AUTO_CONTINUATION_HEADER,
    }
}

fn render_advice(findings: &[&ReviewFinding], header: &str) -> String {
    let mut ordered: Vec<&ReviewFinding> = findings.to_vec();
    ordered.sort_by(|left, right| {
        right
            .severity
            .rank()
            .cmp(&left.severity.rank())
            .then_with(|| left.key.cmp(&right.key))
    });
    let mut message = String::from(header);
    for finding in ordered {
        message.push_str("\n- [");
        message.push_str(severity_label(finding.severity));
        message.push_str("] ");
        message.push_str(&finding.key);
        message.push_str(": ");
        message.push_str(finding.summary.trim());
        let details = finding.details.trim();
        if !details.is_empty() {
            message.push_str("\n  ");
            message.push_str(details);
        }
        let references = evidence_references(&finding.evidence);
        if !references.is_empty() {
            message.push_str("\n  evidence: ");
            message.push_str(&references);
        }
    }
    message
}

const fn severity_label(severity: ReviewSeverity) -> &'static str {
    match severity {
        ReviewSeverity::Blocker => "blocker",
        ReviewSeverity::Concern => "concern",
        ReviewSeverity::Nit => "nit",
    }
}

fn evidence_references(evidence: &[ReviewEvidence]) -> String {
    let mut references: Vec<String> = Vec::new();
    for item in evidence {
        let Some(path) = item.path.as_deref() else {
            continue;
        };
        let reference = match (item.line_start, item.line_end) {
            (Some(start), Some(end)) if start != end => format!("{path}:{start}-{end}"),
            (Some(start), _) => format!("{path}:{start}"),
            (None, _) => path.to_string(),
        };
        if !references.contains(&reference) {
            references.push(reference);
        }
    }
    references.join(", ")
}
