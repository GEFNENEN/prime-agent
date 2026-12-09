//! The worker-side native review runtime (#57).
//!
//! It owns the per-session [`ReviewLifecycle`], the connection and session
//! settings cache, and the one active engine attempt. The worker feeds it turn
//! boundaries and quiescence observations; it answers with lifecycle effects
//! that a sink installed by the worker turns into wire events, an engine run,
//! or a parked advice/continuation row.
//!
//! Nothing here polls: every mutation loads the store revision it just wrote
//! and emits `review_state_changed` from it. A corrupt settings file or store
//! fails closed (review unavailable), never a silent default reviewer.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pa_types::daemon::{DaemonReviewDecision, ReviewOutputLanguage};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::engine::ReviewRunReport;
use super::lifecycle::{
    FixInNewTurnOutcome, ManualReviewStatus, RetryReviewStatus, ReviewContinuationTurn,
    ReviewLifecycle, ReviewLifecycleAction, ReviewLifecycleConfig, ReviewLifecycleEffect,
    ReviewLifecycleEvent, ReviewLifecycleState, ReviewObservation, ReviewStartRequest,
    ReviewTurnKind, ReviewTurnWork,
};
use super::merge::ReviewDecisionInput;
use super::schema::{
    now_ms, ReviewDecisionKind, ReviewFindingStatus, ReviewReadModel, ReviewRunStatus,
    ReviewSettingsSnapshot, ReviewTrigger,
};
use super::settings::{
    read_connection_settings, read_session_settings, update_session_settings,
    ConnectionReviewSettings, ReviewEnableOverride, ReviewModelSetting, ReviewSettingsView,
    SessionReviewSettings,
};
use super::store::ReviewStore;
use super::REVIEW_STATE_SCHEMA_VERSION;

/// One session's filesystem identity for the review store and engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewBinding {
    /// The session's working directory (engine evidence and fingerprints).
    pub cwd: PathBuf,
    /// The session artifact directory (the review store lives under it).
    pub artifact_dir: PathBuf,
    /// The durable session id the store enforces.
    pub session_id: String,
}

/// How one engine attempt was started: everything the sink needs to build the
/// engine and atomically claimed its in-memory slot.
#[derive(Debug, Clone)]
pub struct ReviewRunPlan {
    pub attempt: u64,
    pub trigger: ReviewTrigger,
    pub generation: u64,
    pub source_seq: u64,
    /// The transcript turn this attempt reviews, when the worker knew it.
    pub source_turn_id: Option<String>,
    pub binding: ReviewBinding,
    pub model: Option<ReviewModelSetting>,
    pub retry_of_run_id: Option<String>,
    pub settings: ReviewSettingsSnapshot,
    pub timeout_seconds: u64,
    pub max_output_tokens: u64,
    pub format_retries: u64,
    pub output_language: ReviewOutputLanguage,
    pub cancel: CancellationToken,
}

/// One dispatched effect batch: the state to broadcast, the actions the sink
/// must apply, and the revision/run identity those actions produced.
#[derive(Debug, Clone)]
pub struct ReviewEffectPayload {
    pub session_id: String,
    pub revision: u64,
    pub generation: u64,
    pub state: Option<ReviewLifecycleState>,
    pub active_run_id: Option<String>,
    pub actions: Vec<ReviewLifecycleAction>,
    pub events: Vec<ReviewLifecycleEvent>,
    /// The auto-continue turn this batch started, if any. The sink admits it
    /// after emitting the batch's events.
    pub continuation: Option<ReviewContinuationTurn>,
}

/// The sink the worker installs: it owns wire emission and side effects.
pub type ReviewSink = Arc<dyn Fn(ReviewEffectPayload) + Send + Sync>;

/// The client projection of one session's review state (#53).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewStateSnapshot {
    #[serde(flatten)]
    pub model: ReviewReadModel,
    pub lifecycle_state: Option<ReviewLifecycleState>,
    /// Whether automatic post-turn review is enabled. Manual Review and Fix do
    /// not depend on this field.
    pub enabled: bool,
    pub auto_continue: bool,
    pub enable_override: ReviewEnableOverride,
    pub settings: ReviewSettingsView,
    /// Whether a manual Review now request can start. This is independent of
    /// the automatic-review switch.
    pub can_run_now: bool,
    pub can_run_now_reason: String,
    pub unavailable_reason: Option<String>,
}

/// The wire answer to one manual Fix in new turn request (#59).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFixInNewTurn {
    pub outcome: FixInNewTurnOutcome,
    pub turn_id: Option<String>,
    pub skipped: Vec<String>,
}

