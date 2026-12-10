//! Focused lifecycle tests (#56): substantive classification, child/background
//! holds, manual Review now queueing, user-turn delivery fences, the 24-hour
//! TTL, auto-off/manual behavior, failure/inconclusive auto gating, the
//! one-continuation-per-chain budget, and generation staleness. They use the
//! real locked store; no provider call is involved.

use pa_types::ai::Usage;

use super::*;

fn open_lifecycle(temp: &tempfile::TempDir, enabled: bool, auto_continue: bool) -> ReviewLifecycle {
    let store = ReviewStore::new(
        temp.path().join("session-artifacts").join("sess-1"),
        "sess-1",
    );
    ReviewLifecycle::open(
        store,
        ReviewLifecycleConfig {
            enabled,
            auto_continue,
        },
    )
    .expect("open lifecycle")
}

fn observation() -> ReviewObservation {
    ReviewObservation::default()
}

fn candidate(key: &str, severity: ReviewSeverity, fingerprint: &str) -> ReviewFindingCandidate {
    ReviewFindingCandidate {
        key: key.to_string(),
        normalized: key.to_string(),
        path: format!("src/{key}.rs"),
        severity,
        summary: format!("summary for {key}"),
        details: format!("details for {key}"),
        evidence: vec![ReviewEvidence {
            kind: ReviewEvidenceKind::File,
            path: Some(format!("src/{key}.rs")),
            line_start: Some(10),
            line_end: Some(12),
            seq: None,
            excerpt: "excerpt".to_string(),
            truncated: false,
        }],
        evidence_fingerprint: fingerprint.to_string(),
    }
}

fn run_review(
    lifecycle: &ReviewLifecycle,
    status: ReviewRunStatus,
    findings: Vec<ReviewFindingCandidate>,
    fingerprint: &str,
    now: i64,
) -> ReviewRunReport {
    let run_id = lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Manual,
            generation: lifecycle.generation(),
            source_seq: lifecycle.source_seq(),
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now,
        })
        .expect("begin run");
    let outcome = lifecycle
        .store()
        .complete_run(CompleteReviewRun {
            run_id,
            status,
            summary: None,
            provider: None,
            model: None,
            failure_kind: None,
            failure_code: None,
            evidence_fingerprint: None,
            usage: Usage::default(),
            error: None,
            missing_evidence: Vec::new(),
            findings,
            resolved_keys: Vec::new(),
            withdrawn_keys: Vec::new(),
            now_ms: now.saturating_add(1),
        })
        .expect("complete run");
    if status.applies_findings() {
        lifecycle
            .store()
            .set_workspace_fingerprint(fingerprint, now.saturating_add(1))
            .expect("fingerprint");
    }
    ReviewRunReport {
        outcome,
        usage: Usage::default(),
        evidence_fingerprint: fingerprint.to_string(),
        summary: None,
        error: None,
        missing_evidence: Vec::new(),
    }
}

fn seed_finding(
    lifecycle: &ReviewLifecycle,
    key: &str,
    severity: ReviewSeverity,
    fingerprint: &str,
) -> (String, ReviewRunReport) {
    let now = now_ms();
    let report = run_review(
        lifecycle,
        ReviewRunStatus::Findings,
        vec![candidate(key, severity, fingerprint)],
        fingerprint,
        now,
    );
    let finding_id = lifecycle
        .store()
        .load()
        .expect("load")
        .findings
        .iter()
        .find(|finding| finding.key == key)
        .expect("seeded finding")
        .finding_id
        .clone();
    (finding_id, report)
}

fn substantive() -> ReviewTurnWork {
    ReviewTurnWork {
        work_items: 1,
        ..ReviewTurnWork::default()
    }
}

#[test]
fn routine_turn_never_starts_a_review() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let effect = lifecycle.on_turn_settled(
        ReviewTurnWork {
            work_items: 0,
            diff_changed: false,
            final_answer_chars: REVIEW_SUBSTANTIVE_ANSWER_CHARS,
        },
        &observation(),
    );
    assert!(effect.actions.is_empty());
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Idle);

    let effect = lifecycle.on_turn_settled(
        ReviewTurnWork {
            work_items: 0,
            diff_changed: true,
            final_answer_chars: 0,
        },
        &observation(),
    );
    assert!(matches!(
        effect.actions.as_slice(),
        [ReviewLifecycleAction::StartReview(_)]
    ));
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Running);
}

