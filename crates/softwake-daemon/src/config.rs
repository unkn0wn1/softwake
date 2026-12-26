//! Persisted user configuration (`config.json`) for `softwaked`.
//!
//! Stored alongside the soul directory under the platform config directory:
//! - Linux / macOS: `$XDG_CONFIG_HOME/softwake/config.json` (or `~/.config/softwake/config.json`)
//! - Windows: `%APPDATA%\softwake\config.json`
//!
//! Writes are atomic (`<file>.tmp` -> `sync_all()` -> `rename()`). Missing or
//! partial JSON files upgrade cleanly via `#[serde(default)]` on every struct
//! and field.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use softwake_ipc::{
    BargeInSettings, McpServerSummary, ToolTierWire, ToolsSettings, WakePhrasesSettings,
};
use softwake_soul::resolve_config_dir;
use softwake_tools::{
    AllowedAppConfig, DEFAULT_JPEG_QUALITY, DEFAULT_MAX_DIMENSION, McpServerConfig, McpTransport,
    ToolTier,
};
use softwake_voice::{
    DEFAULT_MAX_TOOL_STEPS, DEFAULT_XAI_VISION_MODEL, MAX_TOOL_STEPS, MIN_TOOL_STEPS,
};
use softwake_wake::{
    DEFAULT_HIBERNATE_PHRASES, DEFAULT_SLEEP_PHRASES, DEFAULT_WAKE_PHRASES, DefaultPhrases,
    validate_phrase,
};

use crate::audio_loop::BargeInConfig;

/// Filename stored inside the Softwake config directory.
pub const CONFIG_FILE_NAME: &str = "config.json";

/// Current persisted schema version.
pub const USER_CONFIG_VERSION: u32 = 1;

/// Minimum allowed barge-in consecutive speech hold in milliseconds.
pub const MIN_BARGE_IN_HOLD_MS: u32 = 50;

/// Maximum allowed barge-in consecutive speech hold in milliseconds.
pub const MAX_BARGE_IN_HOLD_MS: u32 = 5000;

/// Minimum allowed manual AEC3 delay override in milliseconds.
pub const MIN_AEC_DELAY_MS: i32 = 0;

/// Maximum allowed manual AEC3 delay override in milliseconds.
pub const MAX_AEC_DELAY_MS: i32 = 600;

/// Minimum allowed Tier 2 confirmation timeout in seconds.
pub const MIN_CONFIRM_TIMEOUT_SECS: u64 = 5;

/// Maximum allowed Tier 2 confirmation timeout in seconds.
pub const MAX_CONFIRM_TIMEOUT_SECS: u64 = 120;

/// Default Tier 2 confirmation timeout in seconds.
pub const DEFAULT_CONFIRM_TIMEOUT_SECS: u64 = 20;

/// Top-level persisted user settings (`config.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserConfig {
    /// Schema version (currently `1`).
    pub version: u32,
    /// Playback barge-in gating and optional manual AEC3 delay settings.
    pub barge_in: PersistedBargeInConfig,
    /// Configured wake, sleep, and hibernate phrases.
    pub phrases: PersistedPhrasesConfig,
    /// Guarded tools, Orca bridge, allowlisted apps, MCP servers, and vision settings.
    #[serde(default)]
    pub tools: PersistedToolsConfig,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            version: USER_CONFIG_VERSION,
            barge_in: PersistedBargeInConfig::default(),
            phrases: PersistedPhrasesConfig::default(),
            tools: PersistedToolsConfig::default(),
        }
    }
}

/// Convert [`softwake_tools::ToolTier`] to wire [`ToolTierWire`].
#[must_use]
pub const fn tool_tier_to_wire(tier: ToolTier) -> ToolTierWire {
    match tier {
        ToolTier::ReadOnly => ToolTierWire::ReadOnly,
        ToolTier::ConfirmRequired => ToolTierWire::ConfirmRequired,
    }
}

/// Persisted built-in Orca CLI bridge configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedOrcaConfig {
    /// Whether built-in Orca bridge tools are enabled (default `true`).
    pub enabled: bool,
    /// Optional explicit path/name for the `orca` CLI binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    /// Optional saved Orca environment selector (`--environment`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
}

impl Default for PersistedOrcaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            binary: None,
            environment: None,
        }
    }
}

/// Persisted multimodal vision backend configuration for `capture_screen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedVisionConfig {
    /// Vision provider selection (`"auto"`, `"xai"`, or `"local"`, default `"auto"`).
    pub provider: String,
    /// xAI Vision model identifier (default `"grok-2-vision-latest"`).
    pub xai_model: String,
    /// Optional local OpenAI-compatible multimodal endpoint URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_endpoint: Option<String>,
    /// Optional local multimodal model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_model: Option<String>,
    /// Maximum screenshot width/height after aspect-preserving downscale (default `1280`).
    pub max_dimension: u32,
    /// Initial JPEG encode quality (`10..=100`, default `80`).
    pub jpeg_quality: u8,
}

