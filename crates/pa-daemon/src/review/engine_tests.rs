//! Focused tests for the native review execution engine (#55).
//!
//! These cover the pure evidence/parse boundaries and the store-backed
//! unavailable-model path; no provider call or network is involved.

use std::path::Path;
use std::time::Duration;

use pa_core::autonomous::GitWorktreeSnapshot;

use super::engine::{ReviewEngine, ReviewEngineConfig, ReviewModelSelection, ReviewRunInput};
use super::evidence::{
    denied_path_reason, read_workspace_file, truncate_chars, truncate_chars_tail,
    workspace_fingerprint, ReadRejection,
};
use super::prompt::{
    final_candidates, normalize_finding_path, normalize_slug, parse_review_reply, FindingReply,
    ReplyRejection, ReviewReply,
};
use super::schema::{ReviewRunStatus, ReviewTrigger};
use super::store::ReviewStore;

#[test]
fn slug_is_ascii_and_stable() {
    assert_eq!(normalize_slug("Unchecked Error!"), "unchecked-error");
    assert_eq!(normalize_slug("  HTTP  500  "), "http-500");
    assert_eq!(normalize_slug("---"), "");
}

#[test]
fn finding_path_normalizes_and_rejects_escapes() {
    let cwd = Path::new("/workspace");
    assert_eq!(
        normalize_finding_path(cwd, "src/../src/main.rs").unwrap(),
        "src/main.rs"
    );
    assert!(normalize_finding_path(cwd, "../secret").is_err());
    assert!(normalize_finding_path(cwd, "src").is_ok());
}

#[test]
fn denylist_blocks_credentials_and_metadata() {
    assert!(denied_path_reason(Path::new(".env")).is_some());
    assert!(denied_path_reason(Path::new(".env.local")).is_some());
    assert!(denied_path_reason(Path::new(".git/config")).is_some());
    assert!(denied_path_reason(Path::new("certs/server.pem")).is_some());
    assert!(denied_path_reason(Path::new("id_ed25519")).is_some());
    assert!(denied_path_reason(Path::new("src/main.rs")).is_none());
    assert!(denied_path_reason(Path::new("tokenizer.rs")).is_none());
}

#[test]
fn truncation_counts_characters_not_bytes() {
    let (text, truncated) = truncate_chars("ééééé", 3);
    assert!(truncated);
    assert!(text.chars().count() <= 3);
}

#[test]
fn timeline_truncation_keeps_the_latest_characters() {
    let (text, truncated) = truncate_chars_tail("oldest-middle-latest", 12);
    assert!(truncated);
    assert!(text.chars().count() <= 12);
    assert!(text.ends_with("latest"));
}

#[test]
fn workspace_fingerprint_is_deterministic_and_content_sensitive() {
    let first = GitWorktreeSnapshot {
        status: " M src/main.rs".to_string(),
        diff: "+fn main() {}".to_string(),
        untracked_hash: "u1".to_string(),
    };
    let second = GitWorktreeSnapshot {
        status: " M src/main.rs".to_string(),
        diff: "+fn main() { todo!() }".to_string(),
        untracked_hash: "u1".to_string(),
    };
    let first_fingerprint = workspace_fingerprint(Some(&first));
    assert_eq!(first_fingerprint, workspace_fingerprint(Some(&first)));
    assert_ne!(first_fingerprint, workspace_fingerprint(Some(&second)));
    let missing_fingerprint = workspace_fingerprint(None);
    assert_eq!(missing_fingerprint, workspace_fingerprint(None));
}

#[test]
fn mediated_read_numbers_lines_and_rejects_secrets() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.rs"), "fn main() {}\n// second\n").unwrap();
    let read = read_workspace_file(dir.path(), "main.rs", None, None, 16_000).unwrap();
    assert!(read.content.contains("1: fn main() {}"));
    assert!(read.content.contains("2: // second"));
    assert!(!read.truncated);

    std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
    match read_workspace_file(dir.path(), ".env", None, None, 16_000) {
        Err(ReadRejection::Denied(_)) => {}
        _ => panic!("a denylisted path must be denied"),
    }
}

#[test]
fn mediated_read_rejects_paths_outside_the_workspace() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("secret.txt");
    std::fs::write(&file, "outside\n").unwrap();
    let requested = file.to_string_lossy().to_string();
    match read_workspace_file(workspace.path(), &requested, None, None, 16_000) {
        Err(ReadRejection::Unavailable(_)) => {}
        _ => panic!("an out-of-workspace path must be unavailable"),
    }
}

