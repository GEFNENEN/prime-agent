//! Store/schema acceptance tests (#54): round trip, fail-closed load,
//! revision and generation fencing, user-decision precedence, delivery,
//! continuation, and retention caps. They exercise the real locked store;
//! no reviewer engine is involved.

use pa_types::ai::Usage;

use super::*;

fn test_store(temp: &tempfile::TempDir) -> ReviewStore {
    ReviewStore::new(
        temp.path().join("session-artifacts").join("sess-1"),
        "sess-1",
    )
}

fn candidate(key: &str, fingerprint: &str, severity: ReviewSeverity) -> ReviewFindingCandidate {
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
            line_start: Some(1),
            line_end: Some(2),
            seq: None,
            excerpt: "excerpt".to_string(),
            truncated: false,
        }],
        evidence_fingerprint: fingerprint.to_string(),
    }
}

fn begin(store: &ReviewStore, now: i64) -> String {
    store
        .begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Manual,
            retry_of_run_id: None,
            settings: None,
            generation: 1,
            source_seq: 7,
            source_turn_id: None,
            provider: Some("provider".to_string()),
            model: Some("model".to_string()),
            now_ms: now,
        })
        .expect("begin run")
}

fn complete(
    store: &ReviewStore,
    run_id: String,
    status: ReviewRunStatus,
    findings: Vec<ReviewFindingCandidate>,
    now: i64,
) -> ReviewRunOutcome {
    store
        .complete_run(CompleteReviewRun {
            run_id,
            status,
            summary: Some("result".to_string()),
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
            now_ms: now,
        })
        .expect("complete run")
}

#[test]
fn state_round_trips_with_schema_delivery_and_read_model() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let run_id = begin(&store, 1_000);
    let outcome = complete(
        &store,
        run_id,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        2_000,
    );
    assert!(outcome.applied);
    assert_eq!(outcome.status, ReviewRunStatus::Findings);

    let state = store.load().expect("load");
    assert_eq!(state.schema_version, REVIEW_STATE_SCHEMA_VERSION);
    assert_eq!(state.findings.len(), 1);
    let finding = &state.findings[0];
    assert_eq!(finding.status, ReviewFindingStatus::Open);
    assert_eq!(finding.severity, ReviewSeverity::Blocker);
    assert_eq!(finding.updated_revision, state.revision);
    assert_eq!(finding.delivery.status, ReviewDeliveryStatus::Pending);
    assert_eq!(
        finding.delivery.expires_at,
        Some(2_000 + REVIEW_DELIVERY_TTL_MS)
    );
    assert_eq!(state.runs.len(), 1);
    assert_eq!(state.runs[0].started_revision, 1);

    let model = store.read_model().expect("read model");
    assert_eq!(model.revision, state.revision);
    assert_eq!(model.findings.len(), 1);
    assert!(model.findings[0].decision.is_none());
    assert_eq!(model.runs.len(), 1);

    #[cfg(unix)]
    assert_eq!(
        pa_core::platform::perms::file_mode(&store.state_path()),
        Some(0o600)
    );
}

#[test]
fn corrupt_state_fails_closed_without_being_overwritten() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let path = store.state_path();
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(&path, b"{not json").expect("seed corrupt state");

    assert!(matches!(store.load(), Err(ReviewStoreError::Corrupt(_))));
    let begin_result = store.begin_run(BeginReviewRun {
        trigger: ReviewTrigger::Manual,
        retry_of_run_id: None,
        settings: None,
        generation: 1,
        source_seq: 1,
        source_turn_id: None,
        provider: None,
        model: None,
        now_ms: 1,
    });
    assert!(matches!(begin_result, Err(ReviewStoreError::Corrupt(_))));
    assert_eq!(
        std::fs::read(&path).expect("read back"),
        b"{not json".to_vec()
    );
}

#[test]
fn unknown_schema_version_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let path = store.state_path();
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(
        &path,
        br#"{"schemaVersion":2,"revision":0,"generation":0,"sourceSeq":0,"sessionId":"sess-1","updatedAt":0}"#,
    )
    .expect("seed state");
    assert!(matches!(
        store.load(),
        Err(ReviewStoreError::UnsupportedVersion(2))
    ));
}

