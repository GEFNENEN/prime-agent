//! Native review settings (#52, #53): the connection-level reviewer model,
//! timeout, and default, plus the per-session tri-state enable override and
//! auto-continue opt-in.
//!
//! Connection settings live daemon-side at `<agent-dir>/review-settings.json`
//! and apply to every session on that connection; a session override lives
//! beside its review ledger at `<artifact>/reviews/settings.json`. Both are
//! owner-only atomic writes under a directory lock, and a corrupt or
//! out-of-range file fails closed: review becomes unavailable, never a silent
//! default that could run a reviewer the user did not choose.

use std::path::{Path, PathBuf};

use pa_core::platform::LockDir;
use pa_types::ai::thinking_levels::thinking_level_from_str;
use pa_types::ai::ModelThinkingLevel;
use pa_types::daemon::{DaemonReviewModel, ReviewOutputLanguage};
use serde::{Deserialize, Serialize};

use super::limits::{
    REVIEW_DEFAULT_FORMAT_RETRIES, REVIEW_DEFAULT_OUTPUT_TOKENS, REVIEW_DEFAULT_TIMEOUT_SECONDS,
    REVIEW_MAX_FORMAT_RETRIES, REVIEW_MAX_TIMEOUT_SECONDS, REVIEW_MIN_TIMEOUT_SECONDS,
};
use super::schema::{now_ms, REVIEWS_DIR_NAME};

/// The only connection-settings schema version this build reads.
pub const REVIEW_SETTINGS_SCHEMA_VERSION: u32 = 1;

/// The connection-level reviewer settings file under the agent dir.
pub const REVIEW_SETTINGS_FILE_NAME: &str = "review-settings.json";

fn default_max_output_tokens() -> u64 {
    REVIEW_DEFAULT_OUTPUT_TOKENS
}

fn default_format_retries() -> u64 {
    REVIEW_DEFAULT_FORMAT_RETRIES
}

/// The per-session override file inside the session's `reviews/` directory.
pub const REVIEW_SESSION_SETTINGS_FILE_NAME: &str = "settings.json";

const LOCK_STALE_MS: u64 = 10_000;
const LOCK_ATTEMPTS: u32 = 50;
const LOCK_INTERVAL_MS: u64 = 20;

/// The tri-state per-session enable override (#53).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReviewEnableOverride {
    /// Follow the connection's `defaultEnabled`.
    #[default]
    Inherit,
    /// Explicitly enable automatic review.
    On,
    /// Explicitly disable automatic review; manual Review remains available.
    Off,
}

impl ReviewEnableOverride {
    /// The effective switch: `inherit` reads the connection default.
    #[must_use]
    pub const fn resolve(self, default_enabled: bool) -> bool {
        match self {
            Self::Inherit => default_enabled,
            Self::On => true,
            Self::Off => false,
        }
    }
}

/// The connection's explicit reviewer model (#52).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewModelSetting {
    pub provider: String,
    pub id: String,
    #[serde(default)]
    pub reasoning: Option<ModelThinkingLevel>,
}

impl ReviewModelSetting {
    /// The wire projection shared with the client.
    #[must_use]
    pub fn to_wire(&self) -> DaemonReviewModel {
        DaemonReviewModel {
            provider: self.provider.clone(),
            id: self.id.clone(),
            reasoning: self.reasoning.map(|level| level.wire_name().to_string()),
        }
    }
}

/// One connection's reviewer settings (#52).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionReviewSettings {
    pub schema_version: u32,
    #[serde(default)]
    pub model: Option<ReviewModelSetting>,
    pub timeout_seconds: u64,
    /// 0 disables the explicit output cap; other values are sent unchanged.
    #[serde(default = "default_max_output_tokens")]
    pub max_output_tokens: u64,
    /// Automatic format-repair attempts after a malformed reply; 0 disables.
    #[serde(default = "default_format_retries")]
    pub format_retries: u64,
    /// Language for human-readable review prose; protocol tokens, keys, and
    /// evidence stay unchanged.
    #[serde(default)]
    pub output_language: ReviewOutputLanguage,
    /// Whether every completed agent turn starts one automatic last-turn
    /// review child. Off by default; manual Audit does not depend on it.
    pub default_enabled: bool,
    /// Whether that automatic review may verify a Fix turn's targets: delete
    /// a target it proves fixed, or reopen one that is still present. Off by
    /// default and inert while `default_enabled` is off.
    #[serde(default)]
    pub verify_fixes_enabled: bool,
    #[serde(default)]
    pub updated_at: i64,
}