impl Default for PersistedVisionConfig {
    fn default() -> Self {
        Self {
            provider: "auto".to_owned(),
            xai_model: DEFAULT_XAI_VISION_MODEL.to_owned(),
            local_endpoint: None,
            local_model: None,
            max_dimension: DEFAULT_MAX_DIMENSION,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
        }
    }
}

/// Persisted Phase 2 guarded tools configuration inside `config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedToolsConfig {
    /// Master switch enabling tool calling while `Awake` (default `true`).
    pub enabled: bool,
    /// Tier 2 confirmation timeout in seconds (`5..=120`, default `20`).
    pub confirm_timeout_secs: u64,
    /// Maximum multi-step tool loop iterations per local LLM turn (`1..=8`, default `4`).
    pub max_tool_steps: usize,
    /// Explicit privacy opt-in for single-frame `capture_screen` (default `false`).
    pub screen_capture_enabled: bool,
    /// Built-in Orca CLI bridge configuration.
    pub orca: PersistedOrcaConfig,
    /// Explicit allowlist of desktop applications for `launch_app`.
    #[serde(default)]
    pub allowed_apps: Vec<AllowedAppConfig>,
    /// Configured MCP servers (stdio and/or Streamable HTTP).
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Multimodal vision settings for `capture_screen`.
    pub vision: PersistedVisionConfig,
}

impl Default for PersistedToolsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            confirm_timeout_secs: DEFAULT_CONFIRM_TIMEOUT_SECS,
            max_tool_steps: DEFAULT_MAX_TOOL_STEPS,
            screen_capture_enabled: false,
            orca: PersistedOrcaConfig::default(),
            allowed_apps: Vec::new(),
            mcp_servers: Vec::new(),
            vision: PersistedVisionConfig::default(),
        }
    }
}

fn trim_nonempty_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

impl PersistedToolsConfig {
    /// Convert to secret-redacted wire [`ToolsSettings`].
    #[must_use]
    pub fn to_ipc(&self) -> ToolsSettings {
        let mcp_servers = self
            .mcp_servers
            .iter()
            .map(|srv| McpServerSummary {
                id: srv.id.clone(),
                enabled: srv.enabled,
                transport: match srv.transport {
                    McpTransport::Stdio { .. } => "stdio".to_owned(),
                    McpTransport::Http { .. } => "http".to_owned(),
                },
                default_tier: tool_tier_to_wire(srv.default_tier),
            })
            .collect();

        ToolsSettings {
            enabled: self.enabled,
            confirm_timeout_secs: self.confirm_timeout_secs,
            screen_capture_enabled: self.screen_capture_enabled,
            vision_provider: self.vision.provider.clone(),
            vision_xai_model: self.vision.xai_model.clone(),
            vision_local_endpoint: self.vision.local_endpoint.clone(),
            vision_local_model: self.vision.local_model.clone(),
            orca_enabled: self.orca.enabled,
            orca_environment: self.orca.environment.clone(),
            mcp_servers,
        }
    }

    /// Merge editable UI [`ToolsSettings`] fields onto a clone of `self` WITHOUT
    /// wiping `allowed_apps`, `orca.binary`, `max_tool_steps`, `vision.max_dimension`,
    /// `vision.jpeg_quality`, or MCP `command`/`args`/`env`/`url`/`headers`.
    #[must_use]
    pub fn merge_ipc(&self, incoming: &ToolsSettings) -> Self {
        let mut next = self.clone();
        next.enabled = incoming.enabled;
        next.confirm_timeout_secs = incoming.confirm_timeout_secs;
        next.screen_capture_enabled = incoming.screen_capture_enabled;

        next.vision.provider = incoming.vision_provider.trim().to_ascii_lowercase();
        let xai_model = incoming.vision_xai_model.trim();
        next.vision.xai_model = if xai_model.is_empty() {
            DEFAULT_XAI_VISION_MODEL.to_owned()
        } else {
            xai_model.to_owned()
        };
        next.vision.local_endpoint = trim_nonempty_opt(incoming.vision_local_endpoint.as_deref());
        next.vision.local_model = trim_nonempty_opt(incoming.vision_local_model.as_deref());

        next.orca.enabled = incoming.orca_enabled;
        next.orca.environment = trim_nonempty_opt(incoming.orca_environment.as_deref());

        for summary in &incoming.mcp_servers {
            if let Some(existing) = next.mcp_servers.iter_mut().find(|s| s.id == summary.id) {
                existing.enabled = summary.enabled;
            }
        }

        next
    }
}

