//! The stateless native review execution engine (#55).
//!
//! One review is one daemon-side run: no hidden session, no child, no tools,
//! no shell, no writes, and no network from the reviewer. The engine
//! captures a bounded evidence pack, resolves one explicit reviewer model
//! from the connection catalog, performs at most six mediated text reads,
//! and returns one structured verdict. Every run and finding is written
//! through the versioned review state store (#54); a failure, timeout,
//! parse error, invalid model, or capability request is never a pass.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use pa_core::auth::AuthStorage;
use pa_core::models::{ModelRegistry, ResolvedRequestAuth};
use pa_core::session_engine::compaction_exec::add_assistant_usage;
use pa_types::ai::{
    AssistantContentBlock, AssistantMessage, Context, Message, Model, ModelThinkingLevel,
    StopReason, Usage, UserContent, UserMessage,
};
use pa_types::daemon::ReviewOutputLanguage;
use pa_types::session::AgentMessage;

use super::evidence::{
    read_project_docs, read_workspace_file, truncate_chars, workspace_fingerprint,
    workspace_snapshot, ReadRejection,
};
use super::limits::{
    REVIEW_FILE_READ_CHAR_CAP, REVIEW_FINAL_RESERVE_SECONDS, REVIEW_MAX_FILE_READS,
    REVIEW_MAX_FORMAT_RETRIES, REVIEW_MAX_MISSING_EVIDENCE, REVIEW_MAX_MISSING_EVIDENCE_CHARS,
    REVIEW_MAX_TIMEOUT_SECONDS, REVIEW_MIN_TIMEOUT_SECONDS, REVIEW_TOTAL_INPUT_CHAR_CAP,
};
use super::prompt::{
    build_initial_user_prompt, final_candidates, finalization_notice, format_repair_notice,
    parse_review_reply, render_diff, render_open_findings, render_read_results, render_status,
    render_timeline, FinalReply, PromptEvidence, ReadResultView, ReplyRejection, ReviewReply,
    ReviewVerdict, REVIEW_SYSTEM_PROMPT,
};
use super::schema::{
    now_ms, ReviewFailureKind, ReviewFinding, ReviewRunStatus, ReviewSettingsSnapshot,
    ReviewTrigger,
};
use super::store::{ReviewStore, ReviewStoreError};
use super::{BeginReviewRun, CompleteReviewRun, ReviewRunOutcome};

/// The one explicit reviewer model a connection selects (#52).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewModelSelection {
    pub provider: String,
    pub model: String,
    pub reasoning: Option<ModelThinkingLevel>,
}

/// Everything one review run needs from its caller.
#[derive(Debug, Clone)]
pub struct ReviewEngineConfig {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub artifact_dir: PathBuf,
    pub session_id: String,
    pub model: ReviewModelSelection,
    pub retry_of_run_id: Option<String>,
    pub settings: ReviewSettingsSnapshot,
    pub timeout_seconds: u64,
    pub max_output_tokens: u64,
    pub format_retries: u64,
    pub output_language: ReviewOutputLanguage,
    pub cancel: Option<CancellationToken>,
    /// Fires after the run row is written. The worker uses it to publish the
    /// active run's source turn because the lifecycle event is emitted before
    /// the run exists.
    pub run_started: Option<mpsc::UnboundedSender<()>>,
}

impl ReviewEngineConfig {
    /// The effective wall-clock budget, clamped to the 60–900 second range.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(
            self.timeout_seconds
                .clamp(REVIEW_MIN_TIMEOUT_SECONDS, REVIEW_MAX_TIMEOUT_SECONDS),
        )
    }
}

/// The turn evidence the caller supplies.
#[derive(Debug, Clone)]
pub struct ReviewRunInput {
    pub trigger: ReviewTrigger,
    pub generation: u64,
    pub source_seq: u64,
    /// The transcript turn this run reviews, when the worker knew it.
    pub source_turn_id: Option<String>,
    pub timeline: Vec<AgentMessage>,
}

/// One completed run as the caller sees it.
#[derive(Debug, Clone)]
pub struct ReviewRunReport {
    pub outcome: ReviewRunOutcome,
    pub usage: Usage,
    pub evidence_fingerprint: String,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub missing_evidence: Vec<String>,
}