#[test]
fn foreign_session_state_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let path = store.state_path();
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    let mut other = ReviewState::empty("someone-else");
    other.revision = 1;
    std::fs::write(&path, serde_json::to_vec(&other).expect("json")).expect("seed state");
    assert!(matches!(
        store.load(),
        Err(ReviewStoreError::SessionMismatch { .. })
    ));
}

#[test]
fn stale_generation_rejects_the_run_and_applies_nothing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let run_id = begin(&store, 1_000);
    assert!(store.advance_generation(2, 8, 1_500).expect("advance"));

    let outcome = complete(
        &store,
        run_id,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        2_000,
    );
    assert!(outcome.stale);
    assert_eq!(outcome.status, ReviewRunStatus::Stale);
    assert!(!outcome.applied);

    let state = store.load().expect("load");
    assert!(state.findings.is_empty());
    assert_eq!(state.runs[0].status, ReviewRunStatus::Stale);
    assert_eq!(state.generation, 2);
    assert_eq!(state.source_seq, 8);
    assert!(state.active_run_id.is_none());
}

#[test]
fn user_decision_wins_over_a_concurrent_reviewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    complete(
        &store,
        first,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        2_000,
    );
    let second = begin(&store, 3_000);
    let finding_id = store.load().expect("load").findings[0].finding_id.clone();
    store
        .record_decision(ReviewDecisionInput {
            key: "a".to_string(),
            normalized: "a".to_string(),
            path: "src/a.rs".to_string(),
            kind: ReviewDecisionKind::NotIssue,
            note: Some("intentional".to_string()),
            finding_id: Some(finding_id),
            now_ms: 3_500,
        })
        .expect("decision");

    let outcome = complete(
        &store,
        second,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        4_000,
    );
    assert_eq!(outcome.changes.len(), 1);
    assert_eq!(outcome.changes[0].action, ReviewChangeAction::SkippedUser);

    let state = store.load().expect("load");
    assert_eq!(state.findings[0].status, ReviewFindingStatus::Closed);
    assert_eq!(state.decisions.len(), 1);
    let model = store.read_model().expect("read model");
    assert!(model.findings[0].decision.is_some());
}

#[test]
fn a_finding_touched_after_run_start_is_not_overwritten() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    complete(
        &store,
        first,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Concern)],
        2_000,
    );
    let second = begin(&store, 3_000);
    let finding_id = store.load().expect("load").findings[0].finding_id.clone();
    store
        .record_decision(ReviewDecisionInput {
            key: "a".to_string(),
            normalized: "a".to_string(),
            path: "src/a.rs".to_string(),
            kind: ReviewDecisionKind::Reopen,
            note: None,
            finding_id: Some(finding_id),
            now_ms: 3_500,
        })
        .expect("reopen");

    let outcome = store
        .complete_run(CompleteReviewRun {
            run_id: second,
            status: ReviewRunStatus::Findings,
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
            resolved_keys: vec!["a".to_string()],
            withdrawn_keys: Vec::new(),
            now_ms: 4_000,
        })
        .expect("complete");
    assert_eq!(outcome.changes[0].action, ReviewChangeAction::SkippedUser);
    let state = store.load().expect("load");
    assert_eq!(state.findings[0].status, ReviewFindingStatus::Open);
}

#[test]
fn delivery_expires_stales_and_delivers_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let run_id = begin(&store, 1_000);
    complete(
        &store,
        run_id,
        ReviewRunStatus::Findings,
        vec![
            candidate("a", "fp-a", ReviewSeverity::Concern),
            candidate("b", "fp-b", ReviewSeverity::Nit),
        ],
        2_000,
    );

    let delivered = store.mark_delivered(3_000, "fp-a").expect("deliver");
    assert_eq!(delivered, vec!["a".to_string()]);
    let state = store.load().expect("load");
    let a = state
        .findings
        .iter()
        .find(|finding| finding.key == "a")
        .expect("a");
    assert_eq!(a.delivery.status, ReviewDeliveryStatus::Delivered);
    assert_eq!(a.delivery.delivered_count, 1);
    let b = state
        .findings
        .iter()
        .find(|finding| finding.key == "b")
        .expect("b");
    assert_eq!(b.delivery.status, ReviewDeliveryStatus::Stale);

    let third = begin(&store, 4_000);
    complete(
        &store,
        third,
        ReviewRunStatus::Findings,
        vec![candidate("c", "fp-c", ReviewSeverity::Concern)],
        5_000,
    );
    let expired = store
        .expire_deliveries(5_000 + REVIEW_DELIVERY_TTL_MS + 1)
        .expect("expire");
    assert_eq!(expired, 1);
    let state = store.load().expect("load");
    let c = state
        .findings
        .iter()
        .find(|finding| finding.key == "c")
        .expect("c");
    assert_eq!(c.delivery.status, ReviewDeliveryStatus::Expired);
    assert_eq!(c.status, ReviewFindingStatus::Open);
}