/// Persisted playback barge-in settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedBargeInConfig {
    /// Whether playback barge-in (local + server VAD) is enabled (default `true`).
    pub enabled: bool,
    /// Consecutive speech hold duration in ms (default `200`).
    pub hold_ms: u32,
    /// Minimum AEC-cleaned capture RMS (default `0.015`).
    pub min_rms: f32,
    /// Dedicated barge-in VAD threshold (default `0.65`).
    pub vad_threshold: f32,
    /// Optional manual AEC3 render-to-capture delay override in ms (default `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aec_delay_ms: Option<i32>,
}

impl Default for PersistedBargeInConfig {
    fn default() -> Self {
        let defaults = BargeInConfig::default();
        Self {
            enabled: defaults.enabled,
            hold_ms: defaults.hold_ms,
            min_rms: defaults.min_rms,
            vad_threshold: defaults.vad_threshold,
            aec_delay_ms: defaults.aec_delay_ms,
        }
    }
}

impl PersistedBargeInConfig {
    /// Convert into runtime [`BargeInConfig`], preserving `onset_grace_ms` and `echo_tail_ms`
    /// from `base`.
    #[must_use]
    pub const fn to_runtime_with_base(&self, base: &BargeInConfig) -> BargeInConfig {
        BargeInConfig {
            enabled: self.enabled,
            hold_ms: self.hold_ms,
            min_rms: self.min_rms,
            vad_threshold: self.vad_threshold,
            onset_grace_ms: base.onset_grace_ms,
            echo_tail_ms: base.echo_tail_ms,
            aec_delay_ms: self.aec_delay_ms,
        }
    }

    /// Convert into runtime [`BargeInConfig`] using default grace/echo-tail timings.
    #[must_use]
    pub fn to_runtime(&self) -> BargeInConfig {
        self.to_runtime_with_base(&BargeInConfig::default())
    }

    /// Extract persisted fields from a runtime [`BargeInConfig`].
    #[must_use]
    pub const fn from_runtime(cfg: &BargeInConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            hold_ms: cfg.hold_ms,
            min_rms: cfg.min_rms,
            vad_threshold: cfg.vad_threshold,
            aec_delay_ms: cfg.aec_delay_ms,
        }
    }

    /// Convert to wire [`BargeInSettings`].
    #[must_use]
    pub const fn to_ipc(&self) -> BargeInSettings {
        BargeInSettings {
            enabled: self.enabled,
            hold_ms: self.hold_ms,
            min_rms: self.min_rms,
            vad_threshold: self.vad_threshold,
            aec_delay_ms: self.aec_delay_ms,
        }
    }

    /// Construct from wire [`BargeInSettings`].
    #[must_use]
    pub const fn from_ipc(settings: &BargeInSettings) -> Self {
        Self {
            enabled: settings.enabled,
            hold_ms: settings.hold_ms,
            min_rms: settings.min_rms,
            vad_threshold: settings.vad_threshold,
            aec_delay_ms: settings.aec_delay_ms,
        }
    }
}

/// Persisted wake, sleep, and hibernate phrase lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedPhrasesConfig {
    /// Wake phrases (default `["hey softwake"]`).
    pub wake: Vec<String>,
    /// Sleep phrases (default `["softwake sleep", "go to sleep"]`).
    pub sleep: Vec<String>,
    /// Hibernate phrases (default `["softwake hibernate"]`; may be empty).
    pub hibernate: Vec<String>,
}

impl Default for PersistedPhrasesConfig {
    fn default() -> Self {
        Self {
            wake: DEFAULT_WAKE_PHRASES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            sleep: DEFAULT_SLEEP_PHRASES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            hibernate: DEFAULT_HIBERNATE_PHRASES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

impl PersistedPhrasesConfig {
    /// Construct persisted phrase strings from validated [`DefaultPhrases`].
    #[must_use]
    pub fn from_validated(phrases: &DefaultPhrases) -> Self {
        Self {
            wake: phrases.wake.iter().map(|p| p.as_str().to_owned()).collect(),
            sleep: phrases
                .sleep
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
            hibernate: phrases
                .hibernate
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
        }
    }

    /// Convert to wire [`WakePhrasesSettings`].
    #[must_use]
    pub fn to_ipc(&self) -> WakePhrasesSettings {
        WakePhrasesSettings {
            wake: self.wake.clone(),
            sleep: self.sleep.clone(),
            hibernate: self.hibernate.clone(),
        }
    }

    /// Construct from wire [`WakePhrasesSettings`].
    #[must_use]
    pub fn from_ipc(settings: &WakePhrasesSettings) -> Self {
        Self {
            wake: settings.wake.clone(),
            sleep: settings.sleep.clone(),
            hibernate: settings.hibernate.clone(),
        }
    }
}

/// Resolve Softwake's config directory identically to `softwake-soul` and `softwake-ui`.
#[must_use]
pub fn default_config_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from);
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    resolve_config_dir(xdg.as_deref(), home.as_deref()).ok()
}

/// Resolve the default persisted `config.json` path.
#[must_use]
pub fn default_config_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join(CONFIG_FILE_NAME))
}