#[derive(Debug)]
struct ActiveAttempt {
    attempt: u64,
    cancel: CancellationToken,
}

#[derive(Debug, Default)]
struct RuntimeState {
    binding: Option<ReviewBinding>,
    lifecycle: Option<ReviewLifecycle>,
    connection: ConnectionReviewSettings,
    session: SessionReviewSettings,
    unavailable: Option<String>,
    active: Option<ActiveAttempt>,
    revision: u64,
    generation: u64,
    active_run_id: Option<String>,
    last_emitted_revision: u64,
}

impl RuntimeState {
    fn session_id(&self) -> String {
        self.binding
            .as_ref()
            .map_or_else(String::default, |binding| binding.session_id.clone())
    }
}

/// One worker's native review runtime.
pub struct ReviewRuntime {
    agent_dir: PathBuf,
    state: Mutex<RuntimeState>,
    sink: Mutex<Option<ReviewSink>>,
}

impl ReviewRuntime {
    /// Build an unbound runtime for one worker's agent dir.
    #[must_use]
    pub fn new(agent_dir: PathBuf) -> Self {
        Self {
            agent_dir,
            state: Mutex::new(RuntimeState::default()),
            sink: Mutex::new(None),
        }
    }

    /// Install the worker's effect sink once, at worker construction.
    pub fn install_sink(&self, sink: ReviewSink) {
        *lock(&self.sink) = Some(sink);
    }

    /// Whether one native review engine attempt is running right now. Pending
    /// automatic/manual reviews do not count; this is the live sidebar scan.
    pub fn is_active(&self) -> bool {
        lock(&self.state).active.is_some()
    }

    /// Bind (or rebind) the runtime to one session. A rebind cancels the old
    /// attempt and never carries the old session's fences over.
    pub fn bind(&self, binding: &ReviewBinding) {
        let payload = {
            let mut state = lock(&self.state);
            if let Some(active) = state.active.take() {
                active.cancel.cancel();
            }
            state.binding = Some(binding.clone());
            state.lifecycle = None;
            state.unavailable = None;
            state.revision = 0;
            state.generation = 0;
            state.active_run_id = None;
            state.last_emitted_revision = 0;
            let connection = read_connection_settings(&self.agent_dir);
            let session = read_session_settings(&binding.artifact_dir);
            match (connection, session) {
                (Ok(connection), Ok(session)) => {
                    state.connection = connection;
                    state.session = session;
                    match open_lifecycle(binding, &state.connection, &state.session) {
                        Ok(lifecycle) => {
                            state.lifecycle = Some(lifecycle);
                            refresh_fences(&mut state);
                        }
                        Err(error) => state.unavailable = Some(error),
                    }
                }
                (Err(error), _) | (_, Err(error)) => state.unavailable = Some(error),
            }
            let lifecycle_state = state.lifecycle.as_ref().map(ReviewLifecycle::state);
            Self::snapshot_payload(&state, lifecycle_state, Vec::new(), Vec::new(), None)
        };
        self.publish(vec![payload]);
    }

    /// Remember the latest transcript turn for a manual review that starts
    /// after a session rebind, when no new turn boundary has run yet.
    pub fn set_current_turn_id(&self, turn_id: &str) {
        let mut state = lock(&self.state);
        if let Some(lifecycle) = state.lifecycle.as_mut() {
            lifecycle.set_current_turn_id(turn_id);
        }
    }

    /// Whether the reviewer is bound and available for a manual run. The
    /// auto-review switch does not gate this probe: manual Review and Fix still
    /// need the current workspace fingerprint.
    #[must_use]
    pub fn wants_fingerprint(&self) -> bool {
        let state = lock(&self.state);
        state.unavailable.is_none() && state.connection.model.is_some() && state.lifecycle.is_some()
    }

    /// The reason review cannot run, when it cannot.
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<String> {
        lock(&self.state).unavailable.clone()
    }

    /// Report a turn boundary and apply the resulting effects.
    pub fn turn_started(&self, kind: ReviewTurnKind, workspace_fingerprint: &str, turn_id: &str) {
        let payloads = {
            let mut state = lock(&self.state);
            let mut payloads: Vec<ReviewEffectPayload> = Vec::new();
            for effect in self.sync_settings(&mut state) {
                payloads.push(Self::payload_for(&state, &effect));
            }
            if state.unavailable.is_none() {
                if let Some(lifecycle) = state.lifecycle.as_mut() {
                    lifecycle.set_current_turn_id(turn_id);
                }
                let outcome = state
                    .lifecycle
                    .as_mut()
                    .map(|lifecycle| lifecycle.on_turn_started(kind, workspace_fingerprint));
                match outcome {
                    Some(Ok(effect)) => {
                        refresh_fences(&mut state);
                        payloads.push(Self::payload_for(&state, &effect));
                    }
                    Some(Err(error)) => fail_closed(&mut state, &error.to_string()),
                    None => {}
                }
            }
            payloads
        };
        self.publish(payloads);
    }