#[test]
fn a_fix_continuation_is_reviewed_even_when_the_answer_is_short() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    lifecycle
        .on_turn_started(ReviewTurnKind::FixContinuation, "fp-a")
        .expect("turn started");
    let effect = lifecycle.on_turn_settled(ReviewTurnWork::default(), &observation());
    assert!(matches!(
        effect.actions.as_slice(),
        [ReviewLifecycleAction::StartReview(_)]
    ));
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Running);
}

#[test]
fn a_routine_host_turn_still_needs_substantive_work() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    lifecycle
        .on_turn_started(ReviewTurnKind::HostContinuation, "fp-a")
        .expect("turn started");
    let effect = lifecycle.on_turn_settled(ReviewTurnWork::default(), &observation());
    assert!(effect.actions.is_empty());
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Idle);
}

#[test]
fn substantive_turn_schedules_exactly_one_review() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let first = lifecycle.on_turn_settled(substantive(), &observation());
    assert_eq!(
        first
            .actions
            .iter()
            .filter(|action| matches!(action, ReviewLifecycleAction::StartReview(_)))
            .count(),
        1
    );
    let second = lifecycle.on_turn_settled(substantive(), &observation());
    assert!(second.actions.is_empty());
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Running);
}

#[test]
fn children_hold_review_while_goals_and_factory_do_not() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let held = ReviewObservation {
        running_children: 1,
        goal_continuation_armed: true,
        factory_active: true,
        ..ReviewObservation::default()
    };
    let effect = lifecycle.on_turn_settled(substantive(), &held);
    assert!(effect.actions.is_empty());
    assert_eq!(lifecycle.state(), ReviewLifecycleState::PendingPostTurn);
    assert!(lifecycle.on_quiescent(&held).actions.is_empty());

    let released = ReviewObservation {
        goal_continuation_armed: true,
        factory_active: true,
        ..ReviewObservation::default()
    };
    let effect = lifecycle.on_quiescent(&released);
    assert!(matches!(
        effect.actions.as_slice(),
        [ReviewLifecycleAction::StartReview(_)]
    ));
}

#[test]
fn queued_user_input_supersedes_a_parked_review() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let held = ReviewObservation {
        running_children: 1,
        ..ReviewObservation::default()
    };
    let effect = lifecycle.on_turn_settled(substantive(), &held);
    assert_eq!(effect.state, ReviewLifecycleState::PendingPostTurn);

    let effect = lifecycle
        .on_turn_started(ReviewTurnKind::User, "")
        .expect("user turn start");
    assert!(effect.actions.is_empty());
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Idle);
    assert!(lifecycle.on_quiescent(&observation()).actions.is_empty());
}

#[test]
fn manual_review_queues_one_request_while_busy() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let busy = ReviewObservation {
        active_turn: true,
        ..ReviewObservation::default()
    };
    let first = lifecycle.manual_review_now(&busy);
    assert_eq!(first.status, ManualReviewStatus::Queued);
    let second = lifecycle.manual_review_now(&busy);
    assert_eq!(second.status, ManualReviewStatus::AlreadyQueued);

    let effect = lifecycle.on_quiescent(&observation());
    assert!(matches!(
        effect.actions.as_slice(),
        [ReviewLifecycleAction::StartReview(_)]
    ));
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Running);
    let again = lifecycle.manual_review_now(&observation());
    assert_eq!(again.status, ManualReviewStatus::AlreadyRunning);
}