/// Validate playback barge-in configuration bounds.
///
/// # Errors
///
/// Returns a human-readable validation error if any field is out of bounds or non-finite.
pub fn validate_barge_in(cfg: &PersistedBargeInConfig) -> Result<(), String> {
    if !(MIN_BARGE_IN_HOLD_MS..=MAX_BARGE_IN_HOLD_MS).contains(&cfg.hold_ms) {
        return Err(format!(
            "barge-in hold_ms `{}` out of range (expected {MIN_BARGE_IN_HOLD_MS}..={MAX_BARGE_IN_HOLD_MS})",
            cfg.hold_ms
        ));
    }
    if !cfg.min_rms.is_finite() || !(0.0..=1.0).contains(&cfg.min_rms) {
        return Err(format!(
            "barge-in min_rms `{}` out of range (expected finite float in 0.0..=1.0)",
            cfg.min_rms
        ));
    }
    if !cfg.vad_threshold.is_finite() || !(0.0..=1.0).contains(&cfg.vad_threshold) {
        return Err(format!(
            "barge-in vad_threshold `{}` out of range (expected finite float in 0.0..=1.0)",
            cfg.vad_threshold
        ));
    }
    if let Some(delay_ms) = cfg.aec_delay_ms
        && !(MIN_AEC_DELAY_MS..=MAX_AEC_DELAY_MS).contains(&delay_ms)
    {
        return Err(format!(
            "aec_delay_ms `{delay_ms}` out of range (expected {MIN_AEC_DELAY_MS}..={MAX_AEC_DELAY_MS})"
        ));
    }
    Ok(())
}

/// Validate wake, sleep, and hibernate phrase lists strictly through
/// [`softwake_wake::validate_phrase`] and [`DefaultPhrases::from_raw`],
/// requiring at least one wake phrase, at least one sleep phrase, and rejecting
/// cross-list duplicates.
///
/// # Errors
///
/// Returns a human-readable error naming the offending phrase or missing list.
pub fn validate_phrases(cfg: &PersistedPhrasesConfig) -> Result<DefaultPhrases, String> {
    for raw in &cfg.wake {
        validate_phrase(raw).map_err(|err| format!("invalid wake phrase '{raw}': {err}"))?;
    }
    for raw in &cfg.sleep {
        validate_phrase(raw).map_err(|err| format!("invalid sleep phrase '{raw}': {err}"))?;
    }
    for raw in &cfg.hibernate {
        validate_phrase(raw).map_err(|err| format!("invalid hibernate phrase '{raw}': {err}"))?;
    }

    let validated = DefaultPhrases::from_raw(&cfg.wake, &cfg.sleep, &cfg.hibernate)
        .map_err(|err| err.to_string())?;

    if validated.wake.is_empty() {
        return Err("at least one wake phrase is required".to_owned());
    }
    if validated.sleep.is_empty() {
        return Err("at least one sleep phrase is required".to_owned());
    }

    for phrase in &validated.wake {
        if validated.sleep.contains(phrase) {
            return Err(format!(
                "duplicate phrase '{}' cannot appear in both wake and sleep lists",
                phrase.as_str()
            ));
        }
        if validated.hibernate.contains(phrase) {
            return Err(format!(
                "duplicate phrase '{}' cannot appear in both wake and hibernate lists",
                phrase.as_str()
            ));
        }
    }
    for phrase in &validated.sleep {
        if validated.hibernate.contains(phrase) {
            return Err(format!(
                "duplicate phrase '{}' cannot appear in both sleep and hibernate lists",
                phrase.as_str()
            ));
        }
    }

    Ok(validated)
}

