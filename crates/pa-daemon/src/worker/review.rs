//! Native review worker wiring (#57): command handlers, the effect sink,
//! turn hooks, and the observation probes.
//!
//! The lifecycle (#56) decides; this module applies its actions. A start
//! becomes one engine task (#55), delivery becomes one agent-only prefix row
//! on the next user turn, and an auto-continue becomes one invisible
//! follow-up turn. Every applied batch emits `review_state_changed` with the
//! store revision it produced, so clients never poll.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use pa_types::daemon::{DaemonReviewDecision, DaemonReviewEnable};
use serde_json::{json, Value};

use super::turn::TurnRunner;
use super::{
    checkpoint_queue_recovery, emit_worker_event_with, response_failure, response_success,
    QueueCheckpoint, QueuePriority, QueuedItem, SessionCore, TurnPolicy, WorkNotify, Worker,
};
use crate::protocol::DaemonResponse;
use crate::review::{
    current_workspace_fingerprint, decision_kind, fix_status_text, manual_status_text,
    retry_status_text, run_status_text, ReviewEffectPayload, ReviewEnableOverride, ReviewEngine,
    ReviewEngineConfig, ReviewLifecycleAction, ReviewLifecycleEvent, ReviewModelSelection,
    ReviewModelSetting, ReviewObservation, ReviewRunInput, ReviewRuntime, ReviewSink,
    ReviewTurnKind, ReviewTurnWork,
};

/// The custom row kind of reviewer advice (agent-only, host-authored).
pub(crate) const REVIEW_ADVICE_CUSTOM_TYPE: &str = "review_advice";

/// The custom row kind of one auto-continue turn.
pub(crate) const REVIEW_CONTINUATION_CUSTOM_TYPE: &str = "review_continuation";

/// The queue key of the single parked auto-continue.
pub(crate) const REVIEW_CONTINUATION_QUEUE_KEY: &str = "review_auto_continue";

/// Whether durable custom rows claiming a review kind must be refused.
#[must_use]
pub(crate) fn is_reserved_review_custom_type(row: &Value) -> bool {
    matches!(
        row.get("customType").and_then(Value::as_str),
        Some(REVIEW_ADVICE_CUSTOM_TYPE | REVIEW_CONTINUATION_CUSTOM_TYPE)
    )
}

/// The refusal text for a client-supplied review custom row.
#[must_use]
pub(crate) fn review_message_intake_error() -> String {
    "Reviewer advice is daemon-authored; custom rows cannot claim its kind.".to_string()
}

impl Worker {
    /// Install the runtime's effect sink. Runs once at construction; the
    /// sink clones this worker's seams so no lock or self-reference is held.
    pub(crate) fn install_review_sink(&self) {
        let runtime = Arc::downgrade(&self.review);
        let core = Arc::clone(&self.core);
        let events = Arc::clone(&self.events);
        let agent_engine = self.agent_engine.clone();
        let user_bash = Arc::clone(&self.user_bash);
        let recovery = Arc::clone(&self.recovery);
        let work_notify = Arc::clone(&self.work_notify);
        let agent_dir = self.config.agent_dir.clone();
        let sink: ReviewSink = Arc::new(move |payload| {
            let Some(runtime) = runtime.upgrade() else {
                return;
            };
            emit_review_events(&core, &events, &payload);
            for action in &payload.actions {
                match action {
                    ReviewLifecycleAction::StartReview(request) => {
                        spawn_review(
                            &runtime,
                            request,
                            &core,
                            &agent_engine,
                            &user_bash,
                            &agent_dir,
                        );
                    }
                    ReviewLifecycleAction::Deliver(batch) => {
                        let row = json!({
                            "role": "custom",
                            "customType": REVIEW_ADVICE_CUSTOM_TYPE,
                            "content": batch.message,
                            "display": false,
                            "details": {
                                "keys": batch.keys,
                                "findingIds": batch.finding_ids,
                            },
                            "timestamp": crate::review::now_ms(),
                        });
                        core.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .pending_next_turn
                            .push(row);
                    }
                    ReviewLifecycleAction::CancelActiveReview => runtime.cancel_active(),
                }
            }
            if let Some(turn) = payload.continuation {
                admit_review_continuation(&core, &recovery, &work_notify, &turn);
            }
        });
        self.review.install_sink(sink);
    }