#[test]
fn continuation_is_recorded_once_per_chain() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let run_id = begin(&store, 1_000);
    complete(
        &store,
        run_id.clone(),
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        2_000,
    );
    let finding_id = store.load().expect("load").findings[0].finding_id.clone();
    store
        .set_continuation(
            &finding_id,
            ReviewContinuationKind::Auto,
            Some(run_id),
            Some("turn-1".to_string()),
            3_000,
        )
        .expect("first continuation");
    let again = store.set_continuation(
        &finding_id,
        ReviewContinuationKind::Manual,
        None,
        None,
        3_500,
    );
    assert!(matches!(
        again,
        Err(ReviewStoreError::ContinuationAlreadySet(_))
    ));
    let state = store.load().expect("load");
    let continuation = state.findings[0]
        .continuation
        .as_ref()
        .expect("continuation");
    assert_eq!(continuation.kind, ReviewContinuationKind::Auto);
    assert_eq!(continuation.turn_id.as_deref(), Some("turn-1"));
}

#[test]
fn a_path_prefixed_duplicate_key_updates_the_open_chain() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    let mut first_candidate = candidate(
        "readme-adr-reference-mischaracterized",
        "fp-a",
        ReviewSeverity::Nit,
    );
    first_candidate.key = "readme.md#readme-adr-reference-mischaracterized".to_string();
    first_candidate.path = "README.md".to_string();
    complete(
        &store,
        first,
        ReviewRunStatus::Findings,
        vec![first_candidate],
        2_000,
    );

    let second = begin(&store, 3_000);
    let mut second_candidate = candidate(
        "readme-md-readme-adr-reference-mischaracterized",
        "fp-b",
        ReviewSeverity::Nit,
    );
    second_candidate.key = "readme.md#readme-md-readme-adr-reference-mischaracterized".to_string();
    second_candidate.path = "README.md".to_string();
    complete(
        &store,
        second,
        ReviewRunStatus::Findings,
        vec![second_candidate],
        4_000,
    );

    let state = store.load().expect("load");
    assert_eq!(state.findings.len(), 1);
    assert_eq!(
        state.findings[0].key,
        "readme.md#readme-adr-reference-mischaracterized"
    );
    assert_eq!(state.findings[0].repeat_count, 2);
    assert_eq!(state.findings[0].status, ReviewFindingStatus::Open);

    let third = begin(&store, 5_000);
    let outcome = store
        .complete_run(CompleteReviewRun {
            run_id: third,
            status: ReviewRunStatus::Findings,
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
            resolved_keys: vec![
                "readme.md#readme-md-readme-adr-reference-mischaracterized".to_string()
            ],
            withdrawn_keys: Vec::new(),
            now_ms: 6_000,
        })
        .expect("complete");
    assert_eq!(outcome.changes[0].action, ReviewChangeAction::Resolved);
    assert_eq!(
        outcome.changes[0].key,
        "readme.md#readme-adr-reference-mischaracterized"
    );
    let state = store.load().expect("load");
    assert_eq!(state.findings[0].status, ReviewFindingStatus::Resolved);
}

#[test]
fn a_new_occurrence_keeps_the_chain_and_its_continuation_budget() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    complete(
        &store,
        first,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        2_000,
    );
    let finding_id = store.load().expect("load").findings[0].finding_id.clone();
    store
        .set_continuation(
            &finding_id,
            ReviewContinuationKind::Manual,
            None,
            Some("turn-1".to_string()),
            2_500,
        )
        .expect("continuation");
    let before = store.load().expect("load").findings[0].clone();

    let second = begin(&store, 3_000);
    store
        .complete_run(CompleteReviewRun {
            run_id: second,
            status: ReviewRunStatus::Findings,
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
            resolved_keys: vec!["a".to_string()],
            withdrawn_keys: Vec::new(),
            now_ms: 4_000,
        })
        .expect("resolve");

    let third = begin(&store, 5_000);
    complete(
        &store,
        third,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a-again", ReviewSeverity::Blocker)],
        6_000,
    );
    let state = store.load().expect("load");
    let after = &state.findings[0];
    assert_eq!(after.chain_id, before.chain_id);
    assert_ne!(after.finding_id, before.finding_id);
    assert_eq!(after.occurrence, 2);
    assert_eq!(after.status, ReviewFindingStatus::Open);
    assert_eq!(after.continuation, before.continuation);
}