/// Validate persisted tools configuration bounds (`confirm_timeout_secs` in `5..=120`,
/// `max_tool_steps` in `1..=8`, vision provider in `auto|xai|local`, and JPEG/dimension bounds).
///
/// # Errors
///
/// Returns a human-readable validation error if any field is invalid.
pub fn validate_tools(cfg: &PersistedToolsConfig) -> Result<(), String> {
    if !(MIN_CONFIRM_TIMEOUT_SECS..=MAX_CONFIRM_TIMEOUT_SECS).contains(&cfg.confirm_timeout_secs) {
        return Err(format!(
            "tools confirm_timeout_secs `{}` out of range (expected {MIN_CONFIRM_TIMEOUT_SECS}..={MAX_CONFIRM_TIMEOUT_SECS})",
            cfg.confirm_timeout_secs
        ));
    }
    if !(MIN_TOOL_STEPS..=MAX_TOOL_STEPS).contains(&cfg.max_tool_steps) {
        return Err(format!(
            "tools max_tool_steps `{}` out of range (expected {MIN_TOOL_STEPS}..={MAX_TOOL_STEPS})",
            cfg.max_tool_steps
        ));
    }
    let provider = cfg.vision.provider.trim().to_ascii_lowercase();
    if !matches!(provider.as_str(), "auto" | "xai" | "local") {
        return Err(format!(
            "tools vision.provider `{}` is invalid (expected auto, xai, or local)",
            cfg.vision.provider
        ));
    }
    if cfg.vision.xai_model.trim().is_empty() {
        return Err("tools vision.xai_model cannot be empty".to_owned());
    }
    if !(64..=4096).contains(&cfg.vision.max_dimension) {
        return Err(format!(
            "tools vision.max_dimension `{}` out of range (expected 64..=4096)",
            cfg.vision.max_dimension
        ));
    }
    if !(10..=100).contains(&cfg.vision.jpeg_quality) {
        return Err(format!(
            "tools vision.jpeg_quality `{}` out of range (expected 10..=100)",
            cfg.vision.jpeg_quality
        ));
    }
    Ok(())
}

/// Load [`UserConfig`] from `path`.
///
/// Returns `Ok(UserConfig::default())` if `path` does not exist.
///
/// # Errors
///
/// Returns a descriptive error string on filesystem read or JSON parse failure.
pub fn load_from(path: &Path) -> Result<UserConfig, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(UserConfig::default()),
        Err(err) => {
            return Err(format!("read config {}: {err}", path.display()));
        }
    };
    serde_json::from_slice(&bytes).map_err(|err| format!("parse config {}: {err}", path.display()))
}

/// Load [`UserConfig`] from the default config path, returning defaults if missing
/// or if the config directory cannot be resolved.
///
/// # Errors
///
/// Returns a descriptive error string if the file exists but cannot be read or parsed.
pub fn load() -> Result<UserConfig, String> {
    let Some(path) = default_config_path() else {
        return Ok(UserConfig::default());
    };
    load_from(&path)
}

/// Atomically persist `cfg` to `path` via `<file>.tmp` + `sync_all()` + `rename()`.
///
/// Creates parent directories if missing and cleans up `.tmp` on failure.
///
/// # Errors
///
/// Returns a descriptive error string on serialization or filesystem failure.
pub fn save_to(path: &Path, cfg: &UserConfig) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create config dir {}: {err}", parent.display()))?;
    }

    let encoded =
        serde_json::to_vec_pretty(cfg).map_err(|err| format!("encode config JSON: {err}"))?;
    let mut tmp_name = path
        .file_name()
        .map_or_else(|| OsString::from(CONFIG_FILE_NAME), ToOwned::to_owned);
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "write config temp file {}: {err}",
            tmp_path.display()
        ));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("rename config file {}: {err}", path.display()));
    }

    Ok(())
}