    /// Rebind the runtime onto the current session after create or a session
    /// replacement. A session with no durable artifact directory stays
    /// unbound (review is unavailable rather than writing somewhere else).
    pub(crate) fn bind_review(&self) {
        let (binding, latest_turn_id) = {
            let mut core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cwd = core.cwd.clone();
            let Some(store) = core.store.as_mut() else {
                return;
            };
            if store.path.as_os_str().is_empty() {
                return;
            }
            let latest_turn_id = store
                .session_messages(
                    -32,
                    32,
                    |role| matches!(role, "user" | "assistant" | "custom"),
                    &std::collections::HashSet::new(),
                )
                .and_then(|page| {
                    page.rows.iter().rev().find_map(|(_, _, message)| {
                        message
                            .get("turnId")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                });
            let Some(artifact_dir) =
                crate::scheduled_jobs::session_artifact_dir(&store.path, store.session_id())
            else {
                return;
            };
            (
                crate::review::ReviewBinding {
                    cwd: std::path::PathBuf::from(&cwd),
                    artifact_dir,
                    session_id: store.session_id().to_string(),
                },
                latest_turn_id,
            )
        };
        self.review.bind(&binding);
        if let Some(turn_id) = latest_turn_id {
            self.review.set_current_turn_id(&turn_id);
        }
    }

    /// The probes the lifecycle reads: turn, queue, children, shells, and the
    /// armed goal continuation.
    pub(crate) async fn review_observation(&self) -> ReviewObservation {
        let (active_turn, queued_user_input) = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                core.busy,
                !core.steering.is_empty() || !core.follow_up.is_empty(),
            )
        };
        observe_review(
            active_turn,
            queued_user_input,
            self.agent_engine.as_ref(),
            &self.user_bash,
        )
        .await
    }

    /// `review_get_state`: the lazily synced projection.
    pub(crate) fn handle_review_get_state(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("review_get_state") {
            return response;
        }
        self.review.refresh();
        response_success(
            None,
            "review_get_state",
            Some(json!({ "state": self.review.snapshot() })),
        )
    }

    /// `review_run_now`: start, queue, or report the one active run.
    pub(crate) async fn handle_review_run_now(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("review_run_now") {
            return response;
        }
        if let Some(reason) = self.review.unavailable_reason() {
            return response_failure(None, "review_run_now", &reason, None);
        }
        let observation = self.review_observation().await;
        let status = self.review.manual_run_now(&observation);
        response_success(
            None,
            "review_run_now",
            Some(json!({ "status": manual_status_text(status) })),
        )
    }

    /// `review_retry_run { runId }`: retry one failed attempt in its chain.
    pub(crate) async fn handle_review_retry_run(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("review_retry_run") {
            return response;
        }
        let run_id = payload
            .get("runId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if run_id.is_empty() {
            return response_failure(
                None,
                "review_retry_run",
                "review_retry_run requires a runId",
                None,
            );
        }
        if let Some(reason) = self.review.unavailable_reason() {
            return response_failure(None, "review_retry_run", &reason, None);
        }
        let observation = self.review_observation().await;
        let cwd = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cwd
            .clone();
        let fingerprint = current_workspace_fingerprint(Path::new(&cwd)).await;
        match self.review.retry_run(run_id, &observation, &fingerprint) {
            Ok(status) => response_success(
                None,
                "review_retry_run",
                Some(json!({ "status": retry_status_text(status) })),
            ),
            Err(error) => response_failure(None, "review_retry_run", &error, None),
        }
    }

    /// `review_cancel`: stop the active attempt and clear one parked request.
    pub(crate) fn handle_review_cancel(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("review_cancel") {
            return response;
        }
        let cancelled = self.review.cancel_review();
        response_success(
            None,
            "review_cancel",
            Some(json!({
                "status": if cancelled { "cancelled" } else { "idle" }
            })),
        )
    }