#[test]
fn delivery_is_fenced_and_only_at_user_turns() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    seed_finding(&lifecycle, "a", ReviewSeverity::Concern, "fp-a");

    let host = lifecycle
        .on_turn_started(ReviewTurnKind::HostContinuation, "fp-a")
        .expect("host start");
    assert!(host.actions.is_empty());

    let stale = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-b")
        .expect("stale user start");
    assert!(stale.actions.is_empty());
    let state = lifecycle.store().load().expect("load");
    let finding_a = state
        .findings
        .iter()
        .find(|finding| finding.key == "a")
        .expect("finding a");
    assert_eq!(finding_a.delivery.status, ReviewDeliveryStatus::Stale);

    seed_finding(&lifecycle, "b", ReviewSeverity::Blocker, "fp-b");
    let delivered = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-b")
        .expect("deliver");
    let batch = delivered
        .actions
        .iter()
        .find_map(|action| match action {
            ReviewLifecycleAction::Deliver(batch) => Some(batch),
            ReviewLifecycleAction::StartReview(_) | ReviewLifecycleAction::CancelActiveReview => {
                None
            }
        })
        .expect("delivery action");
    assert_eq!(batch.keys, vec!["b".to_string()]);
    assert!(batch.message.contains("summary for b"));
    assert!(batch.message.contains("src/b.rs:10-12"));

    let again = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-b")
        .expect("second user start");
    assert!(again.actions.is_empty());
    let state = lifecycle.store().load().expect("load");
    let finding_b = state
        .findings
        .iter()
        .find(|finding| finding.key == "b")
        .expect("finding b");
    assert_eq!(finding_b.delivery.status, ReviewDeliveryStatus::Delivered);
    assert_eq!(finding_b.delivery.delivered_count, 1);
}

#[test]
fn expired_advice_is_not_delivered() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let expired_at = now_ms() - REVIEW_DELIVERY_TTL_MS - 1_000;
    run_review(
        &lifecycle,
        ReviewRunStatus::Findings,
        vec![candidate("a", ReviewSeverity::Blocker, "fp-a")],
        "fp-a",
        expired_at,
    );

    let effect = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-a")
        .expect("user start");
    assert!(effect.actions.is_empty());
    let state = lifecycle.store().load().expect("load");
    assert_eq!(
        state.findings[0].delivery.status,
        ReviewDeliveryStatus::Expired
    );
}

#[test]
fn auto_off_keeps_pending_advice_and_manual_review() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");

    let off = lifecycle.set_enabled(false).expect("disable");
    assert!(!off
        .events
        .iter()
        .any(|event| matches!(event, ReviewLifecycleEvent::DeliveryCancelled { .. })));
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.findings[0].status, ReviewFindingStatus::Open);
    assert_eq!(
        state.findings[0].delivery.status,
        ReviewDeliveryStatus::Pending
    );
    let manual = lifecycle.manual_review_now(&observation());
    assert_eq!(manual.status, ManualReviewStatus::Started);
    assert!(manual.request.is_some());
}

#[test]
fn auto_off_keeps_the_active_manual_run() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let started = lifecycle.manual_review_now(&observation());
    let request = started.request.expect("manual request");
    lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: request.trigger,
            generation: request.generation,
            source_seq: request.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin run");

    let off = lifecycle.set_enabled(false).expect("disable");
    assert!(!off
        .actions
        .iter()
        .any(|action| matches!(action, ReviewLifecycleAction::CancelActiveReview)));
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.runs[0].status, ReviewRunStatus::Running);
    assert!(state.active_run_id.is_some());
}

#[test]
fn auto_off_cancels_the_active_post_turn_run() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let effect = lifecycle.on_turn_settled(substantive(), &observation());
    let request = effect
        .actions
        .into_iter()
        .find_map(|action| match action {
            ReviewLifecycleAction::StartReview(request) => Some(request),
            _ => None,
        })
        .expect("post-turn request");
    lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: request.trigger,
            generation: request.generation,
            source_seq: request.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin run");

    let off = lifecycle.set_enabled(false).expect("disable");
    assert!(off
        .actions
        .iter()
        .any(|action| matches!(action, ReviewLifecycleAction::CancelActiveReview)));
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.runs[0].status, ReviewRunStatus::Cancelled);
    assert!(state.active_run_id.is_none());
}

#[test]
fn an_engine_error_clears_the_active_slot() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let started = lifecycle.manual_review_now(&observation());
    let request = started.request.expect("manual request");
    lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: request.trigger,
            generation: request.generation,
            source_seq: request.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin run");

    let effect = lifecycle
        .on_review_error(request.attempt, &observation())
        .expect("review error");
    assert_eq!(effect.state, ReviewLifecycleState::Idle);
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.runs[0].status, ReviewRunStatus::Interrupted);
}

