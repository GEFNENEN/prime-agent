//! Bounded, read-only evidence for one native review run (#55).
//!
//! This module is the reviewer's only filesystem capability. The daemon
//! captures the git worktree itself, reads project docs, and mediates the
//! reviewer's explicit file requests under the session cwd: canonicalized,
//! symlink-escape checked, denylisted, size-limited, UTF-8 only, and capped.
//! Nothing here writes, executes, or opens a network connection.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use pa_core::autonomous::{GateCommandRunner, GitWorktreeSnapshot, ShellGateRunner};

use super::limits::{
    REVIEW_DOCS_CHAR_CAP, REVIEW_FILE_READ_CHAR_CAP, REVIEW_MAX_DOC_FILES, REVIEW_MAX_FILE_BYTES,
};

/// Path components that may not be read even when they live under the cwd.
const DENIED_COMPONENTS: [&str; 7] = [
    ".git", ".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker",
];

/// Exact file names that hold credentials or auth material.
const DENIED_FILE_NAMES: [&str; 18] = [
    "credentials",
    "credentials.json",
    "credentials.yml",
    "credentials.yaml",
    "credentials.toml",
    "secrets",
    "secrets.json",
    "secrets.yml",
    "secrets.yaml",
    "auth.json",
    "tokens.json",
    "token.json",
    "api_keys.json",
    "apikeys.json",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
];

/// Root project documents, read in precedence order, when present.
const ROOT_DOCS: [&str; 5] = [
    "AGENTS.md",
    "REVIEW.md",
    "GLOSSARY.md",
    "README.md",
    "CONTRIBUTING.md",
];

/// Documentation directories whose markdown files are optional context.
const DOC_DIRS: [&str; 2] = ["docs/adr", "docs/decisions"];

/// The truncation marker used inside a character budget.
const TRUNCATION_MARKER: &str = "\n...[truncated]";

/// The project docs and the names that were expected but absent.
pub(crate) struct DocsEvidence {
    pub text: String,
    pub missing: Vec<String>,
}

/// One successful mediated read.
pub(crate) struct FileRead {
    pub content: String,
    pub truncated: bool,
}

/// Why a mediated read returned no content.
#[derive(Debug)]
pub(crate) enum ReadRejection {
    /// The path does not name a readable regular text file.
    Missing(String),
    /// The path is inside the workspace but matches the review denylist.
    Denied(String),
    /// The request escaped the workspace; the run must become unavailable.
    Unavailable(String),
}

/// Truncate to at most `max` characters, marking a cut when there was one.
///
/// The marker is included in the budget. When `max` is too small for the
/// marker, the first `max` characters are returned unmarked so the result
/// never exceeds the cap.
pub(crate) fn truncate_chars(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_string(), false);
    }
    if max == 0 {
        return (String::new(), true);
    }
    let marker_chars = TRUNCATION_MARKER.chars().count();
    let keep = max.saturating_sub(marker_chars);
    if keep == 0 {
        return (text.chars().take(max).collect(), true);
    }
    let mut out: String = text.chars().take(keep).collect();
    out.push_str(TRUNCATION_MARKER);
    (out, true)
}

/// Keep the last `max` characters, marking a cut at the front.
///
/// Timeline evidence is tail-kept: the latest turn matters most, and the
/// marker is included in the budget.
pub(crate) fn truncate_chars_tail(text: &str, max: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max {
        return (text.to_string(), false);
    }
    if max == 0 {
        return (String::new(), true);
    }
    let marker_chars = TRUNCATION_MARKER.chars().count();
    let keep = max.saturating_sub(marker_chars);
    if keep == 0 {
        return (text.chars().skip(total - max).collect(), true);
    }
    let tail: String = text.chars().skip(total - keep).collect();
    let marker = TRUNCATION_MARKER;
    (format!("{marker}{tail}"), true)
}

/// The review denylist for one workspace-relative path.
///
/// Returns the human-readable reason when any component is a credential
/// directory or the file name is a credential/private-key/auth artifact.
pub(crate) fn denied_path_reason(relative: &Path) -> Option<String> {
    for component in relative.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let lower = name.to_string_lossy().to_ascii_lowercase();
        if DENIED_COMPONENTS.contains(&lower.as_str()) {
            return Some(format!("path component {lower:?} is denied"));
        }
        if is_denied_file_name(&lower) {
            return Some(format!("file {lower:?} is denied"));
        }
    }
    None
}