    /// Report a settled primary turn.
    pub fn turn_settled(&self, work: ReviewTurnWork, observation: &ReviewObservation) {
        let payloads = {
            let mut state = lock(&self.state);
            let mut payloads: Vec<ReviewEffectPayload> = Vec::new();
            for effect in self.sync_settings(&mut state) {
                payloads.push(Self::payload_for(&state, &effect));
            }
            if state.unavailable.is_none() {
                let effect = state
                    .lifecycle
                    .as_mut()
                    .map(|lifecycle| lifecycle.on_turn_settled(work, observation));
                if let Some(effect) = effect {
                    refresh_fences(&mut state);
                    payloads.push(Self::payload_for(&state, &effect));
                }
            }
            payloads
        };
        self.publish(payloads);
    }

    /// Report that child and background work has settled.
    pub fn quiescent(&self, observation: &ReviewObservation) {
        let payloads = {
            let mut state = lock(&self.state);
            let mut payloads = Vec::new();
            if state.unavailable.is_none() {
                let effect = state
                    .lifecycle
                    .as_mut()
                    .map(|lifecycle| lifecycle.on_quiescent(observation));
                if let Some(effect) = effect {
                    refresh_fences(&mut state);
                    payloads.push(Self::payload_for(&state, &effect));
                }
            }
            payloads
        };
        self.publish(payloads);
    }

    /// Service one Review now request.
    #[must_use]
    pub fn manual_run_now(&self, observation: &ReviewObservation) -> ManualReviewStatus {
        let (status, payloads) = {
            let mut state = lock(&self.state);
            let sync_effects = self.sync_settings(&mut state);
            if state.unavailable.is_some() {
                return ManualReviewStatus::Disabled;
            }
            let result = state
                .lifecycle
                .as_mut()
                .map(|lifecycle| lifecycle.manual_review_now(observation));
            let Some(result) = result else {
                return ManualReviewStatus::Disabled;
            };
            refresh_fences(&mut state);
            let lifecycle_state = state
                .lifecycle
                .as_ref()
                .map_or(ReviewLifecycleState::Disabled, ReviewLifecycle::state);
            let mut payloads: Vec<ReviewEffectPayload> = sync_effects
                .iter()
                .map(|effect| Self::payload_for(&state, effect))
                .collect();
            let mut actions = Vec::new();
            if let Some(request) = result.request {
                actions.push(ReviewLifecycleAction::StartReview(request));
            }
            if !actions.is_empty() || !result.events.is_empty() {
                payloads.push(Self::state_payload(
                    &state,
                    lifecycle_state,
                    actions,
                    result.events,
                    None,
                ));
            }
            (result.status, payloads)
        };
        self.publish(payloads);
        status
    }

    /// Service one Retry request for a failed attempt.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when the source state cannot be read.
    pub fn retry_run(
        &self,
        source_run_id: &str,
        observation: &ReviewObservation,
        current_fingerprint: &str,
    ) -> Result<RetryReviewStatus, String> {
        let (status, payloads) = {
            let mut state = lock(&self.state);
            let sync_effects = self.sync_settings(&mut state);
            if state.unavailable.is_some() {
                return Ok(RetryReviewStatus::Disabled);
            }
            let result = state
                .lifecycle
                .as_mut()
                .map(|lifecycle| {
                    lifecycle.retry_review(source_run_id, observation, current_fingerprint)
                })
                .transpose()
                .map_err(|error| format!("review retry state cannot be read: {error}"))?;
            let Some(result) = result else {
                return Ok(RetryReviewStatus::Disabled);
            };
            refresh_fences(&mut state);
            let lifecycle_state = state
                .lifecycle
                .as_ref()
                .map_or(ReviewLifecycleState::Disabled, ReviewLifecycle::state);
            let mut payloads: Vec<ReviewEffectPayload> = sync_effects
                .iter()
                .map(|effect| Self::payload_for(&state, effect))
                .collect();
            let mut actions = Vec::new();
            if let Some(request) = result.request {
                actions.push(ReviewLifecycleAction::StartReview(request));
            }
            if !actions.is_empty() || !result.events.is_empty() {
                payloads.push(Self::state_payload(
                    &state,
                    lifecycle_state,
                    actions,
                    result.events,
                    None,
                ));
            }
            (result.status, payloads)
        };
        self.publish(payloads);
        Ok(status)
    }