#[test]
fn a_normal_completion_clears_the_active_slot() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let started = lifecycle.manual_review_now(&observation());
    let request = started.request.expect("manual request");
    let run_id = lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: request.trigger,
            generation: request.generation,
            source_seq: request.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin run");

    let outcome = lifecycle
        .store()
        .complete_run(CompleteReviewRun {
            run_id,
            status: ReviewRunStatus::Pass,
            summary: None,
            provider: None,
            model: None,
            failure_kind: None,
            failure_code: None,
            evidence_fingerprint: None,
            usage: Usage::default(),
            error: None,
            missing_evidence: Vec::new(),
            findings: Vec::new(),
            resolved_keys: Vec::new(),
            withdrawn_keys: Vec::new(),
            now_ms: now_ms(),
        })
        .expect("complete run");
    assert!(!outcome.stale);
    let report = ReviewRunReport {
        outcome,
        usage: Usage::default(),
        evidence_fingerprint: "fp-a".to_string(),
        summary: None,
        error: None,
        missing_evidence: Vec::new(),
    };
    let effect = lifecycle
        .on_review_finished(Some(request.attempt), &report, &observation())
        .expect("finish");
    assert_eq!(effect.state, ReviewLifecycleState::Idle);
}

#[test]
fn a_user_turn_stales_an_in_flight_review_without_wedging_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let started = lifecycle.manual_review_now(&observation());
    let request = started.request.expect("manual request");
    let run_id = lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: request.trigger,
            generation: request.generation,
            source_seq: request.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin run");

    let effect = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-a")
        .expect("turn start");
    assert!(effect
        .actions
        .iter()
        .any(|action| matches!(action, ReviewLifecycleAction::CancelActiveReview)));
    assert_eq!(effect.state, ReviewLifecycleState::Idle);
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.runs[0].status, ReviewRunStatus::Stale);
    assert_eq!(state.active_run_id, None);

    let outcome = lifecycle
        .store()
        .complete_run(CompleteReviewRun {
            run_id,
            status: ReviewRunStatus::Pass,
            summary: None,
            provider: None,
            model: None,
            failure_kind: None,
            failure_code: None,
            evidence_fingerprint: None,
            usage: Usage::default(),
            error: None,
            missing_evidence: Vec::new(),
            findings: Vec::new(),
            resolved_keys: Vec::new(),
            withdrawn_keys: Vec::new(),
            now_ms: now_ms(),
        })
        .expect("complete the stale run");
    assert!(outcome.stale);
    let report = ReviewRunReport {
        outcome,
        usage: Usage::default(),
        evidence_fingerprint: "fp-a".to_string(),
        summary: None,
        error: None,
        missing_evidence: Vec::new(),
    };
    let effect = lifecycle
        .on_review_finished(Some(request.attempt), &report, &observation())
        .expect("late report");
    assert_eq!(effect.state, ReviewLifecycleState::Idle);
}

#[test]
fn a_late_error_from_a_replaced_attempt_is_ignored() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let first = lifecycle
        .manual_review_now(&observation())
        .request
        .expect("first request");
    lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: first.trigger,
            generation: first.generation,
            source_seq: first.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin first run");
    lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-a")
        .expect("stale the first attempt");

    let second = lifecycle
        .manual_review_now(&observation())
        .request
        .expect("second request");
    let second_run_id = lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: second.trigger,
            generation: second.generation,
            source_seq: second.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin second run");

    let effect = lifecycle
        .on_review_error(first.attempt, &observation())
        .expect("late error");
    assert_eq!(effect.state, ReviewLifecycleState::Running);
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.active_run_id.as_deref(), Some(second_run_id.as_str()));
    assert_eq!(state.runs[1].status, ReviewRunStatus::Running);
}