#[test]
fn reopen_resets_the_used_continuation_budget() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    complete(
        &store,
        first,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        2_000,
    );
    let finding_id = store.load().expect("load").findings[0].finding_id.clone();
    store
        .set_continuation(
            &finding_id,
            ReviewContinuationKind::Manual,
            None,
            Some("turn-1".to_string()),
            2_500,
        )
        .expect("continuation");

    store
        .record_decision(ReviewDecisionInput {
            key: "a".to_string(),
            normalized: "a".to_string(),
            path: "src/a.rs".to_string(),
            kind: ReviewDecisionKind::Reopen,
            note: None,
            finding_id: Some(finding_id),
            now_ms: 3_000,
        })
        .expect("reopen");

    let state = store.load().expect("load");
    let finding = &state.findings[0];
    assert_eq!(finding.status, ReviewFindingStatus::Open);
    assert!(finding.closure.is_none());
    assert!(finding.continuation.is_none());
    assert_eq!(finding.reopened_at, Some(3_000));
}

#[test]
fn a_legacy_reopen_clears_the_stale_continuation_on_open() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    complete(
        &store,
        first,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Nit)],
        2_000,
    );
    let finding_id = store.load().expect("load").findings[0].finding_id.clone();
    store
        .set_continuation(
            &finding_id,
            ReviewContinuationKind::Manual,
            None,
            Some("turn-1".to_string()),
            2_500,
        )
        .expect("continuation");
    store
        .update(|state| {
            state.findings[0].reopened_at = Some(3_000);
            state.decisions.push(ReviewDecision {
                key: "a".to_string(),
                normalized: "a".to_string(),
                path: "src/a.rs".to_string(),
                kind: ReviewDecisionKind::Reopen,
                severity: Some(ReviewSeverity::Nit),
                note: None,
                at: 3_000,
                finding_id: Some(finding_id),
                revoked_at: None,
            });
            Ok(())
        })
        .expect("decision");

    let mut state = store.load().expect("load");
    assert!(super::merge::reset_reopened_continuations(
        &mut state, 4_000
    ));
    assert!(state.findings[0].continuation.is_none());
    assert_eq!(state.findings[0].reopened_at, Some(3_000));
}

#[test]
fn a_rejected_write_keeps_the_previous_whole_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    complete(&store, first, ReviewRunStatus::Pass, Vec::new(), 2_000);
    let second = begin(&store, 3_000);
    let path = store.state_path();
    let before = std::fs::read(&path).expect("read before");
    let mut huge = candidate("huge", "fp-huge", ReviewSeverity::Concern);
    huge.details = "x".repeat(REVIEW_STATE_MAX_BYTES);
    let result = store.complete_run(CompleteReviewRun {
        run_id: second,
        status: ReviewRunStatus::Findings,
        summary: None,
        provider: None,
        model: None,
        failure_kind: None,
        failure_code: None,
        evidence_fingerprint: None,
        usage: Usage::default(),
        error: None,
        missing_evidence: Vec::new(),
        findings: vec![huge],
        resolved_keys: Vec::new(),
        withdrawn_keys: Vec::new(),
        now_ms: 4_000,
    });
    assert!(matches!(result, Err(ReviewStoreError::TooLarge { .. })));
    assert_eq!(std::fs::read(&path).expect("read after"), before);
    let state = store.load().expect("load");
    assert!(state.findings.is_empty());
    assert_eq!(state.runs[1].status, ReviewRunStatus::Running);
}

#[test]
fn interrupted_runs_apply_nothing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let run_id = begin(&store, 1_000);
    assert_eq!(store.interrupt_running_runs(2_000).expect("interrupt"), 1);
    let state = store.load().expect("load");
    assert_eq!(state.runs[0].status, ReviewRunStatus::Interrupted);
    assert!(state.active_run_id.is_none());
    assert!(state.findings.is_empty());
    let outcome = complete(
        &store,
        run_id,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        3_000,
    );
    assert_eq!(outcome.status, ReviewRunStatus::Interrupted);
    assert!(!outcome.applied);
    assert!(store.load().expect("load").findings.is_empty());
}