    /// Cancel the active engine attempt and one parked request. Cancellation
    /// is idempotent; a late finished report is ignored by attempt fencing.
    pub fn cancel_review(&self) -> bool {
        let (cancelled, payloads) = {
            let mut state = lock(&self.state);
            let pending = state
                .lifecycle
                .as_mut()
                .is_some_and(ReviewLifecycle::cancel_pending);
            let active = state.active.take();
            if let Some(active) = active.as_ref() {
                active.cancel.cancel();
            }
            let mut payloads = Vec::new();
            if pending {
                refresh_fences(&mut state);
                let lifecycle_state = state
                    .lifecycle
                    .as_ref()
                    .map_or(ReviewLifecycleState::Disabled, ReviewLifecycle::state);
                payloads.push(Self::state_payload(
                    &state,
                    lifecycle_state,
                    Vec::new(),
                    vec![ReviewLifecycleEvent::StateChanged {
                        state: lifecycle_state,
                    }],
                    None,
                ));
            }
            (pending || active.is_some(), payloads)
        };
        self.publish(payloads);
        cancelled
    }

    /// Start one manual host continuation turn for the selected chains.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when the runtime is unavailable, is not
    /// bound to a session, or the continuation cannot be recorded.
    pub fn fix_in_new_turn(
        &self,
        finding_ids: &[String],
        observation: &ReviewObservation,
    ) -> Result<ReviewFixInNewTurn, String> {
        let (answer, payloads) = {
            let mut state = lock(&self.state);
            let mut payloads: Vec<ReviewEffectPayload> = self
                .sync_settings(&mut state)
                .iter()
                .map(|effect| Self::payload_for(&state, effect))
                .collect();
            if let Some(reason) = state.unavailable.clone() {
                return Err(reason);
            }
            let Some(lifecycle) = state.lifecycle.as_mut() else {
                return Err("review is not initialized for this session".to_string());
            };
            let result = lifecycle
                .request_fix_in_new_turn(finding_ids, observation)
                .map_err(|error| format!("review fix request cannot be recorded: {error}"))?;
            refresh_fences(&mut state);
            let turn_id = result.turn.as_ref().map(|turn| turn.turn_id.clone());
            let answer = ReviewFixInNewTurn {
                outcome: result.outcome,
                turn_id,
                skipped: result.skipped,
            };
            if let Some(turn) = result.turn {
                let event = turn.event();
                let lifecycle_state = state
                    .lifecycle
                    .as_ref()
                    .map_or(ReviewLifecycleState::Disabled, ReviewLifecycle::state);
                payloads.push(Self::state_payload(
                    &state,
                    lifecycle_state,
                    Vec::new(),
                    vec![event],
                    Some(turn),
                ));
            }
            (answer, payloads)
        };
        self.publish(payloads);
        Ok(answer)
    }

    /// Record one explicit finding decision.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when the runtime is unavailable, the
    /// finding is unknown, or the decision cannot be written.
    pub fn decide(
        &self,
        finding_id: &str,
        kind: ReviewDecisionKind,
        note: Option<String>,
    ) -> Result<String, String> {
        let (binding, input, sync_payloads) = {
            let mut state = lock(&self.state);
            let sync_payloads: Vec<ReviewEffectPayload> = self
                .sync_settings(&mut state)
                .iter()
                .map(|effect| Self::payload_for(&state, effect))
                .collect();
            if let Some(reason) = state.unavailable.clone() {
                return Err(reason);
            }
            let Some(binding) = state.binding.clone() else {
                return Err("review is not bound to a session".to_string());
            };
            let Some(lifecycle) = state.lifecycle.as_ref() else {
                return Err("review is not initialized for this session".to_string());
            };
            let review_state = lifecycle
                .store()
                .load()
                .map_err(|error| format!("review state cannot be read: {error}"))?;
            let finding = review_state
                .findings
                .iter()
                .find(|finding| finding.finding_id == finding_id)
                .ok_or_else(|| format!("unknown review finding {finding_id}"))?;
            if kind == ReviewDecisionKind::Reopen && finding.status == ReviewFindingStatus::Open {
                return Err(format!("review finding {finding_id} is already open"));
            }
            let input = ReviewDecisionInput {
                key: finding.key.clone(),
                normalized: finding.normalized.clone(),
                path: finding.path.clone(),
                kind,
                note,
                finding_id: Some(finding_id.to_string()),
                now_ms: now_ms(),
            };
            (binding, input, sync_payloads)
        };
        self.publish(sync_payloads);
        let store = ReviewStore::new(binding.artifact_dir, binding.session_id);
        let _ = store
            .record_decision(input)
            .map_err(|error| format!("review decision cannot be recorded: {error}"))?;
        let payload = {
            let mut state = lock(&self.state);
            refresh_fences(&mut state);
            let lifecycle_state = state
                .lifecycle
                .as_ref()
                .map_or(ReviewLifecycleState::Disabled, ReviewLifecycle::state);
            Self::state_payload(&state, lifecycle_state, Vec::new(), Vec::new(), None)
        };
        self.publish(vec![payload]);
        Ok(finding_id.to_string())
    }