    /// `review_fix_in_new_turn { findingIds }`: one manual continuation turn
    /// for the selected chains while the session is quiescent (#59).
    pub(crate) async fn handle_review_fix_in_new_turn(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("review_fix_in_new_turn") {
            return response;
        }
        let finding_ids = match payload.get("findingIds") {
            Some(Value::Array(values)) => {
                let mut ids = Vec::with_capacity(values.len());
                for value in values {
                    let Some(finding_id) = value.as_str() else {
                        return response_failure(
                            None,
                            "review_fix_in_new_turn",
                            "review_fix_in_new_turn findingIds must be strings",
                            None,
                        );
                    };
                    ids.push(finding_id.to_string());
                }
                ids
            }
            None | Some(Value::Null) => {
                return response_failure(
                    None,
                    "review_fix_in_new_turn",
                    "review_fix_in_new_turn requires findingIds",
                    None,
                )
            }
            Some(_) => {
                return response_failure(
                    None,
                    "review_fix_in_new_turn",
                    "review_fix_in_new_turn findingIds must be an array",
                    None,
                )
            }
        };
        if finding_ids.is_empty() {
            return response_failure(
                None,
                "review_fix_in_new_turn",
                "review_fix_in_new_turn requires at least one finding id",
                None,
            );
        }
        if let Some(reason) = self.review.unavailable_reason() {
            return response_failure(None, "review_fix_in_new_turn", &reason, None);
        }
        let observation = self.review_observation().await;
        match self.review.fix_in_new_turn(&finding_ids, &observation) {
            Ok(answer) => response_success(
                None,
                "review_fix_in_new_turn",
                Some(json!({
                    "outcome": fix_status_text(answer.outcome),
                    "turnId": answer.turn_id,
                    "skipped": answer.skipped,
                })),
            ),
            Err(error) => response_failure(None, "review_fix_in_new_turn", &error, None),
        }
    }

    /// `review_delete_run { runId }`: remove one failed/incomplete run row.
    pub(crate) fn handle_review_delete_run(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("review_delete_run") {
            return response;
        }
        let run_id = payload
            .get("runId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if run_id.is_empty() {
            return response_failure(
                None,
                "review_delete_run",
                "review_delete_run requires a runId",
                None,
            );
        }
        match self.review.delete_run(run_id) {
            Ok(state) => {
                response_success(None, "review_delete_run", Some(json!({ "state": state })))
            }
            Err(error) => response_failure(None, "review_delete_run", &error, None),
        }
    }

    /// `review_decide { findingId, kind, note? }`.
    pub(crate) fn handle_review_decide(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("review_decide") {
            return response;
        }
        let finding_id = payload
            .get("findingId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if finding_id.is_empty() {
            return response_failure(
                None,
                "review_decide",
                "review_decide requires a findingId",
                None,
            );
        }
        let kind = match payload.get("kind") {
            Some(value) => match serde_json::from_value::<DaemonReviewDecision>(value.clone()) {
                Ok(kind) => decision_kind(kind),
                Err(_) => {
                    return response_failure(
                        None,
                        "review_decide",
                        "review_decide kind must be not_issue, wont_fix, or reopen",
                        None,
                    )
                }
            },
            None => {
                return response_failure(
                    None,
                    "review_decide",
                    "review_decide requires a kind",
                    None,
                )
            }
        };
        let note = match payload.get("note") {
            None | Some(Value::Null) => None,
            Some(Value::String(note)) => Some(note.clone()),
            Some(_) => {
                return response_failure(
                    None,
                    "review_decide",
                    "review_decide note must be a string",
                    None,
                )
            }
        };
        match self.review.decide(finding_id, kind, note) {
            Ok(finding_id) => response_success(
                None,
                "review_decide",
                Some(json!({ "findingId": finding_id })),
            ),
            Err(error) => response_failure(None, "review_decide", &error, None),
        }
    }

