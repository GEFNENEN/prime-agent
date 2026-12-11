//! The hidden review-child runner: one ephemeral subagent per review run.
//!
//! A review run needs repository access — shell, git, HTTP, MCP, skills —
//! without putting the review itself into the parent conversation. This
//! runner spawns an [`RlmSpawnKind::Review`] child through the normal
//! subagent host, waits for its final answer, and tears it down. The child
//! gets the same worker, tool surface, permissions, model allowlist, and
//! recursion depth as an ordinary subagent, but the parent record is
//! hidden: it never appears in the parent's transcript, subagent roster,
//! semantic edges, or spawn ledger.
//!
//! The runner is the prefactor every later review slice builds on. It does
//! not read or write the review ledger, and it does not apply findings.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use pa_core::session_engine::rlm_host::{RlmSpawnKind, RlmSpawnRequest, RlmSubagentHost};
use pa_types::daemon::ReviewOutputLanguage;

use super::limits::{REVIEW_DEFAULT_FORMAT_RETRIES, REVIEW_DEFAULT_TIMEOUT_SECONDS};
use crate::rlm_children::SupervisorChildSessions;

/// One review child's start request.
#[derive(Debug, Clone)]
pub struct ReviewChildRequest {
    /// The review prompt (instructions, output contract, and the rules the
    /// child must follow).
    pub prompt: String,
    /// Caller-supplied context (the changed files, diff, issue text, or a
    /// previous round's notes). Appended after the prompt and the
    /// output-language notice, separated by a blank line; empty context adds
    /// no transcript text.
    pub context: String,
    /// Model selector; the parent's model when absent.
    pub model: Option<String>,
    /// Thinking level; the parent's level when absent.
    pub thinking: Option<String>,
    /// Working directory; resolved like every other child spawn.
    pub cwd: Option<String>,
    /// The whole run's budget. On expiry the child and its tool process
    /// tree are killed.
    pub timeout: Duration,
    /// The explicit output cap in tokens. `None` (and `0`) keeps the
    /// model's own advertised budget.
    pub max_output_tokens: Option<u64>,
    /// Automatic format-repair attempts after a completed reply fails the
    /// proposal parser; `0` disables them.
    pub format_retries: u64,
    /// The language for human-readable review prose. Protocol tokens, keys,
    /// paths, and quoted evidence never follow it.
    pub output_language: ReviewOutputLanguage,
}

impl ReviewChildRequest {
    /// A request with the prompt and context and no overrides.
    #[must_use]
    pub fn new(prompt: impl Into<String>, context: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            context: context.into(),
            model: None,
            thinking: None,
            cwd: None,
            timeout: Duration::from_secs(REVIEW_DEFAULT_TIMEOUT_SECONDS),
            max_output_tokens: None,
            format_retries: REVIEW_DEFAULT_FORMAT_RETRIES,
            output_language: ReviewOutputLanguage::Auto,
        }
    }

    /// Replace the whole-run budget.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The task text the child receives: the prompt, the output-language
    /// notice, then the context.
    fn task(&self) -> String {
        let language = output_language_notice(self.output_language);
        let mut task = format!(
            "{}\n\n<review_output_language>\n{language}\n</review_output_language>",
            self.prompt.trim_end()
        );
        let context = self.context.trim();
        if !context.is_empty() {
            task.push_str("\n\n");
            task.push_str(context);
        }
        task
    }
}

/// The per-run human-language instruction. Protocol tokens, finding keys,
/// paths, code, and quoted evidence never follow this setting.
fn output_language_notice(language: ReviewOutputLanguage) -> String {
    let target = match language {
        ReviewOutputLanguage::Auto => {
            "the language of the most recent human user message in the \
             transcript window (not agent or tool text); if that message is mixed or unclear, \
             use English"
        }
        ReviewOutputLanguage::English => "English",
        ReviewOutputLanguage::SimplifiedChinese => "Simplified Chinese",
    };
    format!(
        "Write the human-readable values of the top-level summary, each finding's \
         summary and details, and missingEvidence in {target}. Keep JSON keys, \
         action/verdict/severity values, finding key slugs, paths, line numbers, \
         and quoted evidence unchanged; do not translate code or quoted text. \
         Keep finding keys stable ASCII kebab-case across languages."
    )
}

/// How one review child run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewChildStatus {
    /// The child finished its turn and produced an answer.
    Completed,
    /// The child ended with an error, or ended cleanly without an answer.
    Failed,
    /// The caller cancelled the run.
    Cancelled,
    /// The run's budget expired.
    TimedOut,
}

/// One review child's captured result.
#[derive(Debug, Clone)]
pub struct ReviewChildOutcome {
    pub status: ReviewChildStatus,
    /// The child's full final-assistant text (uncapped), when it produced
    /// one.
    pub answer: Option<String>,
    /// Why the run failed, was cancelled, or timed out.
    pub error: Option<String>,
    /// Wall-clock duration from spawn to termination.
    pub duration_ms: u64,
}