    /// Delete one failed or incomplete run from this session's review store.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when review is unavailable or unbound,
    /// the run is unknown, or the run is still active or carries a verdict.
    pub fn delete_run(&self, run_id: &str) -> Result<ReviewStateSnapshot, String> {
        let binding = {
            let state = lock(&self.state);
            if let Some(reason) = state.unavailable.clone() {
                return Err(reason);
            }
            state
                .binding
                .clone()
                .ok_or_else(|| "review is not bound to a session".to_string())?
        };
        let store = ReviewStore::new(binding.artifact_dir, binding.session_id);
        store
            .delete_run(run_id, now_ms())
            .map_err(|error| format!("review run cannot be deleted: {error}"))?;
        self.refresh();
        Ok(self.snapshot())
    }

    /// Update the per-session overrides and apply them to the live lifecycle.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when the session has no artifact
    /// directory or the settings cannot be written.
    pub fn update_session(
        &self,
        enabled: Option<ReviewEnableOverride>,
        auto_continue: Option<bool>,
    ) -> Result<SessionReviewSettings, String> {
        let binding = {
            let state = lock(&self.state);
            state
                .binding
                .clone()
                .ok_or_else(|| "review is not bound to a session".to_string())?
        };
        let settings = update_session_settings(&binding.artifact_dir, enabled, auto_continue)?;
        let payloads = {
            let mut state = lock(&self.state);
            state.session.clone_from(&settings);
            let mut effects = Vec::new();
            if state.unavailable.is_none() && state.lifecycle.is_some() {
                let effective = settings.enabled.resolve(state.connection.default_enabled);
                let (enable_changed, auto_changed) =
                    state
                        .lifecycle
                        .as_ref()
                        .map_or((false, false), |lifecycle| {
                            (
                                lifecycle.is_enabled() != effective,
                                lifecycle.auto_continue() != settings.auto_continue,
                            )
                        });
                if enable_changed {
                    let outcome = state
                        .lifecycle
                        .as_mut()
                        .map(|lifecycle| lifecycle.set_enabled(effective));
                    match outcome {
                        Some(Ok(effect)) => effects.push(effect),
                        Some(Err(error)) => fail_closed(&mut state, &error.to_string()),
                        None => {}
                    }
                }
                if auto_changed {
                    if let Some(lifecycle) = state.lifecycle.as_mut() {
                        effects.push(lifecycle.set_auto_continue(settings.auto_continue));
                    }
                }
            }
            refresh_fences(&mut state);
            let mut payloads: Vec<ReviewEffectPayload> = effects
                .iter()
                .map(|effect| Self::payload_for(&state, effect))
                .collect();
            if payloads.is_empty() {
                payloads.push(Self::snapshot_payload(
                    &state,
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                ));
            }
            payloads
        };
        self.publish(payloads);
        Ok(settings)
    }

    /// Re-read both settings files, lazily expire advice, and emit one state
    /// event only when the stored revision moved.
    pub fn refresh(&self) {
        let payloads = {
            let mut state = lock(&self.state);
            let mut payloads: Vec<ReviewEffectPayload> = self
                .sync_settings(&mut state)
                .iter()
                .map(|effect| Self::payload_for(&state, effect))
                .collect();
            if let (true, Some(lifecycle)) = (state.unavailable.is_none(), state.lifecycle.as_ref())
            {
                let _ = lifecycle.expire_deliveries(now_ms());
            }
            refresh_fences(&mut state);
            if state.revision != state.last_emitted_revision {
                let lifecycle_state = state.lifecycle.as_ref().map(ReviewLifecycle::state);
                payloads.push(Self::snapshot_payload(
                    &state,
                    lifecycle_state,
                    Vec::new(),
                    Vec::new(),
                    None,
                ));
            }
            payloads
        };
        self.publish(payloads);
    }