    /// `review_update_session { enabled?, autoContinue? }`.
    pub(crate) fn handle_review_update_session(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("review_update_session") {
            return response;
        }
        let enabled = match payload.get("enabled") {
            None | Some(Value::Null) => None,
            Some(value) => match serde_json::from_value::<DaemonReviewEnable>(value.clone()) {
                Ok(enable) => Some(match enable {
                    DaemonReviewEnable::Inherit => ReviewEnableOverride::Inherit,
                    DaemonReviewEnable::On => ReviewEnableOverride::On,
                    DaemonReviewEnable::Off => ReviewEnableOverride::Off,
                }),
                Err(_) => {
                    return response_failure(
                        None,
                        "review_update_session",
                        "review_update_session enabled must be inherit, on, or off",
                        None,
                    )
                }
            },
        };
        let auto_continue = match payload.get("autoContinue") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_bool() {
                Some(auto_continue) => Some(auto_continue),
                None => {
                    return response_failure(
                        None,
                        "review_update_session",
                        "review_update_session autoContinue must be a boolean",
                        None,
                    )
                }
            },
        };
        match self.review.update_session(enabled, auto_continue) {
            Ok(_) => response_success(
                None,
                "review_update_session",
                Some(json!({ "state": self.review.snapshot() })),
            ),
            Err(error) => response_failure(None, "review_update_session", &error, None),
        }
    }
}

impl TurnRunner {
    /// The turn class: only a plain user prompt is `User`; injected custom,
    /// agent-message, scheduled, and goal rows are host turns.
    #[must_use]
    pub(crate) fn review_turn_kind(first: &QueuedItem) -> ReviewTurnKind {
        if first
            .custom_message
            .as_ref()
            .and_then(|row| row.get("customType"))
            .and_then(Value::as_str)
            == Some(REVIEW_CONTINUATION_CUSTOM_TYPE)
        {
            return ReviewTurnKind::FixContinuation;
        }
        let host = first.policy == TurnPolicy::Injected
            || first.custom_message.is_some()
            || first.agent_message.is_some()
            || first.queue_key.is_some();
        if host {
            ReviewTurnKind::HostContinuation
        } else {
            ReviewTurnKind::User
        }
    }

    /// The workspace fingerprint for this turn, or an empty string when the
    /// reviewer is unavailable, unbound, or has no model (delivery and diff
    /// checks are then skipped). Automatic review being off does not skip it.
    pub(crate) async fn review_fingerprint(&self) -> String {
        if !self.review.wants_fingerprint() {
            return String::new();
        }
        let cwd = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cwd
            .clone();
        current_workspace_fingerprint(Path::new(&cwd)).await
    }

    /// The settled turn's work facts for the lifecycle classifier.
    #[must_use]
    pub(crate) fn review_turn_work(
        &self,
        tool_baseline: u64,
        start_fingerprint: &str,
        settle_fingerprint: &str,
        final_answer_chars: usize,
    ) -> ReviewTurnWork {
        let total = self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tool_use_count;
        let work_items = total.saturating_sub(tool_baseline);
        let work_items = u32::try_from(work_items).unwrap_or(u32::MAX);
        ReviewTurnWork {
            work_items,
            diff_changed: !start_fingerprint.is_empty()
                && !settle_fingerprint.is_empty()
                && start_fingerprint != settle_fingerprint,
            final_answer_chars,
        }
    }

    /// The observation probe on the runner: the agent engine is the weak
    /// inbox engine the runner already holds.
    pub(crate) async fn review_observation(&self) -> ReviewObservation {
        let agent_engine = self
            .inbox_engine
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        observe_from_core(&self.core, agent_engine.as_ref(), &self.user_bash).await
    }
}