impl Default for ConnectionReviewSettings {
    fn default() -> Self {
        Self {
            schema_version: REVIEW_SETTINGS_SCHEMA_VERSION,
            model: None,
            timeout_seconds: REVIEW_DEFAULT_TIMEOUT_SECONDS,
            max_output_tokens: REVIEW_DEFAULT_OUTPUT_TOKENS,
            format_retries: REVIEW_DEFAULT_FORMAT_RETRIES,
            output_language: ReviewOutputLanguage::Auto,
            default_enabled: false,
            verify_fixes_enabled: false,
            updated_at: 0,
        }
    }
}

impl ConnectionReviewSettings {
    /// The client/session projection. `configured` is false when no explicit
    /// reviewer model is selected: review is then unavailable, never a
    /// follow-primary run.
    #[must_use]
    pub fn view(&self) -> ReviewSettingsView {
        ReviewSettingsView {
            model: self.model.as_ref().map(ReviewModelSetting::to_wire),
            timeout_seconds: self.timeout_seconds,
            max_output_tokens: self.max_output_tokens,
            format_retries: self.format_retries,
            output_language: self.output_language,
            default_enabled: self.default_enabled,
            verify_fixes_enabled: self.verify_fixes_enabled,
            configured: self.model.is_some(),
            updated_at: self.updated_at,
        }
    }
}

/// The review-settings projection both the client and `review_get_state` read.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewSettingsView {
    pub model: Option<DaemonReviewModel>,
    pub timeout_seconds: u64,
    pub max_output_tokens: u64,
    pub format_retries: u64,
    pub output_language: ReviewOutputLanguage,
    pub default_enabled: bool,
    /// Whether automatic review may verify a Fix turn's target findings.
    pub verify_fixes_enabled: bool,
    pub configured: bool,
    pub updated_at: i64,
}

/// One settings update: `None` keeps the stored value, `Some(None)` clears the
/// model, `Some(Some(model))` replaces it.
#[derive(Debug, Clone, Default)]
pub struct ReviewSettingsUpdate {
    #[allow(clippy::option_option)] // absent keeps, null clears, an object replaces
    pub model: Option<Option<ReviewModelSetting>>,
    pub timeout_seconds: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub format_retries: Option<u64>,
    pub output_language: Option<ReviewOutputLanguage>,
    pub default_enabled: Option<bool>,
    pub verify_fixes_enabled: Option<bool>,
}

/// One session's review overrides (#53).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionReviewSettings {
    pub schema_version: u32,
    /// Automatic review override; manual Review is always available when the
    /// reviewer is configured.
    pub enabled: ReviewEnableOverride,
    pub auto_continue: bool,
    #[serde(default)]
    pub updated_at: i64,
}

impl Default for SessionReviewSettings {
    fn default() -> Self {
        Self {
            schema_version: REVIEW_SETTINGS_SCHEMA_VERSION,
            enabled: ReviewEnableOverride::Inherit,
            auto_continue: false,
            updated_at: 0,
        }
    }
}

/// The connection-settings path (`<agent-dir>/review-settings.json`).
#[must_use]
pub fn connection_settings_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join(REVIEW_SETTINGS_FILE_NAME)
}

/// The session-override path (`<artifact>/reviews/settings.json`).
#[must_use]
pub fn session_settings_path(artifact_dir: &Path) -> PathBuf {
    artifact_dir
        .join(REVIEWS_DIR_NAME)
        .join(REVIEW_SESSION_SETTINGS_FILE_NAME)
}