    /// The client projection.
    #[must_use]
    pub fn snapshot(&self) -> ReviewStateSnapshot {
        let mut state = lock(&self.state);
        let mut read_error = None;
        let model = if let Some(lifecycle) = state.lifecycle.as_ref() {
            match lifecycle.store().read_model() {
                Ok(model) => model,
                Err(error) => {
                    read_error = Some(format!("review state cannot be read: {error}"));
                    empty_model(&state)
                }
            }
        } else {
            empty_model(&state)
        };
        if let Some(error) = read_error {
            state.unavailable = Some(error);
        }
        let lifecycle_state = state.lifecycle.as_ref().map(ReviewLifecycle::state);
        let enabled = state.lifecycle.as_ref().map_or_else(
            || {
                state
                    .session
                    .enabled
                    .resolve(state.connection.default_enabled)
            },
            ReviewLifecycle::is_enabled,
        );
        let auto_continue = state
            .lifecycle
            .as_ref()
            .map_or(state.session.auto_continue, ReviewLifecycle::auto_continue);
        let (can_run_now, can_run_now_reason) = if state.unavailable.is_some() {
            (false, "unavailable")
        } else {
            (true, "ready")
        };
        ReviewStateSnapshot {
            model,
            lifecycle_state,
            enabled,
            auto_continue,
            enable_override: state.session.enabled,
            settings: state.connection.view(),
            can_run_now,
            can_run_now_reason: can_run_now_reason.to_string(),
            unavailable_reason: state.unavailable.clone(),
        }
    }

    /// Atomically claim the in-memory active slot for one engine attempt.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when review is unavailable or unbound.
    pub fn begin_attempt(&self, request: &ReviewStartRequest) -> Result<ReviewRunPlan, String> {
        let mut state = lock(&self.state);
        if let Some(reason) = &state.unavailable {
            return Err(reason.clone());
        }
        let Some(binding) = state.binding.clone() else {
            return Err("review is not bound to a session".to_string());
        };
        let cancel = CancellationToken::new();
        if let Some(replaced) = state.active.replace(ActiveAttempt {
            attempt: request.attempt,
            cancel: cancel.clone(),
        }) {
            replaced.cancel.cancel();
        }
        let settings = ReviewSettingsSnapshot {
            provider: state
                .connection
                .model
                .as_ref()
                .map(|model| model.provider.clone()),
            model: state
                .connection
                .model
                .as_ref()
                .map(|model| model.id.clone()),
            reasoning: state
                .connection
                .model
                .as_ref()
                .and_then(|model| model.reasoning)
                .map(|level| level.wire_name().to_string()),
            timeout_seconds: state.connection.timeout_seconds,
            max_output_tokens: state.connection.max_output_tokens,
            format_retries: state.connection.format_retries,
            output_language: state.connection.output_language,
        };
        Ok(ReviewRunPlan {
            attempt: request.attempt,
            trigger: request.trigger,
            generation: request.generation,
            source_seq: request.source_seq,
            source_turn_id: request.source_turn_id.clone(),
            binding,
            model: state.connection.model.clone(),
            retry_of_run_id: request.retry_of_run_id.clone(),
            settings,
            timeout_seconds: state.connection.timeout_seconds,
            max_output_tokens: state.connection.max_output_tokens,
            format_retries: state.connection.format_retries,
            output_language: state.connection.output_language,
            cancel,
        })
    }

    /// Accept one finished engine run, record its consequences, and publish
    /// the effects (including a queued auto-continue turn).
    pub fn complete_attempt(
        &self,
        attempt: u64,
        report: &ReviewRunReport,
        observation: &ReviewObservation,
    ) {
        let payloads = {
            let mut state = lock(&self.state);
            if state
                .active
                .as_ref()
                .is_some_and(|active| active.attempt == attempt)
            {
                state.active = None;
            }
            let finished = state
                .lifecycle
                .as_mut()
                .map(|lifecycle| lifecycle.on_review_finished(Some(attempt), report, observation));
            let Some(finished) = finished else {
                return;
            };
            match finished {
                Ok(effect) => {
                    refresh_fences(&mut state);
                    let mut payloads = vec![Self::payload_for(&state, &effect)];
                    if state.unavailable.is_none() {
                        let continuation = state
                            .lifecycle
                            .as_mut()
                            .map(|lifecycle| lifecycle.take_auto_continuation(observation));
                        match continuation {
                            Some(Ok(Some(turn))) => {
                                refresh_fences(&mut state);
                                let lifecycle_state = state
                                    .lifecycle
                                    .as_ref()
                                    .map_or(effect.state, ReviewLifecycle::state);
                                payloads.push(Self::state_payload(
                                    &state,
                                    lifecycle_state,
                                    Vec::new(),
                                    vec![turn.event()],
                                    Some(turn),
                                ));
                            }
                            Some(Ok(None)) | None => {}
                            Some(Err(error)) => fail_closed(&mut state, &error.to_string()),
                        }
                    }
                    payloads
                }
                Err(error) => {
                    fail_closed(&mut state, &error.to_string());
                    Vec::new()
                }
            }
        };
        self.publish(payloads);
    }

