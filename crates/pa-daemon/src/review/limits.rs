//! Native review execution limits (#55).
//!
//! The reviewer's cost controls: one bounded evidence pack per run, at most
//! six daemon-mediated file reads, a configurable output ceiling (default
//! 8,192 tokens), and a 60–900 second wall-clock budget with 30 seconds
//! reserved for the final structured result. These constants are the single
//! source of truth the engine, the prompt, and the client-facing settings use.

/// The hard cap on daemon-mediated read-only file requests in one run.
pub const REVIEW_MAX_FILE_READS: usize = 6;

/// The timeline evidence cap, in characters (tail-kept).
pub const REVIEW_TIMELINE_CHAR_CAP: usize = 40_000;

/// The workspace-diff evidence cap, in characters.
pub const REVIEW_DIFF_CHAR_CAP: usize = 24_000;

/// The project-docs evidence cap, in characters.
pub const REVIEW_DOCS_CHAR_CAP: usize = 16_000;

/// The per-file cap for one daemon-mediated read, in characters.
pub const REVIEW_FILE_READ_CHAR_CAP: usize = 16_000;

/// The whole evidence pack cap, in characters.
pub const REVIEW_TOTAL_INPUT_CHAR_CAP: usize = 120_000;

/// The default reviewer output budget, in tokens. The connection setting
/// overrides it; there is no daemon-enforced range.
pub const REVIEW_DEFAULT_OUTPUT_TOKENS: u64 = 8_192;

/// Automatic format-repair attempts after a malformed reviewer reply.
pub const REVIEW_DEFAULT_FORMAT_RETRIES: u64 = 1;

/// The largest accepted automatic format-repair count.
pub const REVIEW_MAX_FORMAT_RETRIES: u64 = 5;

/// The default review wall-clock budget, in seconds.
pub const REVIEW_DEFAULT_TIMEOUT_SECONDS: u64 = 120;

/// The shortest accepted review wall-clock budget, in seconds.
pub const REVIEW_MIN_TIMEOUT_SECONDS: u64 = 60;

/// The longest accepted review wall-clock budget, in seconds.
pub const REVIEW_MAX_TIMEOUT_SECONDS: u64 = 900;

/// Time reserved for the final structured result, in seconds.
pub const REVIEW_FINAL_RESERVE_SECONDS: u64 = 30;

/// The open-findings evidence cap, in characters.
pub const REVIEW_OPEN_FINDINGS_CHAR_CAP: usize = 8_000;

/// The git-status evidence cap, in characters.
pub const REVIEW_STATUS_CHAR_CAP: usize = 8_000;

/// The largest text file the reviewer may read, in bytes.
pub const REVIEW_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// The run-summary cap, in characters.
pub const REVIEW_MAX_SUMMARY_CHARS: usize = 2_000;

/// One finding's summary cap, in characters.
pub const REVIEW_MAX_FINDING_SUMMARY_CHARS: usize = 500;

/// One finding's details cap, in characters.
pub const REVIEW_MAX_FINDING_DETAILS_CHARS: usize = 4_000;

/// One evidence excerpt cap, in characters.
pub const REVIEW_MAX_EVIDENCE_EXCERPT_CHARS: usize = 2_000;

/// The maximum number of missing-evidence rows kept on one run.
pub const REVIEW_MAX_MISSING_EVIDENCE: usize = 10;

/// The maximum characters kept in one missing-evidence row.
pub const REVIEW_MAX_MISSING_EVIDENCE_CHARS: usize = 500;

/// The maximum number of markdown files read from each docs/ADR directory.
pub const REVIEW_MAX_DOC_FILES: usize = 8;