/// The engine's typed failure. A review-level failure is recorded in the
/// state store and returned as a report; this error is only a store or task
/// failure that prevented that record from being written.
#[derive(Debug, thiserror::Error)]
pub enum ReviewEngineError {
    #[error("review state error: {0}")]
    Store(#[from] ReviewStoreError),
    #[error("review task failed: {0}")]
    Task(String),
}

/// The stateless review engine.
pub struct ReviewEngine {
    config: ReviewEngineConfig,
}

impl ReviewEngine {
    /// Build the engine for one session.
    #[must_use]
    pub fn new(config: ReviewEngineConfig) -> Self {
        Self { config }
    }

    /// Run one review and write its run plus findings through the state store.
    ///
    /// # Errors
    ///
    /// Returns [`ReviewEngineError`] when the state store cannot claim or
    /// write the run, or when a blocking task fails. Review-level failures
    /// (timeout, transport, parse, unavailable model, forbidden capability)
    /// are recorded as a failed/unavailable run, never as a pass.
    pub async fn run(&self, input: ReviewRunInput) -> Result<ReviewRunReport, ReviewEngineError> {
        let store = ReviewStore::new(
            self.config.artifact_dir.clone(),
            self.config.session_id.clone(),
        );
        let deadline = Instant::now() + self.config.timeout();
        let started_at = now_ms();
        let begin = BeginReviewRun {
            trigger: input.trigger,
            retry_of_run_id: self.config.retry_of_run_id.clone(),
            generation: input.generation,
            source_seq: input.source_seq,
            source_turn_id: input.source_turn_id.clone(),
            provider: Some(self.config.model.provider.clone()),
            model: Some(self.config.model.model.clone()),
            settings: Some(self.config.settings.clone()),
            now_ms: started_at,
        };
        let run_id = {
            let store = store.clone();
            tokio::task::spawn_blocking(move || store.begin_run(begin))
                .await
                .map_err(|error| ReviewEngineError::Task(error.to_string()))??
        };
        if let Some(started) = &self.config.run_started {
            let _ = started.send(());
        }
        let (provider, model, outcome) =
            match resolve_review_model(&self.config.agent_dir, &self.config.model).await {
                Ok(resolved) => {
                    let provider = resolved.provider().to_string();
                    let model = resolved.model_id().to_string();
                    let outcome = self.execute(&resolved, &store, &input, deadline).await;
                    (provider, model, outcome)
                }
                Err(reason) => (
                    self.config.model.provider.clone(),
                    self.config.model.model.clone(),
                    ExecutionOutcome::failure(
                        ReviewRunStatus::Unavailable,
                        reason,
                        Usage::default(),
                        Vec::new(),
                        String::new(),
                    ),
                ),
            };
        Self::finish(&store, run_id, outcome, provider, model).await
    }