    /// Report an engine-level failure for one attempt.
    pub fn fail_attempt(&self, attempt: u64, observation: &ReviewObservation) {
        let payloads = {
            let mut state = lock(&self.state);
            if state
                .active
                .as_ref()
                .is_some_and(|active| active.attempt == attempt)
            {
                state.active = None;
            }
            let outcome = state
                .lifecycle
                .as_mut()
                .map(|lifecycle| lifecycle.on_review_error(attempt, observation));
            match outcome {
                Some(Ok(effect)) => {
                    refresh_fences(&mut state);
                    vec![Self::payload_for(&state, &effect)]
                }
                Some(Err(error)) => {
                    fail_closed(&mut state, &error.to_string());
                    Vec::new()
                }
                None => Vec::new(),
            }
        };
        self.publish(payloads);
    }

    /// Cancel the active engine attempt (reviewer disabled, session replaced).
    pub fn cancel_active(&self) {
        if let Some(active) = lock(&self.state).active.take() {
            active.cancel.cancel();
        }
    }

    /// Re-read settings and apply enable/auto changes. Returns the effects
    /// callers must broadcast.
    fn sync_settings(&self, state: &mut RuntimeState) -> Vec<ReviewLifecycleEffect> {
        if state.lifecycle.is_none() {
            return Vec::new();
        }
        let Some(binding) = state.binding.clone() else {
            return Vec::new();
        };
        let connection = match read_connection_settings(&self.agent_dir) {
            Ok(connection) => connection,
            Err(error) => {
                fail_closed(state, &error);
                return Vec::new();
            }
        };
        let session = match read_session_settings(&binding.artifact_dir) {
            Ok(session) => session,
            Err(error) => {
                fail_closed(state, &error);
                return Vec::new();
            }
        };
        state.unavailable = None;
        state.connection = connection;
        state.session = session;
        let effective = state
            .session
            .enabled
            .resolve(state.connection.default_enabled);
        let mut effects = Vec::new();
        let enable_changed = state
            .lifecycle
            .as_ref()
            .is_some_and(|lifecycle| lifecycle.is_enabled() != effective);
        if enable_changed {
            let outcome = state
                .lifecycle
                .as_mut()
                .map(|lifecycle| lifecycle.set_enabled(effective));
            match outcome {
                Some(Ok(effect)) => effects.push(effect),
                Some(Err(error)) => {
                    fail_closed(state, &error.to_string());
                    return effects;
                }
                None => {}
            }
        }
        let auto_continue = state.session.auto_continue;
        let auto_changed = state
            .lifecycle
            .as_ref()
            .is_some_and(|lifecycle| lifecycle.auto_continue() != auto_continue);
        if let (true, Some(lifecycle)) = (auto_changed, state.lifecycle.as_mut()) {
            effects.push(lifecycle.set_auto_continue(auto_continue));
        }
        effects
    }

    fn payload_for(state: &RuntimeState, effect: &ReviewLifecycleEffect) -> ReviewEffectPayload {
        ReviewEffectPayload {
            session_id: state.session_id(),
            revision: state.revision,
            generation: state.generation,
            state: Some(effect.state),
            active_run_id: state.active_run_id.clone(),
            actions: effect.actions.clone(),
            events: effect.events.clone(),
            continuation: None,
        }
    }

    fn snapshot_payload(
        state: &RuntimeState,
        lifecycle_state: Option<ReviewLifecycleState>,
        actions: Vec<ReviewLifecycleAction>,
        events: Vec<ReviewLifecycleEvent>,
        continuation: Option<ReviewContinuationTurn>,
    ) -> ReviewEffectPayload {
        ReviewEffectPayload {
            session_id: state.session_id(),
            revision: state.revision,
            generation: state.generation,
            state: lifecycle_state,
            active_run_id: state.active_run_id.clone(),
            actions,
            events,
            continuation,
        }
    }