/// Atomically persist `cfg` to the default platform `config.json` path.
///
/// # Errors
///
/// Returns a descriptive error string if the config directory cannot be resolved
/// or saving fails.
pub fn save(cfg: &UserConfig) -> Result<(), String> {
    let path = default_config_path()
        .ok_or_else(|| "cannot resolve Softwake config directory".to_owned())?;
    save_to(&path, cfg)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use softwake_ipc::{McpServerSummary, ToolTierWire, ToolsSettings};
    use softwake_tools::{AllowedAppConfig, McpServerConfig, McpTransport, ToolTier};

    use super::{
        PersistedBargeInConfig, PersistedOrcaConfig, PersistedPhrasesConfig, PersistedToolsConfig,
        PersistedVisionConfig, USER_CONFIG_VERSION, UserConfig, load_from, save_to,
        validate_barge_in, validate_phrases, validate_tools,
    };

    fn temp_config_path(tag: &str) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("softwake-cfg-{tag}-{}-{id}", std::process::id()))
            .join("config.json")
    }

    #[test]
    fn default_values_match_tuned_barge_in_and_phrases() {
        let cfg = UserConfig::default();
        assert_eq!(cfg.version, USER_CONFIG_VERSION);
        assert!(cfg.barge_in.enabled);
        assert_eq!(cfg.barge_in.hold_ms, 200);
        assert!((cfg.barge_in.min_rms - 0.015).abs() < 1e-6);
        assert!((cfg.barge_in.vad_threshold - 0.65).abs() < 1e-6);
        assert_eq!(cfg.barge_in.aec_delay_ms, None);

        assert_eq!(cfg.phrases.wake, vec!["hey softwake"]);
        assert_eq!(cfg.phrases.sleep, vec!["softwake sleep", "go to sleep"]);
        assert_eq!(cfg.phrases.hibernate, vec!["softwake hibernate"]);

        validate_barge_in(&cfg.barge_in).expect("default barge-in valid");
        validate_phrases(&cfg.phrases).expect("default phrases valid");
        validate_tools(&cfg.tools).expect("default tools valid");

        assert!(cfg.tools.enabled);
        assert_eq!(cfg.tools.confirm_timeout_secs, 20);
        assert_eq!(cfg.tools.max_tool_steps, 4);
        assert!(!cfg.tools.screen_capture_enabled);
        assert!(cfg.tools.orca.enabled);
        assert_eq!(cfg.tools.vision.provider, "auto");
        assert_eq!(cfg.tools.vision.xai_model, "grok-2-vision-latest");
        assert_eq!(cfg.tools.vision.max_dimension, 1280);
        assert_eq!(cfg.tools.vision.jpeg_quality, 80);
    }

    #[test]
    fn atomic_save_to_and_load_from_round_trip() {
        let path = temp_config_path("round-trip");
        let root = path.parent().expect("parent").to_path_buf();

        // Missing file loads cleanly as defaults.
        assert_eq!(load_from(&path).expect("missing"), UserConfig::default());

        let custom = UserConfig {
            version: 1,
            barge_in: PersistedBargeInConfig {
                enabled: false,
                hold_ms: 320,
                min_rms: 0.025,
                vad_threshold: 0.72,
                aec_delay_ms: Some(40),
            },
            phrases: PersistedPhrasesConfig {
                wake: vec!["hey nova".to_owned(), "softwake".to_owned()],
                sleep: vec!["nova sleep".to_owned()],
                hibernate: vec![],
            },
            tools: PersistedToolsConfig {
                enabled: true,
                confirm_timeout_secs: 35,
                max_tool_steps: 6,
                screen_capture_enabled: true,
                orca: PersistedOrcaConfig {
                    enabled: true,
                    binary: Some("/usr/local/bin/orca".to_owned()),
                    environment: Some("prod".to_owned()),
                },
                allowed_apps: vec![AllowedAppConfig {
                    alias: "firefox".to_owned(),
                    binary: "/usr/bin/firefox".to_owned(),
                    args: vec!["--new-window".to_owned()],
                }],
                mcp_servers: vec![McpServerConfig {
                    id: "notes".to_owned(),
                    enabled: true,
                    transport: McpTransport::Stdio {
                        command: "npx".to_owned(),
                        args: vec!["-y".to_owned(), "mcp-notes".to_owned()],
                        env: BTreeMap::from([("SECRET_TOKEN".to_owned(), "shh".to_owned())]),
                    },
                    default_tier: ToolTier::ConfirmRequired,
                    tool_tiers: BTreeMap::new(),
                }],
                vision: PersistedVisionConfig {
                    provider: "local".to_owned(),
                    xai_model: "grok-2-vision-latest".to_owned(),
                    local_endpoint: Some("http://127.0.0.1:8080/v1/chat/completions".to_owned()),
                    local_model: Some("qwen2.5-vl".to_owned()),
                    max_dimension: 1024,
                    jpeg_quality: 75,
                },
            },
        };

        save_to(&path, &custom).expect("save");
        assert!(path.is_file());
        assert!(!root.join("config.json.tmp").exists());
        assert_eq!(load_from(&path).expect("load"), custom);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_json_falls_back_to_defaults_for_omitted_fields() {
        let path = temp_config_path("partial");
        let root = path.parent().expect("parent").to_path_buf();
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(&path, r#"{"barge_in":{"hold_ms":275}}"#).expect("write");

        let loaded = load_from(&path).expect("load partial");
        assert_eq!(loaded.version, USER_CONFIG_VERSION);
        assert!(loaded.barge_in.enabled);
        assert_eq!(loaded.barge_in.hold_ms, 275);
        assert!((loaded.barge_in.min_rms - 0.015).abs() < 1e-6);
        assert!((loaded.barge_in.vad_threshold - 0.65).abs() < 1e-6);
        assert_eq!(loaded.barge_in.aec_delay_ms, None);
        assert_eq!(loaded.phrases, PersistedPhrasesConfig::default());
        assert_eq!(loaded.tools, PersistedToolsConfig::default());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_tools_enforces_timeout_steps_and_vision_bounds() {
        let base = PersistedToolsConfig::default();
        validate_tools(&base).expect("default tools valid");

        for bad in [
            PersistedToolsConfig {
                confirm_timeout_secs: 4,
                ..base.clone()
            },
            PersistedToolsConfig {
                confirm_timeout_secs: 121,
                ..base.clone()
            },
            PersistedToolsConfig {
                max_tool_steps: 0,
                ..base.clone()
            },
            PersistedToolsConfig {
                max_tool_steps: 9,
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    provider: "anthropic".to_owned(),
                    ..base.vision.clone()
                },
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    xai_model: "   ".to_owned(),
                    ..base.vision.clone()
                },
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    max_dimension: 32,
                    ..base.vision.clone()
                },
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    jpeg_quality: 5,
                    ..base.vision.clone()
                },
                ..base
            },
        ] {
            assert!(validate_tools(&bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn tools_ipc_conversion_redacts_secrets_and_merge_preserves_apps_and_mcp_details() {
        let original = PersistedToolsConfig {
            enabled: true,
            confirm_timeout_secs: 20,
            max_tool_steps: 6,
            screen_capture_enabled: false,
            orca: PersistedOrcaConfig {
                enabled: true,
                binary: Some("/opt/orca/bin/orca".to_owned()),
                environment: Some("staging".to_owned()),
            },
            allowed_apps: vec![AllowedAppConfig {
                alias: "terminal".to_owned(),
                binary: "/usr/bin/alacritty".to_owned(),
                args: vec!["--title".to_owned(), "Work".to_owned()],
            }],
            mcp_servers: vec![
                McpServerConfig {
                    id: "local-fs".to_owned(),
                    enabled: true,
                    transport: McpTransport::Stdio {
                        command: "/usr/bin/mcp-fs".to_owned(),
                        args: vec!["--root".to_owned(), "/tmp".to_owned()],
                        env: BTreeMap::from([("API_SECRET".to_owned(), "super-secret".to_owned())]),
                    },
                    default_tier: ToolTier::ReadOnly,
                    tool_tiers: BTreeMap::from([("delete".to_owned(), ToolTier::ConfirmRequired)]),
                },
                McpServerConfig {
                    id: "remote-api".to_owned(),
                    enabled: false,
                    transport: McpTransport::Http {
                        url: "https://mcp.example.com/rpc".to_owned(),
                        headers: BTreeMap::from([(
                            "Authorization".to_owned(),
                            "Bearer top-secret".to_owned(),
                        )]),
                    },
                    default_tier: ToolTier::ConfirmRequired,
                    tool_tiers: BTreeMap::new(),
                },
            ],
            vision: PersistedVisionConfig {
                provider: "auto".to_owned(),
                xai_model: "grok-2-vision-latest".to_owned(),
                local_endpoint: None,
                local_model: None,
                max_dimension: 1024,
                jpeg_quality: 72,
            },
        };

        // Wire summary must never leak env vars, auth headers, commands, or URLs.
        let wire = original.to_ipc();
        let wire_json = serde_json::to_string(&wire).expect("encode wire");
        assert!(!wire_json.contains("super-secret"));
        assert!(!wire_json.contains("top-secret"));
        assert!(!wire_json.contains("/usr/bin/mcp-fs"));
        assert!(!wire_json.contains("mcp.example.com"));
        assert_eq!(wire.mcp_servers.len(), 2);
        assert_eq!(wire.mcp_servers[0].transport, "stdio");
        assert_eq!(wire.mcp_servers[0].default_tier, ToolTierWire::ReadOnly);
        assert_eq!(wire.mcp_servers[1].transport, "http");
        assert_eq!(
            wire.mcp_servers[1].default_tier,
            ToolTierWire::ConfirmRequired
        );

        // Merging IPC settings updates toggles without wiping allowed_apps, binary, or MCP details.
        let incoming = ToolsSettings {
            enabled: true,
            confirm_timeout_secs: 45,
            screen_capture_enabled: true,
            vision_provider: "local".to_owned(),
            vision_xai_model: "grok-2-vision-latest".to_owned(),
            vision_local_endpoint: Some("http://127.0.0.1:8080".to_owned()),
            vision_local_model: Some("vl-model".to_owned()),
            orca_enabled: false,
            orca_environment: Some("prod".to_owned()),
            mcp_servers: vec![
                McpServerSummary {
                    id: "local-fs".to_owned(),
                    enabled: false,
                    transport: "stdio".to_owned(),
                    default_tier: ToolTierWire::ReadOnly,
                },
                McpServerSummary {
                    id: "remote-api".to_owned(),
                    enabled: true,
                    transport: "http".to_owned(),
                    default_tier: ToolTierWire::ConfirmRequired,
                },
            ],
        };
        let merged = original.merge_ipc(&incoming);
        assert_eq!(merged.confirm_timeout_secs, 45);
        assert!(merged.screen_capture_enabled);
        assert_eq!(merged.max_tool_steps, 6);
        assert!(!merged.orca.enabled);
        assert_eq!(merged.orca.binary.as_deref(), Some("/opt/orca/bin/orca"));
        assert_eq!(merged.orca.environment.as_deref(), Some("prod"));
        assert_eq!(merged.allowed_apps, original.allowed_apps);
        assert_eq!(merged.vision.max_dimension, 1024);
        assert_eq!(merged.vision.jpeg_quality, 72);
        assert_eq!(merged.vision.provider, "local");
        assert_eq!(
            merged.vision.local_endpoint.as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert!(!merged.mcp_servers[0].enabled);
        assert_eq!(
            merged.mcp_servers[0].transport,
            original.mcp_servers[0].transport
        );
        assert_eq!(
            merged.mcp_servers[0].tool_tiers,
            original.mcp_servers[0].tool_tiers
        );
        assert!(merged.mcp_servers[1].enabled);
        assert_eq!(
            merged.mcp_servers[1].transport,
            original.mcp_servers[1].transport
        );
    }

    #[test]
    fn validate_barge_in_rejects_out_of_range_and_non_finite() {
        let base = PersistedBargeInConfig::default();

        for bad in [
            PersistedBargeInConfig {
                hold_ms: 49,
                ..base.clone()
            },
            PersistedBargeInConfig {
                hold_ms: 5001,
                ..base.clone()
            },
            PersistedBargeInConfig {
                min_rms: -0.01,
                ..base.clone()
            },
            PersistedBargeInConfig {
                min_rms: 1.01,
                ..base.clone()
            },
            PersistedBargeInConfig {
                min_rms: f32::NAN,
                ..base.clone()
            },
            PersistedBargeInConfig {
                vad_threshold: -0.1,
                ..base.clone()
            },
            PersistedBargeInConfig {
                vad_threshold: 1.5,
                ..base.clone()
            },
            PersistedBargeInConfig {
                vad_threshold: f32::INFINITY,
                ..base.clone()
            },
            PersistedBargeInConfig {
                aec_delay_ms: Some(-1),
                ..base.clone()
            },
            PersistedBargeInConfig {
                aec_delay_ms: Some(601),
                ..base
            },
        ] {
            assert!(validate_barge_in(&bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn validate_phrases_rejects_empty_stop_words_short_and_cross_list_duplicates() {
        let base = PersistedPhrasesConfig::default();

        // Empty wake or sleep rejected; empty hibernate allowed.
        assert!(
            validate_phrases(&PersistedPhrasesConfig {
                wake: vec![],
                ..base.clone()
            })
            .is_err()
        );
        assert!(
            validate_phrases(&PersistedPhrasesConfig {
                sleep: vec![],
                ..base.clone()
            })
            .is_err()
        );
        let no_hib = validate_phrases(&PersistedPhrasesConfig {
            hibernate: vec![],
            ..base.clone()
        })
        .expect("empty hibernate allowed");
        assert_eq!(no_hib.hibernate.len(), 0);

        // Stop-word and too-short single words rejected, naming the offending phrase.
        let stop_err = validate_phrases(&PersistedPhrasesConfig {
            wake: vec!["hi".to_owned()],
            ..base.clone()
        })
        .expect_err("stop-word");
        assert!(stop_err.contains("hi"), "{stop_err}");

        let short_err = validate_phrases(&PersistedPhrasesConfig {
            sleep: vec!["nova".to_owned()],
            ..base.clone()
        })
        .expect_err("short");
        assert!(short_err.contains("nova"), "{short_err}");

        // Cross-list duplicates (case/whitespace normalized) rejected, naming the phrase.
        let dup_ws = validate_phrases(&PersistedPhrasesConfig {
            wake: vec!["Hey  Nova".to_owned()],
            sleep: vec!["hey nova".to_owned()],
            hibernate: vec![],
        })
        .expect_err("wake/sleep dup");
        assert!(dup_ws.contains("hey nova"), "{dup_ws}");

        let dup_sh = validate_phrases(&PersistedPhrasesConfig {
            wake: vec!["hey softwake".to_owned()],
            sleep: vec!["go to sleep".to_owned()],
            hibernate: vec!["GO  TO  SLEEP".to_owned()],
        })
        .expect_err("sleep/hibernate dup");
        assert!(dup_sh.contains("go to sleep"), "{dup_sh}");
    }
}