    async fn execute(
        &self,
        resolved: &ResolvedReviewModel,
        store: &ReviewStore,
        input: &ReviewRunInput,
        deadline: Instant,
    ) -> ExecutionOutcome {
        if Instant::now() >= deadline {
            return ExecutionOutcome::failure(
                ReviewRunStatus::Failed,
                "review timed out before evidence collection".to_string(),
                Usage::default(),
                Vec::new(),
                String::new(),
            );
        }
        let open_findings = match load_open_findings(store).await {
            Ok(findings) => findings,
            Err(error) => {
                return ExecutionOutcome::failure(
                    ReviewRunStatus::Failed,
                    format!("review state could not be loaded: {error}"),
                    Usage::default(),
                    Vec::new(),
                    String::new(),
                );
            }
        };
        let snapshot = workspace_snapshot(&self.config.cwd).await;
        let fingerprint = workspace_fingerprint(snapshot.as_ref());
        let mut missing = Vec::new();
        if snapshot.is_none() {
            missing.push("git worktree snapshot unavailable".to_string());
        }
        let docs = {
            let cwd = self.config.cwd.clone();
            match tokio::task::spawn_blocking(move || read_project_docs(&cwd)).await {
                Ok(docs) => docs,
                Err(error) => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Failed,
                        format!("project docs task failed: {error}"),
                        Usage::default(),
                        missing,
                        fingerprint,
                    );
                }
            }
        };
        missing.extend(docs.missing);
        let prompt = build_initial_user_prompt(&PromptEvidence {
            trigger: input.trigger,
            generation: input.generation,
            source_seq: input.source_seq,
            fingerprint: fingerprint.clone(),
            docs: docs.text,
            open_findings: render_open_findings(&open_findings),
            timeline: render_timeline(&input.timeline),
            status: snapshot
                .as_ref()
                .map_or_else(String::new, |snapshot| render_status(&snapshot.status)),
            diff: snapshot
                .as_ref()
                .map_or_else(String::new, |snapshot| render_diff(&snapshot.diff)),
            output_language: self.config.output_language,
            missing: clean_missing(missing.clone()),
        });
        let mut input_chars = prompt.chars().count();
        let mut messages = vec![Message::User(UserMessage {
            content: UserContent::Text(prompt),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })];
        let mut usage = Usage::default();
        let mut read_count = 0usize;
        let mut finalizing = false;
        let mut format_repairs_left = self.config.format_retries.min(REVIEW_MAX_FORMAT_RETRIES);
        let mut format_repairs_used = 0u64;
        let reserve = Duration::from_secs(REVIEW_FINAL_RESERVE_SECONDS);
        loop {
            if is_cancelled(self.config.cancel.as_ref()) {
                return ExecutionOutcome::failure(
                    ReviewRunStatus::Cancelled,
                    "review was cancelled".to_string(),
                    usage,
                    missing,
                    fingerprint,
                );
            }
            if Instant::now() >= deadline {
                return ExecutionOutcome::failure(
                    ReviewRunStatus::Failed,
                    "review timed out before a final result".to_string(),
                    usage,
                    missing,
                    fingerprint,
                );
            }
            let context = Context {
                system_prompt: Some(REVIEW_SYSTEM_PROMPT.to_string()),
                messages: messages.clone(),
                tools: None,
            };
            // Inspection calls stop before the final-result reserve; once the
            // budget is exhausted the last call gets the full remaining time.
            let now = Instant::now();
            let call_deadline = if finalizing || now + reserve >= deadline {
                deadline
            } else {
                deadline.checked_sub(reserve).unwrap_or(deadline)
            };
            let reply = match call_model(
                resolved,
                &context,
                self.config.model.reasoning,
                &self.config.session_id,
                self.config.max_output_tokens,
                call_deadline,
                self.config.cancel.as_ref(),
            )
            .await
            {
                CallOutcome::Reply(reply) => {
                    add_assistant_usage(&mut usage, &reply.usage);
                    *reply
                }
                CallOutcome::TimedOut => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Failed,
                        "review model call timed out".to_string(),
                        usage,
                        missing,
                        fingerprint,
                    );
                }
                CallOutcome::Cancelled => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Cancelled,
                        "review was cancelled".to_string(),
                        usage,
                        missing,
                        fingerprint,
                    );
                }
                CallOutcome::Unavailable(reason) => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Unavailable,
                        reason,
                        usage,
                        missing,
                        fingerprint,
                    );
                }
                CallOutcome::Failed(reason) => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Failed,
                        reason,
                        usage,
                        missing,
                        fingerprint,
                    );
                }
            };
            if let Some(reason) = tool_call_attempt(&reply) {
                return ExecutionOutcome::failure(
                    ReviewRunStatus::Unavailable,
                    reason,
                    usage,
                    missing,
                    fingerprint,
                );
            }
            match reply.stop_reason {
                StopReason::Stop => {}
                StopReason::Length => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Failed,
                        "review model reached the output token limit before a complete result"
                            .to_string(),
                        usage,
                        missing,
                        fingerprint,
                    );
                }
                StopReason::ToolUse => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Unavailable,
                        "reviewer attempted a tool call".to_string(),
                        usage,
                        missing,
                        fingerprint,
                    );
                }
                StopReason::Aborted => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Cancelled,
                        "review model call was aborted".to_string(),
                        usage,
                        missing,
                        fingerprint,
                    );
                }
                StopReason::Error => {
                    let (status, reason) = provider_failure(&reply);
                    return ExecutionOutcome::failure(status, reason, usage, missing, fingerprint);
                }
            }
            let text = reply_text(&reply);
            let reply_chars = text.chars().count();
            if text.trim().is_empty() {
                return ExecutionOutcome::failure(
                    ReviewRunStatus::Failed,
                    "review model returned no text".to_string(),
                    usage,
                    missing,
                    fingerprint,
                );
            }
            match parse_review_reply(&text) {
                Ok(ReviewReply::Final(reply)) => {
                    return final_outcome(
                        reply,
                        &open_findings,
                        &self.config.cwd,
                        &fingerprint,
                        usage,
                        missing,
                    );
                }
                Ok(ReviewReply::Read(requests)) => {
                    let remaining_reads = REVIEW_MAX_FILE_READS.saturating_sub(read_count);
                    let remaining_chars = REVIEW_TOTAL_INPUT_CHAR_CAP.saturating_sub(input_chars);
                    let can_inspect = !finalizing
                        && remaining_reads > 0
                        && remaining_chars > 0
                        && Instant::now() + reserve < deadline;
                    if !can_inspect {
                        if finalizing {
                            missing.push(
                                "reviewer did not return a final result within the inspection budget"
                                    .to_string(),
                            );
                            return ExecutionOutcome {
                                status: ReviewRunStatus::Inconclusive,
                                failure_kind: None,
                                failure_code: None,
                                summary: Some(
                                    "reviewer requested more evidence after the inspection budget was exhausted"
                                        .to_string(),
                                ),
                                findings: Vec::new(),
                                resolved_keys: Vec::new(),
                                withdrawn_keys: Vec::new(),
                                missing_evidence: clean_missing(missing),
                                error: None,
                                usage,
                                evidence_fingerprint: fingerprint,
                            };
                        }
                        finalizing = true;
                        let notice = finalization_notice();
                        input_chars = input_chars
                            .saturating_add(reply_chars)
                            .saturating_add(notice.chars().count());
                        messages.push(Message::Assistant(reply));
                        messages.push(Message::User(UserMessage {
                            content: UserContent::Text(notice.to_string()),
                            timestamp: 0,
                            rest: serde_json::Map::default(),
                        }));
                        continue;
                    }
                    let requested = requests.len();
                    let batch: Vec<_> = requests.into_iter().take(remaining_reads).collect();
                    if requested > batch.len() {
                        let ignored = requested - batch.len();
                        missing.push(format!(
                            "review requested {requested} file reads; {ignored} exceeded the six-read budget"
                        ));
                    }
                    read_count += batch.len();
                    let mediated = mediate_reads(&self.config.cwd, &batch, remaining_chars).await;
                    let (views, read_missing) = match mediated {
                        Ok(mediated) => (mediated.views, mediated.missing),
                        Err(MediationFailure::Unavailable(reason)) => {
                            return ExecutionOutcome::failure(
                                ReviewRunStatus::Unavailable,
                                reason,
                                usage,
                                missing,
                                fingerprint,
                            );
                        }
                        Err(MediationFailure::Failed(reason)) => {
                            return ExecutionOutcome::failure(
                                ReviewRunStatus::Failed,
                                reason,
                                usage,
                                missing,
                                fingerprint,
                            );
                        }
                    };
                    missing.extend(read_missing);
                    messages.push(Message::Assistant(reply));
                    let rendered = render_read_results(&views);
                    let (rendered, truncated) = truncate_chars(&rendered, remaining_chars);
                    if truncated {
                        missing.push(
                            "read results were truncated to the review input cap".to_string(),
                        );
                    }
                    input_chars = input_chars
                        .saturating_add(reply_chars)
                        .saturating_add(rendered.chars().count());
                    messages.push(Message::User(UserMessage {
                        content: UserContent::Text(rendered),
                        timestamp: 0,
                        rest: serde_json::Map::default(),
                    }));
                }
                Err(ReplyRejection::Unavailable(reason)) => {
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Unavailable,
                        reason,
                        usage,
                        missing,
                        fingerprint,
                    );
                }
                Err(ReplyRejection::Failed(reason)) => {
                    if format_repairs_left > 0 {
                        format_repairs_left -= 1;
                        format_repairs_used += 1;
                        let notice = format_repair_notice(&reason);
                        input_chars = input_chars
                            .saturating_add(reply_chars)
                            .saturating_add(notice.chars().count());
                        messages.push(Message::Assistant(reply));
                        messages.push(Message::User(UserMessage {
                            content: UserContent::Text(notice),
                            timestamp: 0,
                            rest: serde_json::Map::default(),
                        }));
                        continue;
                    }
                    let suffix = if format_repairs_used > 0 {
                        format!(
                            " (after {format_repairs_used} format repair attempt{})",
                            if format_repairs_used == 1 { "" } else { "s" }
                        )
                    } else {
                        String::new()
                    };
                    return ExecutionOutcome::failure(
                        ReviewRunStatus::Failed,
                        format!("{reason}{suffix}"),
                        usage,
                        missing,
                        fingerprint,
                    );
                }
            }
        }
    }

    async fn finish(
        store: &ReviewStore,
        run_id: String,
        outcome: ExecutionOutcome,
        provider: String,
        model: String,
    ) -> Result<ReviewRunReport, ReviewEngineError> {
        let usage = outcome.usage;
        let status = outcome.status;
        let summary = outcome.summary.clone();
        let error = outcome.error.clone();
        let missing_evidence = outcome.missing_evidence.clone();
        let evidence_fingerprint = outcome.evidence_fingerprint.clone();
        let completion = CompleteReviewRun {
            run_id,
            status,
            summary: outcome.summary,
            provider: Some(provider),
            model: Some(model),
            failure_kind: outcome.failure_kind,
            failure_code: outcome.failure_code,
            evidence_fingerprint: (!evidence_fingerprint.is_empty())
                .then(|| evidence_fingerprint.clone()),
            usage,
            error: outcome.error,
            missing_evidence: outcome.missing_evidence,
            findings: outcome.findings,
            resolved_keys: outcome.resolved_keys,
            withdrawn_keys: outcome.withdrawn_keys,
            now_ms: now_ms(),
        };
        let write_fingerprint = !evidence_fingerprint.is_empty()
            && matches!(
                status,
                ReviewRunStatus::Pass | ReviewRunStatus::Findings | ReviewRunStatus::Inconclusive
            );
        let fingerprint_for_write = evidence_fingerprint.clone();
        let store = store.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let completed = store.complete_run(completion)?;
            if write_fingerprint
                && matches!(
                    completed.status,
                    ReviewRunStatus::Pass
                        | ReviewRunStatus::Findings
                        | ReviewRunStatus::Inconclusive
                )
            {
                store.set_workspace_fingerprint(&fingerprint_for_write, now_ms())?;
            }
            Ok::<_, ReviewStoreError>(completed)
        })
        .await
        .map_err(|error| ReviewEngineError::Task(error.to_string()))??;
        Ok(ReviewRunReport {
            outcome,
            usage,
            evidence_fingerprint,
            summary,
            error,
            missing_evidence,
        })
    }
}