    fn state_payload(
        state: &RuntimeState,
        lifecycle_state: ReviewLifecycleState,
        actions: Vec<ReviewLifecycleAction>,
        events: Vec<ReviewLifecycleEvent>,
        continuation: Option<ReviewContinuationTurn>,
    ) -> ReviewEffectPayload {
        Self::snapshot_payload(state, Some(lifecycle_state), actions, events, continuation)
    }

    fn publish(&self, payloads: Vec<ReviewEffectPayload>) {
        if payloads.is_empty() {
            return;
        }
        let sink = lock(&self.sink).clone();
        let Some(sink) = sink else {
            return;
        };
        {
            let mut state = lock(&self.state);
            for payload in &payloads {
                state.last_emitted_revision = state.last_emitted_revision.max(payload.revision);
            }
        }
        for payload in payloads {
            sink(payload);
        }
    }
}

fn open_lifecycle(
    binding: &ReviewBinding,
    connection: &ConnectionReviewSettings,
    session: &SessionReviewSettings,
) -> Result<ReviewLifecycle, String> {
    let store = ReviewStore::new(binding.artifact_dir.clone(), binding.session_id.clone());
    ReviewLifecycle::open(
        store,
        ReviewLifecycleConfig {
            enabled: session.enabled.resolve(connection.default_enabled),
            auto_continue: session.auto_continue,
        },
    )
    .map_err(|error| format!("review state cannot be opened: {error}"))
}

fn refresh_fences(state: &mut RuntimeState) {
    let loaded = state
        .lifecycle
        .as_ref()
        .map(|lifecycle| lifecycle.store().load());
    if let Some(Ok(review_state)) = loaded {
        state.revision = review_state.revision;
        state.generation = review_state.generation;
        state.active_run_id = review_state.active_run_id;
    }
}

fn empty_model(state: &RuntimeState) -> ReviewReadModel {
    ReviewReadModel {
        schema_version: REVIEW_STATE_SCHEMA_VERSION,
        revision: 0,
        generation: state.generation,
        source_seq: 0,
        session_id: state.session_id(),
        updated_at: 0,
        active_run_id: state.active_run_id.clone(),
        workspace_fingerprint: None,
        findings: Vec::new(),
        runs: Vec::new(),
        decisions: Vec::new(),
    }
}

fn fail_closed(state: &mut RuntimeState, reason: &str) {
    if let Some(active) = state.active.take() {
        active.cancel.cancel();
    }
    state.unavailable = Some(reason.to_string());
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Map the wire decision to the store's decision kind.
#[must_use]
pub fn decision_kind(kind: DaemonReviewDecision) -> ReviewDecisionKind {
    match kind {
        DaemonReviewDecision::NotIssue => ReviewDecisionKind::NotIssue,
        DaemonReviewDecision::WontFix => ReviewDecisionKind::WontFix,
        DaemonReviewDecision::Reopen => ReviewDecisionKind::Reopen,
    }
}

/// The wire text of one Review now status.
#[must_use]
pub fn manual_status_text(status: ManualReviewStatus) -> &'static str {
    match status {
        ManualReviewStatus::Started => "started",
        ManualReviewStatus::Queued => "queued",
        ManualReviewStatus::AlreadyQueued => "already_queued",
        ManualReviewStatus::AlreadyRunning => "already_running",
        ManualReviewStatus::Disabled => "disabled",
    }
}

/// The wire text of one Retry request.
#[must_use]
pub fn retry_status_text(status: RetryReviewStatus) -> &'static str {
    match status {
        RetryReviewStatus::Started => "started",
        RetryReviewStatus::Queued => "queued",
        RetryReviewStatus::AlreadyQueued => "already_queued",
        RetryReviewStatus::AlreadyRunning => "already_running",
        RetryReviewStatus::StateAdvanced => "state_advanced",
        RetryReviewStatus::NotRetryable => "not_retryable",
        RetryReviewStatus::Disabled => "disabled",
        RetryReviewStatus::NotFound => "not_found",
    }
}

/// The wire text of one Fix in new turn outcome.
#[must_use]
pub fn fix_status_text(outcome: FixInNewTurnOutcome) -> &'static str {
    match outcome {
        FixInNewTurnOutcome::Started => "started",
        FixInNewTurnOutcome::Busy => "busy",
        FixInNewTurnOutcome::Disabled => "disabled",
        FixInNewTurnOutcome::NoEligibleFindings => "no_eligible_findings",
    }
}

/// The review run's terminal status as its serde wire name.
#[must_use]
pub fn run_status_text(status: ReviewRunStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "failed".to_string())
}