fn is_denied_file_name(lower: &str) -> bool {
    if DENIED_FILE_NAMES.contains(&lower) {
        return true;
    }
    if lower.starts_with(".env") {
        return true;
    }
    if lower.starts_with("id_rsa")
        || lower.starts_with("id_ed25519")
        || lower.starts_with("id_ecdsa")
        || lower.starts_with("id_dsa")
    {
        return true;
    }
    [
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".kdbx",
        ".ppk",
    ]
    .iter()
    .any(|suffix| lower.ends_with(*suffix))
}

/// Read one reviewer-requested file under `cwd`.
///
/// The requested path is resolved, canonicalized, and must stay inside the
/// canonicalized cwd. Symlink escapes and out-of-workspace paths are
/// capability violations ([`ReadRejection::Unavailable`]). Denylisted paths
/// and non-regular/binary/oversized/missing files are rejected without
/// content, so the run records missing evidence and continues.
///
/// # Errors
///
/// Returns [`ReadRejection`] when no content is returned.
pub(crate) fn read_workspace_file(
    cwd: &Path,
    requested: &str,
    line_start: Option<u32>,
    line_end: Option<u32>,
    max_chars: usize,
) -> Result<FileRead, ReadRejection> {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return Err(ReadRejection::Missing("empty path".to_string()));
    }
    let canonical_cwd = cwd
        .canonicalize()
        .map_err(|error| ReadRejection::Missing(format!("workspace is not readable: {error}")))?;
    let raw = Path::new(trimmed);
    if raw.is_absolute() && !raw.starts_with(cwd) && !raw.starts_with(&canonical_cwd) {
        return Err(ReadRejection::Unavailable(format!(
            "{trimmed}: path escapes the session workspace"
        )));
    }
    let target = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canonical_cwd.join(raw)
    };
    let canonical = target.canonicalize().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => ReadRejection::Missing(format!("{trimmed}: not found")),
        std::io::ErrorKind::PermissionDenied => {
            ReadRejection::Denied(format!("{trimmed}: permission denied"))
        }
        _ => ReadRejection::Missing(format!("{trimmed}: {error}")),
    })?;
    if !canonical.starts_with(&canonical_cwd) {
        return Err(ReadRejection::Unavailable(format!(
            "{trimmed}: path escapes the session workspace"
        )));
    }
    let relative = canonical
        .strip_prefix(&canonical_cwd)
        .unwrap_or(canonical.as_path());
    if let Some(reason) = denied_path_reason(relative) {
        return Err(ReadRejection::Denied(format!("{trimmed}: {reason}")));
    }
    let metadata = std::fs::metadata(&canonical)
        .map_err(|error| ReadRejection::Missing(format!("{trimmed}: {error}")))?;
    if !metadata.is_file() {
        return Err(ReadRejection::Missing(format!(
            "{trimmed}: not a regular file"
        )));
    }
    if metadata.len() > REVIEW_MAX_FILE_BYTES {
        let limit = REVIEW_MAX_FILE_BYTES;
        return Err(ReadRejection::Missing(format!(
            "{trimmed}: larger than the {limit} byte review limit"
        )));
    }
    let bytes = std::fs::read(&canonical)
        .map_err(|error| ReadRejection::Denied(format!("{trimmed}: {error}")))?;
    if bytes.iter().take(8_192).any(|byte| *byte == 0) {
        return Err(ReadRejection::Missing(format!("{trimmed}: binary file")));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| ReadRejection::Missing(format!("{trimmed}: not UTF-8 text")))?;
    let (content, truncated) = slice_lines(&text, line_start, line_end, max_chars)?;
    Ok(FileRead { content, truncated })
}

fn slice_lines(
    text: &str,
    line_start: Option<u32>,
    line_end: Option<u32>,
    max_chars: usize,
) -> Result<(String, bool), ReadRejection> {
    let numbered = match (line_start, line_end) {
        (None, None) => numbered_lines(text, 1, None),
        (start, end) => {
            let start = start.unwrap_or(1);
            if start == 0 {
                return Err(ReadRejection::Missing(
                    "line numbers start at 1".to_string(),
                ));
            }
            let end = end.unwrap_or(u32::MAX);
            if end < start {
                return Err(ReadRejection::Missing(
                    "lineEnd is before lineStart".to_string(),
                ));
            }
            let line_count = u32::try_from(text.lines().count()).unwrap_or(u32::MAX);
            if start > line_count {
                return Err(ReadRejection::Missing(
                    "lineStart is past the end of the file".to_string(),
                ));
            }
            let end = end.min(line_count);
            numbered_lines(
                text,
                usize::try_from(start).unwrap_or(usize::MAX),
                Some(usize::try_from(end).unwrap_or(usize::MAX)),
            )
        }
    };
    Ok(truncate_chars(&numbered, max_chars))
}