/// One run's terminal result before the store merge applies it.
struct ExecutionOutcome {
    status: ReviewRunStatus,
    failure_kind: Option<ReviewFailureKind>,
    failure_code: Option<String>,
    summary: Option<String>,
    findings: Vec<super::ReviewFindingCandidate>,
    resolved_keys: Vec<String>,
    withdrawn_keys: Vec<String>,
    missing_evidence: Vec<String>,
    error: Option<String>,
    usage: Usage,
    evidence_fingerprint: String,
}

impl ExecutionOutcome {
    fn failure(
        status: ReviewRunStatus,
        error: String,
        usage: Usage,
        missing_evidence: Vec<String>,
        evidence_fingerprint: String,
    ) -> Self {
        let (failure_kind, failure_code) = classify_failure(status, &error);
        Self {
            status,
            failure_kind: Some(failure_kind),
            failure_code: Some(failure_code.to_string()),
            summary: None,
            findings: Vec::new(),
            resolved_keys: Vec::new(),
            withdrawn_keys: Vec::new(),
            missing_evidence: clean_missing(missing_evidence),
            error: Some(error),
            usage,
            evidence_fingerprint,
        }
    }
}

fn final_outcome(
    reply: FinalReply,
    open_findings: &[ReviewFinding],
    cwd: &Path,
    fingerprint: &str,
    usage: Usage,
    mut missing: Vec<String>,
) -> ExecutionOutcome {
    let candidates = match final_candidates(&reply.findings, cwd, fingerprint) {
        Ok(candidates) => candidates,
        Err(ReplyRejection::Unavailable(reason)) => {
            return ExecutionOutcome::failure(
                ReviewRunStatus::Unavailable,
                reason,
                usage,
                missing,
                fingerprint.to_string(),
            );
        }
        Err(ReplyRejection::Failed(reason)) => {
            return ExecutionOutcome::failure(
                ReviewRunStatus::Failed,
                reason,
                usage,
                missing,
                fingerprint.to_string(),
            );
        }
    };
    missing.extend(reply.missing_evidence);
    let open_keys: HashSet<&str> = open_findings
        .iter()
        .map(|finding| finding.key.as_str())
        .collect();
    let resolved_keys = keep_open_keys(reply.resolved, &open_keys, "resolved", &mut missing);
    let withdrawn_keys = keep_open_keys(reply.withdrawn, &open_keys, "withdrawn", &mut missing);
    let status = match reply.verdict {
        ReviewVerdict::Pass => ReviewRunStatus::Pass,
        ReviewVerdict::Findings => ReviewRunStatus::Findings,
        ReviewVerdict::Inconclusive => ReviewRunStatus::Inconclusive,
    };
    ExecutionOutcome {
        status,
        failure_kind: None,
        failure_code: None,
        summary: (!reply.summary.is_empty()).then_some(reply.summary),
        findings: candidates,
        resolved_keys,
        withdrawn_keys,
        missing_evidence: clean_missing(missing),
        error: None,
        usage,
        evidence_fingerprint: fingerprint.to_string(),
    }
}