#[test]
fn a_late_report_from_a_replaced_attempt_keeps_the_current_slot() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let first = lifecycle
        .manual_review_now(&observation())
        .request
        .expect("first request");
    let first_run_id = lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: first.trigger,
            generation: first.generation,
            source_seq: first.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin first run");
    lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-a")
        .expect("stale the first attempt");

    let second = lifecycle
        .manual_review_now(&observation())
        .request
        .expect("second request");
    let second_run_id = lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: second.trigger,
            generation: second.generation,
            source_seq: second.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin second run");

    let outcome = lifecycle
        .store()
        .complete_run(CompleteReviewRun {
            run_id: first_run_id,
            status: ReviewRunStatus::Pass,
            summary: None,
            provider: None,
            model: None,
            failure_kind: None,
            failure_code: None,
            evidence_fingerprint: None,
            usage: Usage::default(),
            error: None,
            missing_evidence: Vec::new(),
            findings: Vec::new(),
            resolved_keys: Vec::new(),
            withdrawn_keys: Vec::new(),
            now_ms: now_ms(),
        })
        .expect("complete the first run");
    let report = ReviewRunReport {
        outcome,
        usage: Usage::default(),
        evidence_fingerprint: "fp-a".to_string(),
        summary: None,
        error: None,
        missing_evidence: Vec::new(),
    };
    let effect = lifecycle
        .on_review_finished(Some(first.attempt), &report, &observation())
        .expect("late report");
    assert_eq!(effect.state, ReviewLifecycleState::Running);
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.active_run_id.as_deref(), Some(second_run_id.as_str()));
    assert_eq!(state.runs[1].status, ReviewRunStatus::Running);
}

fn run_failed_review(
    lifecycle: &ReviewLifecycle,
    kind: ReviewFailureKind,
    fingerprint: &str,
    now: i64,
) -> String {
    let run_id = lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Manual,
            generation: lifecycle.generation(),
            source_seq: lifecycle.source_seq(),
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now,
        })
        .expect("begin failed run");
    lifecycle
        .store()
        .complete_run(CompleteReviewRun {
            run_id: run_id.clone(),
            status: ReviewRunStatus::Failed,
            summary: None,
            provider: None,
            model: None,
            failure_kind: Some(kind),
            failure_code: Some("test_failure".to_string()),
            evidence_fingerprint: Some(fingerprint.to_string()),
            usage: Usage::default(),
            error: Some("test failure".to_string()),
            missing_evidence: Vec::new(),
            findings: Vec::new(),
            resolved_keys: Vec::new(),
            withdrawn_keys: Vec::new(),
            now_ms: now.saturating_add(1),
        })
        .expect("complete failed run");
    run_id
}

#[test]
fn failure_and_inconclusive_never_arm_auto_continue() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, true);
    let failed = run_review(
        &lifecycle,
        ReviewRunStatus::Failed,
        Vec::new(),
        "fp-a",
        now_ms(),
    );
    lifecycle
        .on_review_finished(None, &failed, &observation())
        .expect("finish failure");
    assert!(lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .is_none());

    let inconclusive = run_review(
        &lifecycle,
        ReviewRunStatus::Inconclusive,
        vec![candidate("a", ReviewSeverity::Blocker, "fp-a")],
        "fp-a",
        now_ms(),
    );
    lifecycle
        .on_review_finished(None, &inconclusive, &observation())
        .expect("finish inconclusive");
    assert!(lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .is_none());

    let delivered = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-a")
        .expect("user start");
    assert!(delivered
        .actions
        .iter()
        .any(|action| matches!(action, ReviewLifecycleAction::Deliver(_))));
}

#[test]
fn auto_continue_is_opt_in_and_independent_of_auto_review() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, false, false);
    let (_, report) = seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");
    lifecycle
        .on_review_finished(None, &report, &observation())
        .expect("finish");
    assert!(lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .is_none());

    let effect = lifecycle.set_auto_continue(true);
    assert_eq!(effect.state, ReviewLifecycleState::Idle);
    let (_, second) = seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");
    lifecycle
        .on_review_finished(None, &second, &observation())
        .expect("finish");
    let turn = lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .expect("auto turn");
    assert_eq!(turn.kind, ReviewContinuationKind::Auto);
    assert!(!turn.message.is_empty());
    let state = lifecycle.store().load().expect("load");
    let finding = &state.findings[0];
    assert!(finding.continuation.is_some());
    assert_eq!(finding.delivery.status, ReviewDeliveryStatus::Delivered);

    let (_, third) = seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");
    lifecycle
        .on_review_finished(None, &third, &observation())
        .expect("finish");
    assert!(lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .is_none());
}