#[cfg(unix)]
#[test]
fn mediated_read_rejects_symlink_escape() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("secret.txt");
    std::fs::write(&file, "outside\n").unwrap();
    std::os::unix::fs::symlink(&file, workspace.path().join("link.txt")).unwrap();
    match read_workspace_file(workspace.path(), "link.txt", None, None, 16_000) {
        Err(ReadRejection::Unavailable(_)) => {}
        _ => panic!("a symlink escape must be unavailable"),
    }
}

#[test]
fn pass_cannot_carry_findings() {
    let raw = r#"{"action":"final","verdict":"pass","findings":[{"key":"x","severity":"nit","path":"src/main.rs","summary":"s"}]}"#;
    match parse_review_reply(raw) {
        Err(ReplyRejection::Failed(_)) => {}
        _ => panic!("a pass with findings must fail"),
    }
}

#[test]
fn forbidden_capability_is_unavailable() {
    let raw = r#"{"action":"bash","command":"ls"}"#;
    match parse_review_reply(raw) {
        Err(ReplyRejection::Unavailable(_)) => {}
        _ => panic!("a forbidden capability must be unavailable"),
    }
}

#[test]
fn read_request_parses() {
    let raw = r#"{"action":"read","requests":[{"path":"src/main.rs","lineStart":1,"lineEnd":2}]}"#;
    match parse_review_reply(raw) {
        Ok(ReviewReply::Read(requests)) => {
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].path, "src/main.rs");
            assert_eq!(requests[0].line_start, Some(1));
            assert_eq!(requests[0].line_end, Some(2));
        }
        _ => panic!("a read request must parse"),
    }
}

#[test]
fn candidate_key_is_path_scoped_and_uses_the_stable_slug() {
    let reply = FindingReply {
        key: "Unchecked Error!".to_string(),
        severity: "concern".to_string(),
        path: "src/A.rs".to_string(),
        line_start: Some(1),
        line_end: Some(2),
        summary: "an error is ignored".to_string(),
        details: String::new(),
        evidence: Vec::new(),
    };
    let candidates = final_candidates(&[reply], Path::new("/workspace"), "sha256:test").unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].key, "src/a.rs#unchecked-error");
    assert_eq!(candidates[0].normalized, "unchecked-error");
    assert_eq!(candidates[0].path, "src/A.rs");
    assert_eq!(candidates[0].evidence_fingerprint, "sha256:test");
}

#[test]
fn timeout_is_clamped_to_the_supported_range() {
    let mut config = ReviewEngineConfig {
        cwd: Path::new(".").to_path_buf(),
        agent_dir: Path::new(".").to_path_buf(),
        artifact_dir: Path::new(".").to_path_buf(),
        session_id: "s".to_string(),
        model: ReviewModelSelection {
            provider: "p".to_string(),
            model: "m".to_string(),
            reasoning: None,
        },
        retry_of_run_id: None,
        settings: Default::default(),
        timeout_seconds: 1,
        max_output_tokens: 8_192,
        format_retries: 1,
        output_language: Default::default(),
        cancel: None,
        run_started: None,
    };
    assert_eq!(config.timeout(), Duration::from_secs(60));
    config.timeout_seconds = 10_000;
    assert_eq!(config.timeout(), Duration::from_secs(900));
    config.timeout_seconds = 120;
    assert_eq!(config.timeout(), Duration::from_secs(120));
}

#[tokio::test]
async fn invalid_model_records_an_unavailable_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = ReviewEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir: dir.path().join("agent"),
        artifact_dir: dir.path().to_path_buf(),
        session_id: "s1".to_string(),
        model: ReviewModelSelection {
            provider: "missing".to_string(),
            model: "missing".to_string(),
            reasoning: None,
        },
        retry_of_run_id: None,
        settings: Default::default(),
        timeout_seconds: 120,
        max_output_tokens: 8_192,
        format_retries: 1,
        output_language: Default::default(),
        cancel: None,
        run_started: None,
    };
    let report = ReviewEngine::new(config)
        .run(ReviewRunInput {
            trigger: ReviewTrigger::Manual,
            generation: 0,
            source_seq: 0,
            source_turn_id: None,
            timeline: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(report.outcome.status, ReviewRunStatus::Unavailable);
    let state = ReviewStore::new(dir.path(), "s1").load().unwrap();
    assert_eq!(state.runs.len(), 1);
    assert_eq!(state.runs[0].status, ReviewRunStatus::Unavailable);
    assert!(state.findings.is_empty());
    assert!(state.active_run_id.is_none());
}