fn keep_open_keys(
    keys: Vec<String>,
    open_keys: &HashSet<&str>,
    label: &str,
    missing: &mut Vec<String>,
) -> Vec<String> {
    let mut kept = Vec::new();
    for key in keys {
        if open_keys.contains(key.as_str()) {
            kept.push(key);
        } else {
            missing.push(format!("unknown open finding key in {label}: {key}"));
        }
    }
    kept
}

fn clean_missing(rows: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    rows.into_iter()
        .map(|row| truncate_chars(row.trim(), REVIEW_MAX_MISSING_EVIDENCE_CHARS).0)
        .filter(|row| !row.is_empty() && seen.insert(row.clone()))
        .take(REVIEW_MAX_MISSING_EVIDENCE)
        .collect()
}

async fn load_open_findings(store: &ReviewStore) -> Result<Vec<ReviewFinding>, String> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || store.load())
        .await
        .map_err(|error| format!("review state load task failed: {error}"))?
        .map(|state| state.open_findings().cloned().collect())
        .map_err(|error| error.to_string())
}

struct MediatedReads {
    views: Vec<ReadResultView>,
    missing: Vec<String>,
}

enum MediationFailure {
    Failed(String),
    Unavailable(String),
}

/// The per-read tag overhead reserved before reading content, so rendered
/// read results stay inside the evidence budget.
const READ_RESULT_OVERHEAD_CHARS: usize = 256;