#[test]
fn nits_deliver_but_never_auto_continue() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, true);
    let (_, report) = seed_finding(&lifecycle, "n", ReviewSeverity::Nit, "fp-n");
    lifecycle
        .on_review_finished(None, &report, &observation())
        .expect("finish");
    assert!(lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .is_none());
    let delivered = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-n")
        .expect("user start");
    assert!(delivered
        .actions
        .iter()
        .any(|action| matches!(action, ReviewLifecycleAction::Deliver(_))));
}

#[test]
fn a_user_turn_wins_the_auto_continue_race() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, true);
    let (_, report) = seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");
    lifecycle
        .on_review_finished(None, &report, &observation())
        .expect("finish");
    let start = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-a")
        .expect("user start");
    assert!(start.events.iter().any(|event| matches!(
        event,
        ReviewLifecycleEvent::AutoContinuationCancelled { .. }
    )));
    assert!(lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .is_none());
}

#[test]
fn queued_input_or_an_armed_goal_blocks_auto_continue() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, true);
    let (_, report) = seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");
    let queued = ReviewObservation {
        queued_user_input: true,
        ..ReviewObservation::default()
    };
    lifecycle
        .on_review_finished(None, &report, &queued)
        .expect("finish");
    assert!(lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .is_none());

    let (_, report) = seed_finding(&lifecycle, "b", ReviewSeverity::Concern, "fp-a");
    let goal = ReviewObservation {
        goal_continuation_armed: true,
        ..ReviewObservation::default()
    };
    lifecycle
        .on_review_finished(None, &report, &goal)
        .expect("finish");
    assert!(lifecycle
        .take_auto_continuation(&goal)
        .expect("take auto")
        .is_none());
}

#[test]
fn manual_fix_shares_the_one_chain_budget() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, true);
    let (finding_id, _) = seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");
    let fixed = lifecycle
        .request_fix_in_new_turn(&[finding_id.clone()], &observation())
        .expect("fix");
    assert_eq!(fixed.outcome, FixInNewTurnOutcome::Started);
    assert_eq!(
        fixed.turn.expect("manual turn").kind,
        ReviewContinuationKind::Manual
    );

    let again = lifecycle
        .request_fix_in_new_turn(&[finding_id], &observation())
        .expect("second fix");
    assert_eq!(again.outcome, FixInNewTurnOutcome::NoEligibleFindings);

    let (_, report) = seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");
    lifecycle
        .on_review_finished(None, &report, &observation())
        .expect("finish");
    assert!(lifecycle
        .take_auto_continuation(&observation())
        .expect("take auto")
        .is_none());
}

#[test]
fn generation_change_stales_advice_and_drops_a_parked_review() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    seed_finding(&lifecycle, "a", ReviewSeverity::Blocker, "fp-a");
    let held = ReviewObservation {
        running_children: 1,
        ..ReviewObservation::default()
    };
    let effect = lifecycle.on_turn_settled(substantive(), &held);
    assert_eq!(effect.state, ReviewLifecycleState::PendingPostTurn);

    let next_generation = lifecycle.generation().saturating_add(1);
    let effect = lifecycle
        .advance_generation(next_generation)
        .expect("generation");
    assert!(effect
        .events
        .iter()
        .any(|event| matches!(event, ReviewLifecycleEvent::DeliveryCancelled { .. })));
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Idle);
    assert!(lifecycle.on_quiescent(&observation()).actions.is_empty());

    let delivered = lifecycle
        .on_turn_started(ReviewTurnKind::User, "fp-a")
        .expect("user start");
    assert!(delivered.actions.is_empty());
    let state = lifecycle.store().load().expect("load");
    assert_eq!(
        state.findings[0].delivery.status,
        ReviewDeliveryStatus::Stale
    );
}

#[test]
fn a_generation_change_cancels_the_active_run() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let request = lifecycle
        .manual_review_now(&observation())
        .request
        .expect("manual request");
    lifecycle
        .store()
        .begin_run(BeginReviewRun {
            trigger: request.trigger,
            generation: request.generation,
            source_seq: request.source_seq,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin run");

    let next_generation = lifecycle.generation().saturating_add(1);
    let effect = lifecycle
        .advance_generation(next_generation)
        .expect("generation");
    assert!(effect
        .actions
        .iter()
        .any(|action| matches!(action, ReviewLifecycleAction::CancelActiveReview)));
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Idle);
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.runs[0].status, ReviewRunStatus::Stale);
    assert!(state.active_run_id.is_none());
}