#[test]
fn failed_runs_can_be_deleted_without_touching_findings() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let findings_run = begin(&store, 1_000);
    complete(
        &store,
        findings_run,
        ReviewRunStatus::Findings,
        vec![candidate("a", "fp-a", ReviewSeverity::Blocker)],
        2_000,
    );
    let failed_run = begin(&store, 3_000);
    complete(
        &store,
        failed_run.clone(),
        ReviewRunStatus::Failed,
        Vec::new(),
        4_000,
    );
    let before = store.load().expect("load before");
    store
        .delete_run(&failed_run, 5_000)
        .expect("delete failed run");
    let after = store.load().expect("load after");
    assert_eq!(after.runs.len(), 1);
    assert_eq!(after.runs[0].status, ReviewRunStatus::Findings);
    assert_eq!(after.findings.len(), 1);
    assert!(after.revision > before.revision);
    assert!(matches!(
        store.delete_run("r_missing", 6_000),
        Err(ReviewStoreError::RunNotFound(_))
    ));
}

#[test]
fn running_and_verdict_runs_cannot_be_deleted() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let run_id = begin(&store, 1_000);
    assert!(matches!(
        store.delete_run(&run_id, 2_000),
        Err(ReviewStoreError::InvalidRunStatus(_))
    ));
    complete(
        &store,
        run_id.clone(),
        ReviewRunStatus::Pass,
        Vec::new(),
        3_000,
    );
    assert!(matches!(
        store.delete_run(&run_id, 4_000),
        Err(ReviewStoreError::InvalidRunStatus(_))
    ));
    assert_eq!(
        store.load().expect("load").runs[0].status,
        ReviewRunStatus::Pass
    );
}

#[test]
fn run_and_closed_finding_caps_are_enforced() {
    let mut state = ReviewState::empty("sess-1");
    state.revision = 1;
    for index in 0..55 {
        state.runs.push(terminal_run(index));
    }
    for index in 0..205 {
        state.findings.push(closed_finding(index));
    }
    enforce_caps(&mut state).expect("caps");
    assert_eq!(state.runs.len(), REVIEW_RUN_CAP);
    assert_eq!(
        state
            .findings
            .iter()
            .filter(|finding| finding.status == ReviewFindingStatus::Closed)
            .count(),
        REVIEW_CLOSED_FINDING_CAP
    );
}

#[test]
fn an_open_ledger_over_the_size_cap_fails_closed_and_keeps_active_decisions() {
    let mut state = ReviewState::empty("sess-1");
    state.revision = 1;
    let mut finding = closed_finding(0);
    finding.status = ReviewFindingStatus::Open;
    finding.details = "x".repeat(REVIEW_STATE_MAX_BYTES);
    state.findings.push(finding);
    state.decisions.push(ReviewDecision {
        key: "k0".to_string(),
        normalized: "k0".to_string(),
        path: "src/lib.rs".to_string(),
        kind: ReviewDecisionKind::WontFix,
        severity: Some(ReviewSeverity::Nit),
        note: None,
        at: 1,
        finding_id: Some("f_0".to_string()),
        revoked_at: None,
    });
    state.decisions.push(ReviewDecision {
        key: "k0".to_string(),
        normalized: "k0".to_string(),
        path: "src/lib.rs".to_string(),
        kind: ReviewDecisionKind::NotIssue,
        severity: None,
        note: None,
        at: 1,
        finding_id: Some("f_0".to_string()),
        revoked_at: Some(2),
    });
    let error = enforce_caps(&mut state).expect_err("too large");
    assert!(matches!(error, ReviewStoreError::TooLarge { .. }));
    assert!(state
        .decisions
        .iter()
        .any(|decision| decision.revoked_at.is_none()));
}