/// Read the connection settings; a missing file is the all-default settings.
///
/// # Errors
///
/// Returns a human-readable reason when the file cannot be read or fails the
/// schema, timeout-range, or model-shape checks.
pub fn read_connection_settings(agent_dir: &Path) -> Result<ConnectionReviewSettings, String> {
    let path = connection_settings_path(agent_dir);
    let Some(bytes) = read_optional(&path)? else {
        return Ok(ConnectionReviewSettings::default());
    };
    let settings: ConnectionReviewSettings = serde_json::from_slice(&bytes)
        .map_err(|error| format!("review settings {} are invalid: {error}", path.display()))?;
    if settings.schema_version != REVIEW_SETTINGS_SCHEMA_VERSION {
        return Err(format!(
            "review settings {} use unsupported schema version {}",
            path.display(),
            settings.schema_version
        ));
    }
    validate_timeout(settings.timeout_seconds)?;
    validate_format_retries(settings.format_retries)?;
    if let Some(model) = &settings.model {
        validate_model(model)?;
    }
    Ok(settings)
}

/// Read one session's overrides; a missing file is the defaults
/// (`inherit` + auto-continue off).
///
/// # Errors
///
/// Returns a human-readable reason when the file cannot be read or fails the
/// schema check.
pub fn read_session_settings(artifact_dir: &Path) -> Result<SessionReviewSettings, String> {
    let path = session_settings_path(artifact_dir);
    let Some(bytes) = read_optional(&path)? else {
        return Ok(SessionReviewSettings::default());
    };
    let settings: SessionReviewSettings = serde_json::from_slice(&bytes)
        .map_err(|error| format!("review settings {} are invalid: {error}", path.display()))?;
    if settings.schema_version != REVIEW_SETTINGS_SCHEMA_VERSION {
        return Err(format!(
            "review settings {} use unsupported schema version {}",
            path.display(),
            settings.schema_version
        ));
    }
    Ok(settings)
}

/// Apply one connection-settings update under the settings lock.
///
/// # Errors
///
/// Returns a human-readable reason when the file cannot be read, the update is
/// invalid, or the atomic write fails.
pub fn update_connection_settings(
    agent_dir: &Path,
    update: ReviewSettingsUpdate,
) -> Result<ConnectionReviewSettings, String> {
    let path = connection_settings_path(agent_dir);
    let _lock = lock_settings(&path)?;
    let mut settings = read_connection_settings(agent_dir)?;
    if let Some(model) = update.model {
        settings.model = model.map(|model| validate_model(&model)).transpose()?;
    }
    if let Some(timeout) = update.timeout_seconds {
        settings.timeout_seconds = validate_timeout(timeout)?;
    }
    if let Some(max_output_tokens) = update.max_output_tokens {
        settings.max_output_tokens = max_output_tokens;
    }
    if let Some(format_retries) = update.format_retries {
        settings.format_retries = validate_format_retries(format_retries)?;
    }
    if let Some(output_language) = update.output_language {
        settings.output_language = output_language;
    }
    if let Some(default_enabled) = update.default_enabled {
        settings.default_enabled = default_enabled;
    }
    if let Some(verify_fixes_enabled) = update.verify_fixes_enabled {
        settings.verify_fixes_enabled = verify_fixes_enabled;
    }
    settings.schema_version = REVIEW_SETTINGS_SCHEMA_VERSION;
    settings.updated_at = now_ms();
    write_settings(&path, &settings)?;
    Ok(settings)
}

/// Apply one session-override update under the settings lock. Absent fields
/// keep their stored value.
///
/// # Errors
///
/// Returns a human-readable reason when the file cannot be read or the atomic
/// write fails.
pub fn update_session_settings(
    artifact_dir: &Path,
    enabled: Option<ReviewEnableOverride>,
    auto_continue: Option<bool>,
) -> Result<SessionReviewSettings, String> {
    let path = session_settings_path(artifact_dir);
    let _lock = lock_settings(&path)?;
    let mut settings = read_session_settings(artifact_dir)?;
    if let Some(enabled) = enabled {
        settings.enabled = enabled;
    }
    if let Some(auto_continue) = auto_continue {
        settings.auto_continue = auto_continue;
    }
    settings.schema_version = REVIEW_SETTINGS_SCHEMA_VERSION;
    settings.updated_at = now_ms();
    write_settings(&path, &settings)?;
    Ok(settings)
}