#[test]
fn open_interrupts_a_run_left_running() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = ReviewStore::new(
        temp.path().join("session-artifacts").join("sess-1"),
        "sess-1",
    );
    store
        .begin_run(BeginReviewRun {
            trigger: ReviewTrigger::PostTurn,
            generation: 0,
            source_seq: 0,
            source_turn_id: None,
            retry_of_run_id: None,
            settings: None,
            provider: None,
            model: None,
            now_ms: now_ms(),
        })
        .expect("begin run");
    let lifecycle = ReviewLifecycle::open(
        store,
        ReviewLifecycleConfig {
            enabled: true,
            auto_continue: false,
        },
    )
    .expect("open");
    let state = lifecycle.store().load().expect("load");
    assert_eq!(state.runs[0].status, ReviewRunStatus::Interrupted);
}

#[test]
fn retry_starts_one_linked_attempt_and_is_idempotent_while_running() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let source = run_failed_review(&lifecycle, ReviewFailureKind::Protocol, "fp-a", now_ms());

    let result = lifecycle
        .retry_review(&source, &observation(), "fp-a")
        .expect("retry");
    assert_eq!(result.status, RetryReviewStatus::Started);
    let request = result.request.expect("request");
    assert_eq!(request.trigger, ReviewTrigger::Retry);
    assert_eq!(request.retry_of_run_id.as_deref(), Some(source.as_str()));
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Running);

    let again = lifecycle
        .retry_review(&source, &observation(), "fp-a")
        .expect("retry again");
    assert_eq!(again.status, RetryReviewStatus::AlreadyRunning);
}

#[test]
fn retry_queues_behind_a_running_attempt() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let source = run_failed_review(&lifecycle, ReviewFailureKind::Timeout, "fp-a", now_ms());
    let manual = lifecycle.manual_review_now(&observation());
    assert_eq!(manual.status, ManualReviewStatus::Started);

    let result = lifecycle
        .retry_review(&source, &observation(), "fp-a")
        .expect("retry");
    assert_eq!(result.status, RetryReviewStatus::Queued);
    assert_eq!(lifecycle.state(), ReviewLifecycleState::PendingRetry);
    let again = lifecycle
        .retry_review(&source, &observation(), "fp-a")
        .expect("retry again");
    assert_eq!(again.status, RetryReviewStatus::AlreadyQueued);
    assert!(lifecycle.cancel_pending());
    assert_eq!(lifecycle.state(), ReviewLifecycleState::Running);
}

#[test]
fn retry_rejects_moved_state_fingerprint_and_nonretryable_failure() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, true, false);
    let source = run_failed_review(&lifecycle, ReviewFailureKind::Protocol, "fp-a", now_ms());
    assert_eq!(
        lifecycle
            .retry_review(&source, &observation(), "fp-b")
            .expect("retry")
            .status,
        RetryReviewStatus::StateAdvanced
    );
    let nonretryable = run_failed_review(
        &lifecycle,
        ReviewFailureKind::ModelUnavailable,
        "fp-a",
        now_ms(),
    );
    assert_eq!(
        lifecycle
            .retry_review(&nonretryable, &observation(), "fp-a")
            .expect("retry")
            .status,
        RetryReviewStatus::NotRetryable
    );
    assert_eq!(
        lifecycle
            .retry_review("missing-run", &observation(), "fp-a")
            .expect("retry")
            .status,
        RetryReviewStatus::NotFound
    );
    lifecycle
        .advance_generation(lifecycle.generation().saturating_add(1))
        .expect("advance generation");
    assert_eq!(
        lifecycle
            .retry_review(&source, &observation(), "fp-a")
            .expect("retry")
            .status,
        RetryReviewStatus::StateAdvanced
    );
}

#[test]
fn retry_is_independent_of_auto_review() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut lifecycle = open_lifecycle(&temp, false, false);
    assert_eq!(
        lifecycle
            .retry_review("missing-run", &observation(), "fp-a")
            .expect("retry")
            .status,
        RetryReviewStatus::NotFound
    );
}