fn terminal_run(index: usize) -> ReviewRun {
    ReviewRun {
        run_id: format!("r_{index}"),
        trigger: ReviewTrigger::PostTurn,
        chain_id: Some(format!("c_{index}")),
        attempt_number: 1,
        retry_of_run_id: None,
        status: ReviewRunStatus::Pass,
        failure_kind: None,
        failure_code: None,
        generation: 0,
        source_seq: 0,
        source_turn_id: None,
        started_at: i64::try_from(index).expect("index"),
        finished_at: Some(i64::try_from(index).expect("index")),
        started_revision: 0,
        applied_revision: Some(0),
        summary: None,
        provider: None,
        model: None,
        settings: None,
        evidence_fingerprint: None,
        prompt_version: Some(REVIEW_PROMPT_VERSION),
        usage: Usage::default(),
        error: None,
        missing_evidence: Vec::new(),
        changes: Vec::new(),
    }
}

fn closed_finding(index: usize) -> ReviewFinding {
    let at = i64::try_from(index).expect("index");
    ReviewFinding {
        finding_id: format!("f_{index}"),
        chain_id: format!("c_{index}"),
        key: format!("k{index}"),
        normalized: format!("k{index}"),
        path: "src/lib.rs".to_string(),
        occurrence: 1,
        repeat_count: 1,
        status: ReviewFindingStatus::Closed,
        severity: ReviewSeverity::Nit,
        summary: format!("summary {index}"),
        details: String::new(),
        first_seen_at: at,
        last_seen_at: at,
        updated_at: at,
        updated_revision: 0,
        evidence_fingerprint: "fp".to_string(),
        evidence: Vec::new(),
        delivery: ReviewDelivery::default(),
        continuation: None,
        closure: None,
        reopened_at: None,
    }
}

#[test]
fn a_retry_appends_to_the_source_chain_and_keeps_its_settings() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    complete(
        &store,
        first.clone(),
        ReviewRunStatus::Failed,
        Vec::new(),
        2_000,
    );
    let settings = ReviewSettingsSnapshot {
        provider: Some("provider".to_string()),
        model: Some("model".to_string()),
        reasoning: Some("high".to_string()),
        timeout_seconds: 300,
        max_output_tokens: 8_192,
        format_retries: 2,
        output_language: Default::default(),
    };
    let second = store
        .begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Retry,
            retry_of_run_id: Some(first.clone()),
            settings: Some(settings.clone()),
            generation: 1,
            source_seq: 7,
            source_turn_id: None,
            provider: Some("provider".to_string()),
            model: Some("model".to_string()),
            now_ms: 3_000,
        })
        .expect("begin retry");
    let state = store.load().expect("load");
    let retry = state
        .runs
        .iter()
        .find(|run| run.run_id == second)
        .expect("retry run");
    assert_eq!(retry.chain_id.as_deref(), Some(first.as_str()));
    assert_eq!(retry.attempt_number, 2);
    assert_eq!(retry.retry_of_run_id.as_deref(), Some(first.as_str()));
    assert_eq!(retry.settings.as_ref(), Some(&settings));
    assert_eq!(retry.prompt_version, Some(REVIEW_PROMPT_VERSION));
}

#[test]
fn only_a_failed_attempt_can_be_retried() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let run_id = begin(&store, 1_000);
    complete(
        &store,
        run_id.clone(),
        ReviewRunStatus::Pass,
        Vec::new(),
        2_000,
    );
    assert!(matches!(
        store.begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Retry,
            retry_of_run_id: Some(run_id),
            settings: None,
            generation: 1,
            source_seq: 7,
            source_turn_id: None,
            provider: None,
            model: None,
            now_ms: 3_000,
        }),
        Err(ReviewStoreError::InvalidRunStatus(_))
    ));
}

#[test]
fn retry_sources_are_protected_from_deletion_until_the_retry_is_removed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let first = begin(&store, 1_000);
    complete(
        &store,
        first.clone(),
        ReviewRunStatus::Failed,
        Vec::new(),
        2_000,
    );
    let second = store
        .begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Retry,
            retry_of_run_id: Some(first.clone()),
            settings: None,
            generation: 1,
            source_seq: 7,
            source_turn_id: None,
            provider: None,
            model: None,
            now_ms: 3_000,
        })
        .expect("begin retry");
    assert!(matches!(
        store.delete_run(&first, 3_500),
        Err(ReviewStoreError::InvalidRunStatus(_))
    ));
    complete(
        &store,
        second.clone(),
        ReviewRunStatus::Failed,
        Vec::new(),
        4_000,
    );
    store.delete_run(&second, 4_500).expect("delete retry");
    store.delete_run(&first, 5_000).expect("delete source");
}