async fn mediate_reads(
    cwd: &Path,
    requests: &[super::prompt::FileRequest],
    remaining_chars: usize,
) -> Result<MediatedReads, MediationFailure> {
    let mut views = Vec::new();
    let mut missing = Vec::new();
    let mut used = 0usize;
    for request in requests {
        let available = remaining_chars.saturating_sub(used);
        if available <= READ_RESULT_OVERHEAD_CHARS {
            let reason = "review input budget exhausted".to_string();
            let path = &request.path;
            missing.push(format!("{path}: {reason}"));
            views.push(ReadResultView {
                path: request.path.clone(),
                content: None,
                truncated: false,
                missing: Some(reason),
            });
            continue;
        }
        let max_chars = available
            .saturating_sub(READ_RESULT_OVERHEAD_CHARS)
            .min(REVIEW_FILE_READ_CHAR_CAP);
        let cwd = cwd.to_path_buf();
        let path = request.path.clone();
        let line_start = request.line_start;
        let line_end = request.line_end;
        let read = tokio::task::spawn_blocking(move || {
            read_workspace_file(&cwd, &path, line_start, line_end, max_chars)
        })
        .await;
        match read {
            Ok(Ok(read)) => {
                used = used.saturating_add(read.content.chars().count());
                views.push(ReadResultView {
                    path: request.path.clone(),
                    content: Some(read.content),
                    truncated: read.truncated,
                    missing: None,
                });
            }
            Ok(Err(ReadRejection::Missing(reason) | ReadRejection::Denied(reason))) => {
                missing.push(reason.clone());
                views.push(ReadResultView {
                    path: request.path.clone(),
                    content: None,
                    truncated: false,
                    missing: Some(reason),
                });
            }
            Ok(Err(ReadRejection::Unavailable(reason))) => {
                return Err(MediationFailure::Unavailable(reason));
            }
            Err(error) => {
                return Err(MediationFailure::Failed(format!(
                    "review file read task failed: {error}"
                )));
            }
        }
    }
    Ok(MediatedReads { views, missing })
}

enum CallOutcome {
    Reply(Box<AssistantMessage>),
    TimedOut,
    Cancelled,
    Unavailable(String),
    Failed(String),
}

enum AuthFailure {
    TimedOut,
    Unavailable(String),
    Failed(String),
}

struct ResolvedReviewModel {
    model: Model,
    registry: Arc<Mutex<ModelRegistry>>,
}

impl ResolvedReviewModel {
    fn provider(&self) -> &str {
        &self.model.provider
    }

    fn model_id(&self) -> &str {
        &self.model.id
    }