fn numbered_lines(text: &str, start: usize, end: Option<usize>) -> String {
    let mut out = String::new();
    for (offset, line) in text
        .lines()
        .enumerate()
        .skip(start.saturating_sub(1))
        .take(end.map_or(usize::MAX, |end| end.saturating_sub(start) + 1))
    {
        let number = start + offset;
        let _ = writeln!(out, "{number}: {line}");
    }
    out
}

/// Read the bounded project documentation pack.
pub(crate) fn read_project_docs(cwd: &Path) -> DocsEvidence {
    let mut text = String::new();
    let mut missing = Vec::new();
    for name in ROOT_DOCS {
        if text.chars().count() >= REVIEW_DOCS_CHAR_CAP {
            break;
        }
        let path = cwd.join(name);
        if !path.is_file() {
            if name == "AGENTS.md" {
                missing.push("AGENTS.md not found at the workspace root".to_string());
            }
            continue;
        }
        let remaining = REVIEW_DOCS_CHAR_CAP.saturating_sub(text.chars().count());
        match read_workspace_file(
            cwd,
            name,
            None,
            None,
            remaining.min(REVIEW_FILE_READ_CHAR_CAP),
        ) {
            Ok(read) => append_doc(&mut text, name, &read.content),
            Err(ReadRejection::Unavailable(reason) | ReadRejection::Denied(reason)) => {
                missing.push(format!("{name}: {reason}"));
            }
            Err(ReadRejection::Missing(reason)) => missing.push(reason),
        }
    }
    for dir in DOC_DIRS {
        if text.chars().count() >= REVIEW_DOCS_CHAR_CAP {
            break;
        }
        let dir_path = cwd.join(dir);
        let Ok(entries) = std::fs::read_dir(&dir_path) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("md"))
            })
            .collect();
        files.sort();
        for file in files.into_iter().take(REVIEW_MAX_DOC_FILES) {
            if text.chars().count() >= REVIEW_DOCS_CHAR_CAP {
                break;
            }
            let Some(relative) = file.strip_prefix(cwd).ok() else {
                continue;
            };
            let display = relative.to_string_lossy().replace('\\', "/");
            let remaining = REVIEW_DOCS_CHAR_CAP.saturating_sub(text.chars().count());
            match read_workspace_file(
                cwd,
                &display,
                None,
                None,
                remaining.min(REVIEW_FILE_READ_CHAR_CAP),
            ) {
                Ok(read) => append_doc(&mut text, &display, &read.content),
                Err(ReadRejection::Unavailable(reason) | ReadRejection::Denied(reason)) => {
                    missing.push(format!("{display}: {reason}"));
                }
                Err(ReadRejection::Missing(reason)) => missing.push(reason),
            }
        }
    }
    let (text, _) = truncate_chars(&text, REVIEW_DOCS_CHAR_CAP);
    DocsEvidence { text, missing }
}

fn append_doc(text: &mut String, name: &str, content: &str) {
    let _ = write!(text, "\n<file path={name:?}>\n{content}\n</file>");
}

/// Capture the hardened git worktree snapshot the autonomous gates use.
pub(crate) async fn workspace_snapshot(cwd: &Path) -> Option<GitWorktreeSnapshot> {
    let runner = ShellGateRunner::new(cwd.to_path_buf());
    runner.capture_snapshot().await
}

/// The stable workspace fingerprint for one snapshot.
///
/// A missing snapshot (not a git repository, no git, or a failed probe) has
/// its own stable fingerprint, so advice raised without a worktree can still
/// be compared later.
pub(crate) fn workspace_fingerprint(snapshot: Option<&GitWorktreeSnapshot>) -> String {
    let material = snapshot.map_or_else(
        || "native-review-fingerprint-v1\nsnapshot-unavailable".to_string(),
        |snapshot| {
            let status = &snapshot.status;
            let diff = &snapshot.diff;
            let untracked = &snapshot.untracked_hash;
            format!("native-review-fingerprint-v1\n{status}\n{diff}\n{untracked}")
        },
    );
    let digest = crate::paths::hash_key(&material, 64);
    format!("sha256:{digest}")
}

/// The current workspace fingerprint, for lifecycle delivery checks (#49).
#[must_use]
pub async fn current_workspace_fingerprint(cwd: &Path) -> String {
    workspace_fingerprint(workspace_snapshot(cwd).await.as_ref())
}