/// Emit the batch's wire events: one state change per revision, plus the
/// terminal run row when the batch finished one.
fn emit_review_events(
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<crate::worker::EventPump>,
    payload: &ReviewEffectPayload,
) {
    emit_worker_event_with(
        core,
        events,
        json!({
            "type": "review_state_changed",
            "sessionId": payload.session_id,
            "revision": payload.revision,
            "generation": payload.generation,
            "state": payload.state,
            "activeRunId": payload.active_run_id,
        }),
    );
    for event in &payload.events {
        if let ReviewLifecycleEvent::RunFinished { run_id, status } = event {
            emit_worker_event_with(
                core,
                events,
                json!({
                    "type": "review_run_finished",
                    "sessionId": payload.session_id,
                    "runId": run_id,
                    "status": run_status_text(*status),
                    "revision": payload.revision,
                }),
            );
        }
    }
}

/// Spawn one review engine attempt. The plan claims the runtime's in-memory
/// slot first, so a late report from a replaced attempt is discarded.
fn spawn_review(
    runtime: &Arc<ReviewRuntime>,
    request: &crate::review::ReviewStartRequest,
    core: &Arc<Mutex<SessionCore>>,
    agent_engine: &Option<Arc<crate::agent_engine::AgentSessionEngine>>,
    user_bash: &Arc<crate::user_bash::UserBash>,
    agent_dir: &Path,
) {
    let plan = match runtime.begin_attempt(request) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("pa-daemon: native review could not start: {error}");
            let runtime = Arc::clone(runtime);
            let core = Arc::clone(core);
            let agent_engine = agent_engine.clone();
            let user_bash = Arc::clone(user_bash);
            let attempt = request.attempt;
            tokio::spawn(async move {
                let observation = observe_from_core(&core, agent_engine.as_ref(), &user_bash).await;
                runtime.fail_attempt(attempt, &observation);
            });
            return;
        }
    };
    let runtime = Arc::clone(runtime);
    let core = Arc::clone(core);
    let agent_engine = agent_engine.clone();
    let user_bash = Arc::clone(user_bash);
    let agent_dir = agent_dir.to_path_buf();
    tokio::spawn(async move {
        let timeline = {
            let core = core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core.store
                .as_ref()
                .map_or_else(Vec::default, crate::session_store::SessionFile::messages)
        };
        let timeline = timeline
            .into_iter()
            .filter_map(|message| serde_json::from_value(message).ok())
            .collect();
        let selection = plan.model.as_ref().map_or_else(
            || ReviewModelSelection {
                provider: String::new(),
                model: String::new(),
                reasoning: None,
            },
            |model: &ReviewModelSetting| ReviewModelSelection {
                provider: model.provider.clone(),
                model: model.id.clone(),
                reasoning: model.reasoning,
            },
        );
        // The lifecycle's state event is emitted before the asynchronous
        // engine writes the run row, so a client that loads it in that window
        // sees "running" with no source turn and no card scan. Publish one
        // more snapshot once the run row exists.
        let (run_started, mut run_started_rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime_after_start = Arc::clone(&runtime);
        tokio::spawn(async move {
            if run_started_rx.recv().await.is_some() {
                runtime_after_start.refresh();
            }
        });
        let report = ReviewEngine::new(ReviewEngineConfig {
            cwd: plan.binding.cwd.clone(),
            agent_dir,
            artifact_dir: plan.binding.artifact_dir.clone(),
            session_id: plan.binding.session_id.clone(),
            model: selection,
            retry_of_run_id: plan.retry_of_run_id.clone(),
            settings: plan.settings.clone(),
            timeout_seconds: plan.timeout_seconds,
            max_output_tokens: plan.max_output_tokens,
            format_retries: plan.format_retries,
            output_language: plan.output_language,
            cancel: Some(plan.cancel.clone()),
            run_started: Some(run_started),
        })
        .run(ReviewRunInput {
            trigger: plan.trigger,
            generation: plan.generation,
            source_seq: plan.source_seq,
            source_turn_id: plan.source_turn_id,
            timeline,
        })
        .await;
        let observation = observe_from_core(&core, agent_engine.as_ref(), &user_bash).await;
        match report {
            Ok(report) => runtime.complete_attempt(plan.attempt, &report, &observation),
            Err(error) => {
                eprintln!("pa-daemon: native review run failed: {error}");
                runtime.fail_attempt(plan.attempt, &observation);
            }
        }
    });
}