/// Runs hidden review children over the parent's supervisor-backed child
/// host.
#[derive(Clone)]
pub struct ReviewChildRunner {
    children: Arc<SupervisorChildSessions>,
}

impl ReviewChildRunner {
    /// Build a runner over one parent session's child sessions.
    #[must_use]
    pub fn new(children: Arc<SupervisorChildSessions>) -> Self {
        Self { children }
    }

    /// Spawn one review child, wait for its final answer, and retire it.
    ///
    /// Cancellation is cooperative: dropping a spawned `review` future
    /// leaves the child running, so the caller passes a token and the runner
    /// aborts and kills the child on it. A timeout does the same at the
    /// budget. The hidden child's worker is killed in both cases, which
    /// closes its kernel and the tool process tree with it.
    ///
    /// # Errors
    ///
    /// Returns an error when the child cannot be spawned or its state cannot
    /// be read. A review that fails, is cancelled, or times out is a
    /// [`ReviewChildOutcome`], not an error.
    pub async fn run(
        &self,
        request: ReviewChildRequest,
        cancel: CancellationToken,
    ) -> anyhow::Result<ReviewChildOutcome> {
        let started = Instant::now();
        if cancel.is_cancelled() {
            return Ok(outcome(
                ReviewChildStatus::Cancelled,
                None,
                Some("review child cancelled".to_string()),
                started,
            ));
        }
        let handle = self
            .children
            .spawn(RlmSpawnRequest {
                prompt: request.task(),
                name: None,
                model: request.model,
                thinking: request.thinking,
                kind: RlmSpawnKind::Review,
                cwd: request.cwd,
                spawned_by_request_id: None,
                factory: None,
                max_output_tokens: request.max_output_tokens,
            })
            .await?;
        let child_id = handle.rlm_child_id;
        if cancel.is_cancelled() {
            self.stop(&child_id).await;
            return Ok(outcome(
                ReviewChildStatus::Cancelled,
                None,
                Some("review child cancelled".to_string()),
                started,
            ));
        }

        // The budget covers the whole run, spawn admission included.
        let remaining = request.timeout.saturating_sub(started.elapsed());
        let timeout_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
        let budget_ms = request.timeout.as_millis();
        let collected = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = self.children.collect(vec![child_id.clone()], timeout_ms, true) => {
                Some(result)
            }
        };

        let Some(collected) = collected else {
            self.stop(&child_id).await;
            return Ok(outcome(
                ReviewChildStatus::Cancelled,
                None,
                Some("review child cancelled".to_string()),
                started,
            ));
        };
        let results = match collected {
            Ok(results) => results,
            Err(error) => {
                self.stop(&child_id).await;
                return Err(error.context("wait for the hidden review child"));
            }
        };
        let Some(result) = results.into_iter().next() else {
            self.stop(&child_id).await;
            anyhow::bail!("the hidden review child was not reported by collect");
        };
        if !result.settled {
            self.stop(&child_id).await;
            return Ok(outcome(
                ReviewChildStatus::TimedOut,
                None,
                Some(format!("review child timed out after {budget_ms} ms")),
                started,
            ));
        }

        let answer = self
            .children
            .full_child_answer(&child_id)
            .await
            .or(result.answer_text)
            .filter(|text| !text.trim().is_empty());
        let error = result.error.clone();
        let status = match result.status {
            "cancelled" => ReviewChildStatus::Cancelled,
            "error" => ReviewChildStatus::Failed,
            "done" if answer.is_some() => ReviewChildStatus::Completed,
            "done" => ReviewChildStatus::Failed,
            _ => ReviewChildStatus::Failed,
        };
        let error = match status {
            ReviewChildStatus::Completed => None,
            ReviewChildStatus::Failed if error.is_none() => {
                Some("the review child ended without a final answer".to_string())
            }
            ReviewChildStatus::Cancelled if error.is_none() => {
                Some("review child cancelled".to_string())
            }
            _ => error,
        };
        // Capture precedes retirement: the full answer may live only in the
        // live in-memory child.
        self.stop(&child_id).await;
        Ok(outcome(status, answer, error, started))
    }

    /// Cancel and kill one child, then retire its parent record. The kill
    /// closes the child worker (and its kernel, so its tool process tree
    /// dies with it). It is a plain stop, not the delete/tombstone lane:
    /// the hidden child has no spawn-ledger edge or durable session file.
    async fn stop(&self, child_id: &str) {
        let _ = self.children.cancel_child_run(child_id).await;
        if let Err(error) = self.children.kill_hidden_child(child_id).await {
            eprintln!("pa-daemon: hidden review child {child_id} was not retired: {error:#}");
        }
    }
}

fn outcome(
    status: ReviewChildStatus,
    answer: Option<String>,
    error: Option<String>,
    started: Instant,
) -> ReviewChildOutcome {
    ReviewChildOutcome {
        status,
        answer,
        error,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}
