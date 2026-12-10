//! Native review execution limits shared by the audit context, the child
//! runner, and the connection settings.
//!
//! These constants are the single source of truth for bounded evidence,
//! reviewer output, and the wall-clock budget.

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

/// The run-summary cap, in characters.
pub const REVIEW_MAX_SUMMARY_CHARS: usize = 2_000;

/// One finding's summary cap, in characters.
pub const REVIEW_MAX_FINDING_SUMMARY_CHARS: usize = 500;

/// One finding's details cap, in characters.
pub const REVIEW_MAX_FINDING_DETAILS_CHARS: usize = 4_000;

/// One evidence excerpt cap, in characters.
pub const REVIEW_MAX_EVIDENCE_EXCERPT_CHARS: usize = 2_000;