    async fn request_auth(&self, deadline: Instant) -> Result<ResolvedRequestAuth, AuthFailure> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(AuthFailure::TimedOut);
        }
        let registry = Arc::clone(&self.registry);
        let model = self.model.clone();
        let joined = tokio::task::spawn_blocking(move || {
            let mut registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
            registry.auth.reload();
            registry.get_api_key_and_headers(&model, None)
        });
        match tokio::time::timeout(remaining, joined).await {
            Err(_) => Err(AuthFailure::TimedOut),
            Ok(Err(error)) => Err(AuthFailure::Failed(format!(
                "review auth resolution failed: {error}"
            ))),
            Ok(Ok(auth)) if !auth.ok => {
                Err(AuthFailure::Unavailable(auth.error.unwrap_or_else(|| {
                    "review model is not authenticated".to_string()
                })))
            }
            Ok(Ok(auth)) => Ok(auth),
        }
    }
}

async fn resolve_review_model(
    agent_dir: &Path,
    selection: &ReviewModelSelection,
) -> Result<ResolvedReviewModel, String> {
    let provider = selection.provider.trim().to_string();
    let model = selection.model.trim().to_string();
    if provider.is_empty() || model.is_empty() {
        return Err(
            "review model is not configured. Set the connection's review.model (provider/model) \
             and authenticate the provider."
                .to_string(),
        );
    }
    let agent_dir = agent_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        resolve_review_model_blocking(&agent_dir, &provider, &model)
    })
    .await
    .map_err(|error| format!("review model resolution task failed: {error}"))?
}

fn resolve_review_model_blocking(
    agent_dir: &Path,
    provider: &str,
    model_id: &str,
) -> Result<ResolvedReviewModel, String> {
    let auth = AuthStorage::create(agent_dir);
    let mut registry = ModelRegistry::create(auth, agent_dir.join("models.json"));
    let model = registry
        .get_available()
        .into_iter()
        .find(|model| model.provider == provider && model.id == model_id)
        .cloned();
    let Some(model) = model else {
        return Err(format!(
            "review.model \"{provider}/{model_id}\" could not be resolved to an available, \
             authenticated model. Set review.model in settings or authenticate the provider."
        ));
    };
    let resolved = registry.get_api_key_and_headers(&model, None);
    if !resolved.ok {
        return Err(resolved.error.unwrap_or_else(|| {
            format!(
                "review.model \"{provider}/{model_id}\" is not authenticated. Authenticate the \
                 provider or choose another configured model."
            )
        }));
    }
    Ok(ResolvedReviewModel {
        model,
        registry: Arc::new(Mutex::new(registry)),
    })
}