/// Admit the one auto-continue turn as an invisible follow-up row.
fn admit_review_continuation(
    core: &Arc<Mutex<SessionCore>>,
    recovery: &Arc<Mutex<Option<crate::journal::WorkerRecoveryJournal>>>,
    work_notify: &Arc<WorkNotify>,
    turn: &crate::review::ReviewContinuationTurn,
) {
    let row = json!({
        "role": "custom",
        "customType": REVIEW_CONTINUATION_CUSTOM_TYPE,
        "content": turn.message,
        "display": false,
        "details": {
            "kind": turn.kind,
            "turnId": turn.turn_id,
            "findingIds": turn.finding_ids,
            "findings": turn.findings,
        },
        "timestamp": crate::review::now_ms(),
    });
    {
        let mut core = core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        core.follow_up.push_back(QueuedItem {
            priority: QueuePriority::Background,
            preview: None,
            message: turn.message.clone(),
            custom_message: Some(row),
            agent_message: None,
            queue_key: Some(REVIEW_CONTINUATION_QUEUE_KEY.to_string()),
            admission_id: None,
            images: Vec::new(),
            done: None,
            queue_visible: false,
            policy: TurnPolicy::Injected,
            forced_batch: false,
        });
    }
    checkpoint_queue_recovery(
        recovery,
        core,
        QueueCheckpoint::Admitted {
            operation: "review_auto_continue",
        },
    );
    work_notify.notify_waiters();
}

/// The observation probe over the live core: the turn and queue flags come
/// from the caller, children/goal from the engine, shells from user-bash.
pub(crate) async fn observe_from_core(
    core: &Arc<Mutex<SessionCore>>,
    agent_engine: Option<&Arc<crate::agent_engine::AgentSessionEngine>>,
    user_bash: &Arc<crate::user_bash::UserBash>,
) -> ReviewObservation {
    let (active_turn, queued_user_input) = {
        let core = core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            core.busy,
            !core.steering.is_empty() || !core.follow_up.is_empty(),
        )
    };
    observe_review(active_turn, queued_user_input, agent_engine, user_bash).await
}

/// The async observation probe: children and the armed goal continuation come
/// from the live agent engine; shells from the user-bash slot.
pub(crate) async fn observe_review(
    active_turn: bool,
    queued_user_input: bool,
    agent_engine: Option<&Arc<crate::agent_engine::AgentSessionEngine>>,
    user_bash: &Arc<crate::user_bash::UserBash>,
) -> ReviewObservation {
    let (running_children, goal_continuation_armed) = if let Some(engine) = agent_engine {
        // The review gate needs only "is any direct child running". Reading the
        // lock-free active count avoids `child_snapshots`, which locks every
        // child record: with dozens of children that walk can take seconds and
        // it sits on the turn-settle path before the next queued prompt starts.
        let running = engine.children.as_ref().map_or(0, |children| {
            u32::try_from(children.active_child_count()).unwrap_or(u32::MAX)
        });
        let armed = engine
            .goal_pending_handle()
            .is_some_and(|pending| pending.load(Ordering::SeqCst));
        (running, armed)
    } else {
        (0, false)
    };
    ReviewObservation {
        active_turn,
        queued_user_input,
        running_children,
        background_shells: u32::from(user_bash.is_running()),
        goal_continuation_armed,
        // The factory run registry is kernel-owned; a factory run never holds
        // review (see `ReviewObservation`), so it is observed as inactive.
        factory_active: false,
    }
}

/// Character count of an assistant message's text blocks (the final answer
/// size the lifecycle's substantive-turn classifier reads).
#[must_use]
pub(crate) fn assistant_text_chars(message: &Value) -> usize {
    match message.get("content") {
        Some(Value::String(text)) => text.chars().count(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .map(|text| text.chars().count())
            .sum(),
        _ => 0,
    }
}