#[test]
fn terminal_statuses_fill_a_missing_failure_kind() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let run_id = begin(&store, 1_000);
    complete(
        &store,
        run_id,
        ReviewRunStatus::Unavailable,
        Vec::new(),
        2_000,
    );
    let state = store.load().expect("load");
    assert_eq!(
        state.runs[0].failure_kind,
        Some(ReviewFailureKind::ModelUnavailable)
    );
    assert_eq!(
        state.runs[0].failure_code.as_deref(),
        Some("model_unavailable")
    );
}

#[test]
fn a_generation_advance_marks_the_running_attempt_stale() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    begin(&store, 1_000);
    store.advance_generation(2, 8, 2_000).expect("advance");
    let state = store.load().expect("load");
    assert_eq!(state.runs[0].status, ReviewRunStatus::Stale);
    assert_eq!(state.runs[0].failure_kind, Some(ReviewFailureKind::Stale));
    assert_eq!(state.runs[0].failure_code.as_deref(), Some("stale"));
}

#[test]
fn a_legacy_run_without_attempt_fields_loads_as_the_first_attempt() {
    let run: ReviewRun = serde_json::from_value(serde_json::json!({
        "runId": "r_legacy",
        "trigger": "manual",
        "status": "failed",
        "generation": 1,
        "sourceSeq": 7,
        "startedAt": 1_000,
        "startedRevision": 1
    }))
    .expect("legacy run");
    assert_eq!(run.attempt_number, 1);
    assert!(run.chain_id.is_none());
    assert!(run.retry_of_run_id.is_none());
    assert!(run.failure_kind.is_none());
    assert!(run.failure_code.is_none());
    assert!(run.settings.is_none());
    assert!(run.evidence_fingerprint.is_none());
    assert!(run.prompt_version.is_none());
}

#[test]
fn retry_begin_rejects_moved_state_and_nonretryable_failure() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = test_store(&temp);
    let source = begin(&store, 1_000);
    store
        .complete_run(CompleteReviewRun {
            run_id: source.clone(),
            status: ReviewRunStatus::Failed,
            summary: None,
            provider: None,
            model: None,
            failure_kind: Some(ReviewFailureKind::ModelUnavailable),
            failure_code: Some("model_unavailable".to_string()),
            evidence_fingerprint: Some("fp-a".to_string()),
            usage: Usage::default(),
            error: None,
            missing_evidence: Vec::new(),
            findings: Vec::new(),
            resolved_keys: Vec::new(),
            withdrawn_keys: Vec::new(),
            now_ms: 2_000,
        })
        .expect("complete failure");
    assert!(matches!(
        store.begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Retry,
            retry_of_run_id: Some(source.clone()),
            settings: None,
            generation: 1,
            source_seq: 7,
            source_turn_id: None,
            provider: None,
            model: None,
            now_ms: 3_000,
        }),
        Err(ReviewStoreError::InvalidRunStatus(_))
    ));

    let retryable = begin(&store, 3_100);
    store
        .complete_run(CompleteReviewRun {
            run_id: retryable.clone(),
            status: ReviewRunStatus::Failed,
            summary: None,
            provider: None,
            model: None,
            failure_kind: Some(ReviewFailureKind::Timeout),
            failure_code: Some("review_timeout".to_string()),
            evidence_fingerprint: Some("fp-b".to_string()),
            usage: Usage::default(),
            error: None,
            missing_evidence: Vec::new(),
            findings: Vec::new(),
            resolved_keys: Vec::new(),
            withdrawn_keys: Vec::new(),
            now_ms: 3_200,
        })
        .expect("complete retryable failure");
    assert!(matches!(
        store.begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Retry,
            retry_of_run_id: Some(retryable.clone()),
            settings: None,
            generation: 2,
            source_seq: 7,
            source_turn_id: None,
            provider: None,
            model: None,
            now_ms: 3_300,
        }),
        Err(ReviewStoreError::InvalidRunStatus(_))
    ));
    assert!(matches!(
        store.begin_run(BeginReviewRun {
            trigger: ReviewTrigger::Retry,
            retry_of_run_id: Some(retryable),
            settings: None,
            generation: 1,
            source_seq: 8,
            source_turn_id: None,
            provider: None,
            model: None,
            now_ms: 3_400,
        }),
        Err(ReviewStoreError::InvalidRunStatus(_))
    ));
}