async fn call_model(
    model: &ResolvedReviewModel,
    context: &Context,
    reasoning: Option<ModelThinkingLevel>,
    session_id: &str,
    max_output_tokens: u64,
    deadline: Instant,
    cancel: Option<&CancellationToken>,
) -> CallOutcome {
    if is_cancelled(cancel) {
        return CallOutcome::Cancelled;
    }
    let auth = match model.request_auth(deadline).await {
        Ok(auth) => auth,
        Err(AuthFailure::TimedOut) => return CallOutcome::TimedOut,
        Err(AuthFailure::Unavailable(reason)) => return CallOutcome::Unavailable(reason),
        Err(AuthFailure::Failed(reason)) => return CallOutcome::Failed(reason),
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return CallOutcome::TimedOut;
    }
    let timeout_ms = u64::try_from(remaining.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let call_cancel = CancellationToken::new();
    let cancel_guard = CancelOnDrop(call_cancel.clone());
    let request_model = auth.request_model.unwrap_or_else(|| model.model.clone());
    // Zero means no explicit ceiling: let the provider/model default apply.
    let max_tokens = (max_output_tokens > 0).then_some(max_output_tokens);
    let mut options = pa_ai::types::SimpleStreamOptions::from_base(pa_ai::types::StreamOptions {
        max_tokens,
        timeout_ms: Some(timeout_ms),
        signal: Some(call_cancel.clone()),
        api_key: auth.api_key,
        headers: auth.headers.map(|headers| headers.into_iter().collect()),
        // A review is a one-off prompt in the session's conversation: it keeps the
        // conversation id (cache key and opencode routing) but never takes or replaces
        // the session's Codex WebSocket and its continuation.
        session_id: Some(session_id.to_string()),
        transport: Some(pa_ai::types::Transport::Sse),
        ..Default::default()
    });
    options.reasoning = reasoning;
    let call = pa_ai::complete_simple(&request_model, context, Some(options));
    tokio::pin!(call);
    let outcome = tokio::select! {
        result = &mut call => match result {
            Ok(reply) => CallOutcome::Reply(Box::new(reply)),
            Err(error) => CallOutcome::Failed(format!("review model request failed: {error:#}")),
        },
        () = tokio::time::sleep(remaining) => {
            call_cancel.cancel();
            CallOutcome::TimedOut
        }
        () = wait_for_cancel(cancel) => {
            call_cancel.cancel();
            CallOutcome::Cancelled
        }
    };
    drop(cancel_guard);
    outcome
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn wait_for_cancel(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

fn is_cancelled(cancel: Option<&CancellationToken>) -> bool {
    cancel.is_some_and(CancellationToken::is_cancelled)
}

fn reply_text(reply: &AssistantMessage) -> String {
    reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContentBlock::Text(text) => Some(text.text.clone()),
            AssistantContentBlock::Thinking(_) | AssistantContentBlock::ToolCall(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_call_attempt(reply: &AssistantMessage) -> Option<String> {
    reply.content.iter().find_map(|block| match block {
        AssistantContentBlock::Text(_) | AssistantContentBlock::Thinking(_) => None,
        AssistantContentBlock::ToolCall(call) => {
            let name = &call.name;
            Some(format!(
                "reviewer attempted an unsupported tool call: {name}"
            ))
        }
    })
}

fn classify_failure(status: ReviewRunStatus, error: &str) -> (ReviewFailureKind, &'static str) {
    let lower = error.to_ascii_lowercase();
    match status {
        ReviewRunStatus::Failed => {
            if lower.contains("timed out") {
                (ReviewFailureKind::Timeout, "review_timeout")
            } else if lower.contains("output token limit") {
                (ReviewFailureKind::OutputLimit, "output_limit")
            } else if lower.contains("tool call") {
                (ReviewFailureKind::Capability, "forbidden_capability")
            } else if lower.contains("no text")
                || lower.contains("reviewer")
                || lower.contains("json")
                || lower.contains("reply")
                || lower.contains("finding")
                || lower.contains("path")
            {
                (ReviewFailureKind::Protocol, "invalid_reply")
            } else if lower.contains("state")
                || lower.contains("docs")
                || lower.contains("evidence")
                || lower.contains("read")
            {
                (ReviewFailureKind::Evidence, "evidence_unavailable")
            } else if lower.contains("auth")
                || lower.contains("permission")
                || lower.contains("credential")
                || lower.contains("api key")
            {
                (ReviewFailureKind::ModelUnavailable, "model_unavailable")
            } else {
                (ReviewFailureKind::ProviderTransient, "provider_error")
            }
        }
        ReviewRunStatus::Unavailable => {
            if lower.contains("tool")
                || lower.contains("unsupported")
                || lower.contains("capability")
            {
                (ReviewFailureKind::Capability, "forbidden_capability")
            } else {
                (ReviewFailureKind::ModelUnavailable, "model_unavailable")
            }
        }
        ReviewRunStatus::Stale => (ReviewFailureKind::Stale, "stale"),
        ReviewRunStatus::Cancelled => (ReviewFailureKind::Cancelled, "cancelled"),
        ReviewRunStatus::Interrupted => (ReviewFailureKind::Interrupted, "interrupted"),
        ReviewRunStatus::Pass
        | ReviewRunStatus::Findings
        | ReviewRunStatus::Inconclusive
        | ReviewRunStatus::Running => (ReviewFailureKind::Unknown, "internal"),
    }
}

fn provider_failure(reply: &AssistantMessage) -> (ReviewRunStatus, String) {
    let reason = reply
        .error_message
        .clone()
        .unwrap_or_else(|| "review model call failed".to_string());
    let status = if provider_failure_is_unavailable(reply) {
        ReviewRunStatus::Unavailable
    } else {
        ReviewRunStatus::Failed
    };
    (status, reason)
}

fn provider_failure_is_unavailable(reply: &AssistantMessage) -> bool {
    let Some(diagnostics) = reply.diagnostics.as_ref() else {
        return false;
    };
    for diagnostic in diagnostics {
        let Some(details) = diagnostic.details.as_ref() else {
            continue;
        };
        let kind = details.get("kind").and_then(serde_json::Value::as_str);
        if matches!(
            kind,
            Some("auth") | Some("permission") | Some("payment_required") | Some("rate_limit")
        ) {
            return true;
        }
    }
    false
}