/// Normalize and validate an explicit reviewer model: trimmed provider/id and
/// a known reasoning level.
///
/// # Errors
///
/// Returns a human-readable reason when the provider or model id is empty or
/// the reasoning level is unknown.
pub fn validate_model(model: &ReviewModelSetting) -> Result<ReviewModelSetting, String> {
    let provider = model.provider.trim();
    let id = model.id.trim();
    if provider.is_empty() || id.is_empty() {
        return Err("review.model requires a provider and a model id".to_string());
    }
    Ok(ReviewModelSetting {
        provider: provider.to_string(),
        id: id.to_string(),
        reasoning: model.reasoning,
    })
}

/// Parse the wire `{provider, id, reasoning?}` shape into a typed setting.
///
/// # Errors
///
/// Returns a human-readable reason when the shape or a value is invalid.
pub fn model_from_wire(value: &serde_json::Value) -> Result<ReviewModelSetting, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "review.model must be an object or null".to_string())?;
    let provider = object
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let id = object
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let reasoning = match object.get("reasoning") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(level)) => Some(
            thinking_level_from_str(level)
                .ok_or_else(|| format!("invalid review reasoning level \"{level}\""))?,
        ),
        Some(_) => return Err("review.model.reasoning must be a string or null".to_string()),
    };
    validate_model(&ReviewModelSetting {
        provider: provider.to_string(),
        id: id.to_string(),
        reasoning,
    })
}

/// The allowed timeout range check (#52: 60–900 seconds).
///
/// # Errors
///
/// Returns a human-readable reason when the value is outside the range.
pub fn validate_timeout(seconds: u64) -> Result<u64, String> {
    if !(REVIEW_MIN_TIMEOUT_SECONDS..=REVIEW_MAX_TIMEOUT_SECONDS).contains(&seconds) {
        return Err(format!(
            "review timeout must be between {REVIEW_MIN_TIMEOUT_SECONDS} and \
             {REVIEW_MAX_TIMEOUT_SECONDS} seconds"
        ));
    }
    Ok(seconds)
}

/// The allowed automatic format-repair range (0–5; 0 disables retries).
///
/// # Errors
///
/// Returns a human-readable reason when the value is outside the range.
pub fn validate_format_retries(retries: u64) -> Result<u64, String> {
    if retries > REVIEW_MAX_FORMAT_RETRIES {
        return Err(format!(
            "review format retries must be between 0 and {REVIEW_MAX_FORMAT_RETRIES}"
        ));
    }
    Ok(retries)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "review settings {} cannot be read: {error}",
            path.display()
        )),
    }
}

fn lock_settings(path: &Path) -> Result<LockDir, String> {
    if let Some(parent) = path.parent() {
        pa_core::platform::perms::create_dir_all_private(parent)
            .map_err(|error| format!("review settings directory cannot be created: {error}"))?;
    }
    LockDir::acquire_owned_retrying(
        path,
        std::time::Duration::from_millis(LOCK_STALE_MS),
        LOCK_ATTEMPTS,
        std::time::Duration::from_millis(LOCK_INTERVAL_MS),
    )
    .map_err(|error| format!("review settings lock is unavailable: {error}"))
}

fn write_settings<T: Serialize>(path: &Path, settings: &T) -> Result<(), String> {
    let mut content = serde_json::to_string_pretty(settings)
        .map_err(|error| format!("review settings cannot be serialized: {error}"))?;
    content.push('\n');
    super::store::atomic_write_private(path, &content).map_err(|error| {
        format!(
            "review settings {} cannot be written: {error}",
            path.display()
        )
    })
}
