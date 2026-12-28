//! Persisted user configuration (`config.json`) for `softwaked`.
//!
//! Stored alongside the soul directory under the platform config directory:
//! - Linux / macOS: `$XDG_CONFIG_HOME/softwake/config.json` (or `~/.config/softwake/config.json`)
//! - Windows: `%APPDATA%\softwake\config.json`
//!
//! Writes are atomic (`<file>.tmp` -> `sync_all()` -> `rename()`). Missing or
//! partial JSON files upgrade cleanly via `#[serde(default)]` on every struct
//! and field.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use softwake_ipc::{
    BargeInSettings, CascadedSettings, McpServerSummary, ShellModeWire, ToolPolicyOverrideWire,
    ToolTierWire, ToolsSettings, VoiceBackend, WakePhrasesSettings,
};
use softwake_soul::resolve_config_dir;
use softwake_tools::{
    AllowedAppConfig, DEFAULT_JPEG_QUALITY, DEFAULT_MAX_DIMENSION, McpServerConfig, McpTransport,
    SHELL_TOOL_NAME, ShellMode, ToolPolicy, ToolPolicyOverride, ToolTier,
};
use softwake_voice::{
    DEFAULT_GEMINI_VISION_MODEL, DEFAULT_MAX_TOOL_STEPS, DEFAULT_XAI_VISION_MODEL, MAX_TOOL_STEPS,
    MIN_TOOL_STEPS, has_gemini_credentials, is_gemini_model_id, is_xai_model_id,
    validate_deepgram_param, validate_elevenlabs_voice_id, validate_gemini_model_id,
    validate_gemini_tts_voice, validate_openai_stt_field, validate_tts_identifier,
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

/// Minimum allowed `run_shell` command timeout in seconds.
pub const MIN_SHELL_TIMEOUT_SECS: u64 = 1;

/// Maximum allowed `run_shell` command timeout in seconds.
pub const MAX_SHELL_TIMEOUT_SECS: u64 = softwake_tools::MAX_SHELL_TIMEOUT_SECS;

/// Default `run_shell` command timeout in seconds.
pub const DEFAULT_SHELL_TIMEOUT_SECS: u64 = softwake_tools::DEFAULT_SHELL_TIMEOUT_SECS;

const fn default_true() -> bool {
    true
}

const fn default_shell_timeout_secs() -> u64 {
    DEFAULT_SHELL_TIMEOUT_SECS
}

fn default_gemini_vision_model() -> String {
    DEFAULT_GEMINI_VISION_MODEL.to_owned()
}

/// Top-level persisted user settings (`config.json`).
///
/// Strictly contains zero secrets (API keys live exclusively in `0600`
/// `provider-keys.json` / `xai-auth.json` under the state directory).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserConfig {
    /// Schema version (currently `1`).
    pub version: u32,
    /// Optional persisted awake voice backend (`local`, `cascaded`, or `xai-s2s`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<VoiceBackend>,
    /// Playback barge-in gating and optional manual AEC3 delay settings.
    pub barge_in: PersistedBargeInConfig,
    /// Configured wake, sleep, and hibernate phrases.
    pub phrases: PersistedPhrasesConfig,
    /// Guarded tools, Orca bridge, allowlisted apps, MCP servers, and vision settings.
    #[serde(default)]
    pub tools: PersistedToolsConfig,
    /// Modular cascaded voice pipeline (`Listen` / `Think` / `Speak`) settings (zero secrets).
    #[serde(default)]
    pub cascaded: PersistedCascadedConfig,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            version: USER_CONFIG_VERSION,
            backend: None,
            barge_in: PersistedBargeInConfig::default(),
            phrases: PersistedPhrasesConfig::default(),
            tools: PersistedToolsConfig::default(),
            cascaded: PersistedCascadedConfig::default(),
        }
    }
}

/// Allowed STT (`Listen`) provider identifiers for [`VoiceBackend::Cascaded`].
pub const CASCADED_STT_PROVIDERS: &[&str] = &[
    "local-moonshine",
    "openai",
    "xai",
    "gemini",
    "groq",
    "deepgram",
    "custom-openai",
];

/// Allowed LLM (`Think`) provider identifiers for [`VoiceBackend::Cascaded`].
pub const CASCADED_LLM_PROVIDERS: &[&str] = &[
    "xai",
    "gemini",
    "anthropic",
    "openai",
    "openrouter",
    "custom-openai",
    "local-llama",
];

/// Allowed TTS (`Speak`) provider identifiers for [`VoiceBackend::Cascaded`].
pub const CASCADED_TTS_PROVIDERS: &[&str] = &[
    "local-kokoro",
    "openai",
    "xai",
    "gemini",
    "elevenlabs",
    "custom-openai",
];

/// Persisted modular cascaded voice pipeline configuration (`config.json`).
///
/// Defaults to the **Hybrid** preset (`local-moonshine` STT -> `xai` LLM ->
/// `local-kokoro` TTS, `allow_thinking_barge_in: true`) and stores strictly
/// zero API keys or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedCascadedConfig {
    /// Listen (STT) provider ID (`"local-moonshine"` default).
    pub stt_provider: String,
    /// Optional STT model identifier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_model: Option<String>,
    /// Optional STT base URL (required for `"custom-openai"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_base_url: Option<String>,
    /// Optional STT language hint (e.g. `"en"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_language: Option<String>,
    /// Think (LLM) provider ID (`"xai"` default).
    pub llm_provider: String,
    /// Optional LLM model identifier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_model: Option<String>,
    /// Optional LLM base URL (required for `"custom-openai"`; optional for `"local-llama"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_base_url: Option<String>,
    /// Speak (TTS) provider ID (`"local-kokoro"` default).
    pub tts_provider: String,
    /// Optional TTS model identifier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts_model: Option<String>,
    /// Optional TTS voice identifier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts_voice: Option<String>,
    /// Optional TTS base URL (required for `"custom-openai"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts_base_url: Option<String>,
    /// Allow interrupting in-flight thinking turns by speaking (default `true`).
    pub allow_thinking_barge_in: bool,
}

impl Default for PersistedCascadedConfig {
    fn default() -> Self {
        Self {
            stt_provider: "local-moonshine".to_owned(),
            stt_model: None,
            stt_base_url: None,
            stt_language: None,
            llm_provider: "xai".to_owned(),
            llm_model: None,
            llm_base_url: None,
            tts_provider: "local-kokoro".to_owned(),
            tts_model: None,
            tts_voice: None,
            tts_base_url: None,
            allow_thinking_barge_in: true,
        }
    }
}

fn clean_opt_keep_ctrl(value: Option<&str>) -> Option<String> {
    value.and_then(|raw| {
        if raw.chars().any(char::is_control) {
            // Preserve control characters so validation rejects them explicitly.
            Some(raw.to_owned())
        } else {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
    })
}

impl PersistedCascadedConfig {
    /// Convert to wire [`CascadedSettings`].
    #[must_use]
    pub fn to_ipc(&self) -> CascadedSettings {
        CascadedSettings {
            stt_provider: self.stt_provider.clone(),
            stt_model: self.stt_model.clone(),
            stt_base_url: self.stt_base_url.clone(),
            stt_language: self.stt_language.clone(),
            llm_provider: self.llm_provider.clone(),
            llm_model: self.llm_model.clone(),
            llm_base_url: self.llm_base_url.clone(),
            tts_provider: self.tts_provider.clone(),
            tts_model: self.tts_model.clone(),
            tts_voice: self.tts_voice.clone(),
            tts_base_url: self.tts_base_url.clone(),
            allow_thinking_barge_in: self.allow_thinking_barge_in,
        }
    }

    /// Construct from wire [`CascadedSettings`], normalizing provider IDs to lowercase
    /// and trimming blank optional values to `None` while preserving control chars for
    /// strict rejection by [`validate_cascaded`].
    #[must_use]
    pub fn from_ipc(settings: &CascadedSettings) -> Self {
        Self {
            stt_provider: settings.stt_provider.trim().to_ascii_lowercase(),
            stt_model: clean_opt_keep_ctrl(settings.stt_model.as_deref()),
            stt_base_url: clean_opt_keep_ctrl(settings.stt_base_url.as_deref()),
            stt_language: clean_opt_keep_ctrl(settings.stt_language.as_deref()),
            llm_provider: settings.llm_provider.trim().to_ascii_lowercase(),
            llm_model: clean_opt_keep_ctrl(settings.llm_model.as_deref()),
            llm_base_url: clean_opt_keep_ctrl(settings.llm_base_url.as_deref()),
            tts_provider: settings.tts_provider.trim().to_ascii_lowercase(),
            tts_model: clean_opt_keep_ctrl(settings.tts_model.as_deref()),
            tts_voice: clean_opt_keep_ctrl(settings.tts_voice.as_deref()),
            tts_base_url: clean_opt_keep_ctrl(settings.tts_base_url.as_deref()),
            allow_thinking_barge_in: settings.allow_thinking_barge_in,
        }
    }

    /// Normalize provider casing and trim blank optional fields in place.
    #[must_use]
    pub fn normalized(&self) -> Self {
        Self::from_ipc(&self.to_ipc())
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

/// Convert [`ToolPolicyOverride`] to wire [`ToolPolicyOverrideWire`].
#[must_use]
pub const fn tool_policy_override_to_wire(value: ToolPolicyOverride) -> ToolPolicyOverrideWire {
    match value {
        ToolPolicyOverride::ReadOnly => ToolPolicyOverrideWire::ReadOnly,
        ToolPolicyOverride::ConfirmRequired => ToolPolicyOverrideWire::ConfirmRequired,
        ToolPolicyOverride::Disabled => ToolPolicyOverrideWire::Disabled,
    }
}

/// Convert wire [`ToolPolicyOverrideWire`] to [`ToolPolicyOverride`].
#[must_use]
pub const fn tool_policy_override_from_wire(value: ToolPolicyOverrideWire) -> ToolPolicyOverride {
    match value {
        ToolPolicyOverrideWire::ReadOnly => ToolPolicyOverride::ReadOnly,
        ToolPolicyOverrideWire::ConfirmRequired => ToolPolicyOverride::ConfirmRequired,
        ToolPolicyOverrideWire::Disabled => ToolPolicyOverride::Disabled,
    }
}

/// Convert [`ShellMode`] to wire [`ShellModeWire`].
#[must_use]
pub const fn shell_mode_to_wire(mode: ShellMode) -> ShellModeWire {
    match mode {
        ShellMode::Ask => ShellModeWire::Ask,
        ShellMode::TaintAwareYolo => ShellModeWire::TaintAwareYolo,
        ShellMode::FullYolo => ShellModeWire::FullYolo,
    }
}

/// Convert wire [`ShellModeWire`] to [`ShellMode`].
#[must_use]
pub const fn shell_mode_from_wire(mode: ShellModeWire) -> ShellMode {
    match mode {
        ShellModeWire::Ask => ShellMode::Ask,
        ShellModeWire::TaintAwareYolo => ShellMode::TaintAwareYolo,
        ShellModeWire::FullYolo => ShellMode::FullYolo,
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
    /// Vision provider selection (`"auto"`, `"xai"`, `"gemini"`, or `"local"`, default `"auto"`).
    pub provider: String,
    /// xAI Vision model identifier (default `"grok-2-vision-1212"`).
    pub xai_model: String,
    /// Google Gemini Vision model identifier (default `"gemini-4-neon"`).
    #[serde(default = "default_gemini_vision_model")]
    pub gemini_model: String,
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
            gemini_model: default_gemini_vision_model(),
            local_endpoint: None,
            local_model: None,
            max_dimension: DEFAULT_MAX_DIMENSION,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
        }
    }
}

/// Persisted Phase 2 / 2.5 guarded tools configuration inside `config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "PersistedToolsConfig is a flat config.json DTO with independent boolean feature switches"
)]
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
    /// Explicit per-tool policy overrides (`read_only`, `confirm_required`, `disabled`).
    #[serde(default)]
    pub per_tool_overrides: BTreeMap<String, ToolPolicyOverride>,
    /// Auto-approve standard built-in and MCP tools unless overridden (never affects `run_shell`).
    #[serde(default)]
    pub allow_all_standard_tools: bool,
    /// Explicit opt-in switch for `run_shell` (default `false`).
    #[serde(default)]
    pub shell_enabled: bool,
    /// Three-way confirmation policy for `run_shell` (default `ShellMode::Ask`).
    #[serde(default)]
    pub shell_mode: ShellMode,
    /// Disarm `ShellMode::FullYolo -> ShellMode::Ask` on `Sleep` (default `true`).
    #[serde(default = "default_true")]
    pub reset_yolo_on_sleep: bool,
    /// Maximum `run_shell` command timeout in seconds (`1..=300`, default `30`).
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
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
            per_tool_overrides: BTreeMap::new(),
            allow_all_standard_tools: false,
            shell_enabled: false,
            shell_mode: ShellMode::Ask,
            reset_yolo_on_sleep: true,
            shell_timeout_secs: DEFAULT_SHELL_TIMEOUT_SECS,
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
    /// Build a runtime [`ToolPolicy`] reflecting every policy and shell setting.
    #[must_use]
    pub fn to_tool_policy(&self) -> ToolPolicy {
        ToolPolicy {
            tier_overrides: BTreeMap::new(),
            disabled_tools: BTreeSet::new(),
            confirm_timeout_ms: self.confirm_timeout_secs.saturating_mul(1_000),
            per_tool_overrides: self.per_tool_overrides.clone(),
            allow_all_standard_tools: self.allow_all_standard_tools,
            shell_enabled: self.shell_enabled,
            shell_mode: self.shell_mode,
            reset_yolo_on_sleep: self.reset_yolo_on_sleep,
        }
    }

    /// Convert to secret-redacted wire [`ToolsSettings`] using default host
    /// Gemini credential detection.
    #[must_use]
    pub fn to_ipc(&self) -> ToolsSettings {
        self.to_ipc_with_gemini_configured(has_gemini_credentials())
    }

    /// Convert to secret-redacted wire [`ToolsSettings`] with an explicit
    /// `vision_gemini_configured` status flag (zero secrets).
    #[must_use]
    pub fn to_ipc_with_gemini_configured(&self, gemini_configured: bool) -> ToolsSettings {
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

        let per_tool_overrides = self
            .per_tool_overrides
            .iter()
            .map(|(name, &ov)| (name.clone(), tool_policy_override_to_wire(ov)))
            .collect();

        ToolsSettings {
            enabled: self.enabled,
            confirm_timeout_secs: self.confirm_timeout_secs,
            screen_capture_enabled: self.screen_capture_enabled,
            vision_provider: self.vision.provider.clone(),
            vision_xai_model: self.vision.xai_model.clone(),
            vision_gemini_model: Some(self.vision.gemini_model.clone()),
            vision_gemini_configured: Some(gemini_configured),
            vision_local_endpoint: self.vision.local_endpoint.clone(),
            vision_local_model: self.vision.local_model.clone(),
            orca_enabled: self.orca.enabled,
            orca_environment: self.orca.environment.clone(),
            mcp_servers,
            per_tool_overrides: Some(per_tool_overrides),
            allow_all_standard_tools: Some(self.allow_all_standard_tools),
            shell_enabled: Some(self.shell_enabled),
            shell_mode: Some(shell_mode_to_wire(self.shell_mode)),
            reset_yolo_on_sleep: Some(self.reset_yolo_on_sleep),
            shell_timeout_secs: Some(self.shell_timeout_secs),
        }
    }

    /// Merge editable UI [`ToolsSettings`] fields onto a clone of `self` WITHOUT
    /// wiping `allowed_apps`, `orca.binary`, `max_tool_steps`, `vision.max_dimension`,
    /// `vision.jpeg_quality`, MCP `command`/`args`/`env`/`url`/`headers`, or any
    /// omitted (`None`) Phase 2.5 policy/shell fields from legacy clients.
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
        if let Some(raw_gemini_model) = incoming.vision_gemini_model.as_deref() {
            let gemini_model = raw_gemini_model.trim();
            next.vision.gemini_model = if gemini_model.is_empty() {
                DEFAULT_GEMINI_VISION_MODEL.to_owned()
            } else {
                gemini_model.to_owned()
            };
        }
        // `incoming.vision_gemini_configured` is a daemon-emitted read-only status flag and is ignored on merge.
        next.vision.local_endpoint = trim_nonempty_opt(incoming.vision_local_endpoint.as_deref());
        next.vision.local_model = trim_nonempty_opt(incoming.vision_local_model.as_deref());

        next.orca.enabled = incoming.orca_enabled;
        next.orca.environment = trim_nonempty_opt(incoming.orca_environment.as_deref());

        for summary in &incoming.mcp_servers {
            if let Some(existing) = next.mcp_servers.iter_mut().find(|s| s.id == summary.id) {
                existing.enabled = summary.enabled;
            }
        }

        if let Some(overrides) = &incoming.per_tool_overrides {
            next.per_tool_overrides = overrides
                .iter()
                .map(|(name, &ov)| (name.clone(), tool_policy_override_from_wire(ov)))
                .collect();
        }
        if let Some(allow_all) = incoming.allow_all_standard_tools {
            next.allow_all_standard_tools = allow_all;
        }
        if let Some(shell_enabled) = incoming.shell_enabled {
            next.shell_enabled = shell_enabled;
        }
        if let Some(shell_mode) = incoming.shell_mode {
            next.shell_mode = shell_mode_from_wire(shell_mode);
        }
        if incoming.shell_enabled == Some(false) {
            // Safety normalization: explicitly disabling run_shell disarms YOLO modes.
            next.shell_mode = ShellMode::Ask;
        }
        if let Some(reset_yolo) = incoming.reset_yolo_on_sleep {
            next.reset_yolo_on_sleep = reset_yolo;
        }
        if let Some(timeout_secs) = incoming.shell_timeout_secs {
            next.shell_timeout_secs = timeout_secs;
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
/// `max_tool_steps` in `1..=8`, vision provider in `auto|xai|gemini|local`, safe Gemini model
/// syntax, cross-provider mismatch rejection, and JPEG/dimension bounds).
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
    if !matches!(provider.as_str(), "auto" | "xai" | "gemini" | "local") {
        return Err(format!(
            "tools vision.provider `{}` is invalid (expected auto, xai, gemini, or local)",
            cfg.vision.provider
        ));
    }
    if cfg.vision.xai_model.trim().is_empty() {
        return Err("tools vision.xai_model cannot be empty".to_owned());
    }
    validate_gemini_model_id(&cfg.vision.gemini_model)
        .map_err(|err| format!("tools vision.gemini_model invalid: {err}"))?;
    if provider == "xai" && is_gemini_model_id(&cfg.vision.xai_model) {
        return Err(format!(
            "tools vision.provider `xai` cannot use Gemini model `{}`; switch vision.provider to `gemini` (with GEMINI_API_KEY) or use an xAI model such as `{DEFAULT_XAI_VISION_MODEL}`",
            cfg.vision.xai_model.trim()
        ));
    }
    if provider == "gemini" && is_xai_model_id(&cfg.vision.gemini_model) {
        return Err(format!(
            "tools vision.provider `gemini` cannot use xAI model `{}`; switch vision.provider to `xai` or use a Gemini model such as `{DEFAULT_GEMINI_VISION_MODEL}`",
            cfg.vision.gemini_model.trim()
        ));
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
    for key in cfg.per_tool_overrides.keys() {
        if key.trim().is_empty() || key.chars().any(char::is_control) {
            return Err(format!(
                "tools per_tool_overrides contains invalid tool name `{key}`"
            ));
        }
    }
    if cfg.per_tool_overrides.get(SHELL_TOOL_NAME) == Some(&ToolPolicyOverride::ReadOnly) {
        return Err(format!(
            "tools per_tool_overrides cannot set `{SHELL_TOOL_NAME}` to read_only"
        ));
    }
    if cfg.shell_mode != ShellMode::Ask && !cfg.shell_enabled {
        return Err("tools shell_mode requires shell_enabled = true".to_owned());
    }
    if !(MIN_SHELL_TIMEOUT_SECS..=MAX_SHELL_TIMEOUT_SECS).contains(&cfg.shell_timeout_secs) {
        return Err(format!(
            "tools shell_timeout_secs `{}` out of range (expected {MIN_SHELL_TIMEOUT_SECS}..={MAX_SHELL_TIMEOUT_SECS})",
            cfg.shell_timeout_secs
        ));
    }
    Ok(())
}

fn validate_no_control_chars(label: &str, value: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!(
            "cascaded `{label}` cannot contain CR, LF, or control characters"
        ));
    }
    Ok(())
}

fn validate_http_base_url(label: &str, raw: &str) -> Result<(), String> {
    validate_no_control_chars(label, raw)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("cascaded `{label}` cannot be empty"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(format!("cascaded `{label}` cannot contain whitespace"));
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| format!("cascaded `{label}` must start with `http://` or `https://`"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err(format!(
            "cascaded `{label}` cannot contain URL userinfo (`@`); store credentials in `provider-keys.json` instead"
        ));
    }
    if authority.is_empty() || authority.starts_with(':') {
        return Err(format!("cascaded `{label}` must include a valid host"));
    }
    Ok(())
}

/// Strictly validate [`PersistedCascadedConfig`] provider IDs, `custom-openai` URLs,
/// Gemini model IDs, `ElevenLabs` voice IDs, `OpenAI`/xAI STT multipart fields, and
/// Deepgram query parameters before persisting or applying live.
///
/// # Errors
///
/// Returns a clear, human-readable validation error describing the offending field.
#[allow(clippy::too_many_lines)]
pub fn validate_cascaded(cfg: &PersistedCascadedConfig) -> Result<(), String> {
    let stt = cfg.stt_provider.trim().to_ascii_lowercase();
    if !CASCADED_STT_PROVIDERS.contains(&stt.as_str()) {
        return Err(format!(
            "unknown cascaded stt_provider `{}` (expected one of: {})",
            cfg.stt_provider,
            CASCADED_STT_PROVIDERS.join(", ")
        ));
    }
    let llm = cfg.llm_provider.trim().to_ascii_lowercase();
    if !CASCADED_LLM_PROVIDERS.contains(&llm.as_str()) {
        return Err(format!(
            "unknown cascaded llm_provider `{}` (expected one of: {})",
            cfg.llm_provider,
            CASCADED_LLM_PROVIDERS.join(", ")
        ));
    }
    let tts = cfg.tts_provider.trim().to_ascii_lowercase();
    if !CASCADED_TTS_PROVIDERS.contains(&tts.as_str()) {
        return Err(format!(
            "unknown cascaded tts_provider `{}` (expected one of: {})",
            cfg.tts_provider,
            CASCADED_TTS_PROVIDERS.join(", ")
        ));
    }

    // Validate base URLs: required for custom-openai, validated if provided for any provider.
    if stt == "custom-openai" {
        let Some(url) = cfg.stt_base_url.as_deref() else {
            return Err(
                "cascaded `stt_base_url` is required when `stt_provider` is `custom-openai`"
                    .to_owned(),
            );
        };
        validate_http_base_url("stt_base_url", url)?;
    } else if let Some(url) = cfg.stt_base_url.as_deref() {
        validate_http_base_url("stt_base_url", url)?;
    }

    if llm == "custom-openai" {
        let Some(url) = cfg.llm_base_url.as_deref() else {
            return Err(
                "cascaded `llm_base_url` is required when `llm_provider` is `custom-openai`"
                    .to_owned(),
            );
        };
        validate_http_base_url("llm_base_url", url)?;
    } else if let Some(url) = cfg.llm_base_url.as_deref() {
        validate_http_base_url("llm_base_url", url)?;
    }

    if tts == "custom-openai" {
        let Some(url) = cfg.tts_base_url.as_deref() else {
            return Err(
                "cascaded `tts_base_url` is required when `tts_provider` is `custom-openai`"
                    .to_owned(),
            );
        };
        validate_http_base_url("tts_base_url", url)?;
    } else if let Some(url) = cfg.tts_base_url.as_deref() {
        validate_http_base_url("tts_base_url", url)?;
    }

    // Validate STT fields.
    if let Some(model) = cfg.stt_model.as_deref() {
        validate_no_control_chars("stt_model", model)?;
        match stt.as_str() {
            "openai" | "xai" | "groq" | "custom-openai" => {
                validate_openai_stt_field("model", model).map_err(|err| err.to_string())?;
            }
            "gemini" => {
                validate_gemini_model_id(model)
                    .map_err(|err| format!("cascaded stt_model invalid: {err}"))?;
            }
            "deepgram" => {
                validate_deepgram_param("model", model.trim()).map_err(|err| err.to_string())?;
            }
            _ => {}
        }
    }
    if let Some(lang) = cfg.stt_language.as_deref() {
        validate_no_control_chars("stt_language", lang)?;
        match stt.as_str() {
            "openai" | "xai" | "groq" | "custom-openai" => {
                validate_openai_stt_field("language", lang).map_err(|err| err.to_string())?;
            }
            "deepgram" => {
                validate_deepgram_param("language", lang.trim()).map_err(|err| err.to_string())?;
            }
            _ => {}
        }
    }

    // Validate LLM fields.
    if let Some(model) = cfg.llm_model.as_deref() {
        validate_no_control_chars("llm_model", model)?;
        if llm == "gemini" {
            validate_gemini_model_id(model)
                .map_err(|err| format!("cascaded llm_model invalid: {err}"))?;
        }
    }

    // Validate TTS fields.
    if let Some(model) = cfg.tts_model.as_deref() {
        validate_no_control_chars("tts_model", model)?;
        if tts == "gemini" {
            validate_gemini_model_id(model)
                .map_err(|err| format!("cascaded tts_model invalid: {err}"))?;
        }
    }
    if let Some(voice) = cfg.tts_voice.as_deref() {
        validate_no_control_chars("tts_voice", voice)?;
        match tts.as_str() {
            "elevenlabs" => {
                validate_elevenlabs_voice_id(voice)
                    .map_err(|err| format!("cascaded tts_voice invalid: {err}"))?;
            }
            "gemini" => {
                validate_gemini_tts_voice(voice)
                    .map_err(|err| format!("cascaded tts_voice invalid: {err}"))?;
            }
            "xai" => {
                validate_tts_identifier("xAI TTS voice_id", voice)
                    .map_err(|err| format!("cascaded tts_voice invalid: {err}"))?;
            }
            _ => {}
        }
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

    use softwake_ipc::{
        CascadedSettings, McpServerSummary, ShellModeWire, ToolPolicyOverrideWire, ToolTierWire,
        ToolsSettings, VoiceBackend,
    };
    use softwake_tools::{
        AllowedAppConfig, McpServerConfig, McpTransport, SHELL_TOOL_NAME, ShellMode,
        ToolPolicyOverride, ToolTier,
    };

    use super::{
        PersistedBargeInConfig, PersistedCascadedConfig, PersistedOrcaConfig,
        PersistedPhrasesConfig, PersistedToolsConfig, PersistedVisionConfig, USER_CONFIG_VERSION,
        UserConfig, load_from, save_to, validate_barge_in, validate_cascaded, validate_phrases,
        validate_tools,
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
        assert_eq!(cfg.tools.vision.xai_model, "grok-2-vision-1212");
        assert_eq!(cfg.tools.vision.gemini_model, "gemini-4-neon");
        assert_eq!(cfg.tools.vision.max_dimension, 1280);
        assert_eq!(cfg.tools.vision.jpeg_quality, 80);
        assert!(cfg.tools.per_tool_overrides.is_empty());
        assert!(!cfg.tools.allow_all_standard_tools);
        assert!(!cfg.tools.shell_enabled);
        assert_eq!(cfg.tools.shell_mode, ShellMode::Ask);
        assert!(cfg.tools.reset_yolo_on_sleep);
        assert_eq!(cfg.tools.shell_timeout_secs, 30);
    }

    #[test]
    fn atomic_save_to_and_load_from_round_trip() {
        let path = temp_config_path("round-trip");
        let root = path.parent().expect("parent").to_path_buf();

        // Missing file loads cleanly as defaults.
        assert_eq!(load_from(&path).expect("missing"), UserConfig::default());

        let custom = UserConfig {
            version: 1,
            backend: Some(VoiceBackend::Cascaded),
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
                    xai_model: "grok-2-vision-1212".to_owned(),
                    gemini_model: "gemini-4-neon".to_owned(),
                    local_endpoint: Some("http://127.0.0.1:8080/v1/chat/completions".to_owned()),
                    local_model: Some("qwen2.5-vl".to_owned()),
                    max_dimension: 1024,
                    jpeg_quality: 75,
                },
                per_tool_overrides: BTreeMap::from([
                    ("open_url".to_owned(), ToolPolicyOverride::ReadOnly),
                    ("launch_app".to_owned(), ToolPolicyOverride::Disabled),
                ]),
                allow_all_standard_tools: true,
                shell_enabled: true,
                shell_mode: ShellMode::TaintAwareYolo,
                reset_yolo_on_sleep: false,
                shell_timeout_secs: 60,
            },
            cascaded: PersistedCascadedConfig::default(),
        };

        save_to(&path, &custom).expect("save");
        assert!(path.is_file());
        assert!(!root.join("config.json.tmp").exists());
        let loaded = load_from(&path).expect("load");
        assert_eq!(loaded, custom);
        let policy = loaded.tools.to_tool_policy();
        assert_eq!(policy.confirm_timeout_ms, 35_000);
        assert_eq!(policy.per_tool_overrides, custom.tools.per_tool_overrides);
        assert!(policy.allow_all_standard_tools);
        assert!(policy.shell_enabled);
        assert_eq!(policy.shell_mode, ShellMode::TaintAwareYolo);
        assert!(!policy.reset_yolo_on_sleep);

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
    fn validate_tools_enforces_gemini_model_syntax_and_provider_mismatch() {
        let base = PersistedToolsConfig::default();

        // Explicit gemini provider with valid Gemini model passes.
        let gemini_ok = PersistedToolsConfig {
            vision: PersistedVisionConfig {
                provider: "gemini".to_owned(),
                gemini_model: "gemini-4-neon".to_owned(),
                ..base.vision.clone()
            },
            ..base.clone()
        };
        validate_tools(&gemini_ok).expect("gemini provider valid");

        // Auto mode with legacy gemini-* in xai_model stays valid so Auto smart routing can recover it.
        let auto_legacy_ok = PersistedToolsConfig {
            vision: PersistedVisionConfig {
                provider: "auto".to_owned(),
                xai_model: "gemini-4-neon".to_owned(),
                ..base.vision.clone()
            },
            ..base.clone()
        };
        validate_tools(&auto_legacy_ok).expect("auto mode allows legacy gemini in xai_model");

        for bad in [
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    gemini_model: String::new(),
                    ..base.vision.clone()
                },
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    gemini_model: "gemini-4-neon/../../evil".to_owned(),
                    ..base.vision.clone()
                },
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    gemini_model: "gemini-4-neon?key=leak".to_owned(),
                    ..base.vision.clone()
                },
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    gemini_model: "gemini..4".to_owned(),
                    ..base.vision.clone()
                },
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    provider: "xai".to_owned(),
                    xai_model: "gemini-4-neon".to_owned(),
                    ..base.vision.clone()
                },
                ..base.clone()
            },
            PersistedToolsConfig {
                vision: PersistedVisionConfig {
                    provider: "gemini".to_owned(),
                    gemini_model: "grok-2-vision-1212".to_owned(),
                    ..base.vision.clone()
                },
                ..base
            },
        ] {
            assert!(validate_tools(&bad).is_err(), "should reject {bad:?}");
        }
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
                ..base.clone()
            },
            PersistedToolsConfig {
                per_tool_overrides: BTreeMap::from([(String::new(), ToolPolicyOverride::ReadOnly)]),
                ..base.clone()
            },
            PersistedToolsConfig {
                per_tool_overrides: BTreeMap::from([(
                    "bad\nkey".to_owned(),
                    ToolPolicyOverride::ReadOnly,
                )]),
                ..base.clone()
            },
            PersistedToolsConfig {
                per_tool_overrides: BTreeMap::from([(
                    SHELL_TOOL_NAME.to_owned(),
                    ToolPolicyOverride::ReadOnly,
                )]),
                ..base.clone()
            },
            PersistedToolsConfig {
                shell_enabled: false,
                shell_mode: ShellMode::TaintAwareYolo,
                ..base.clone()
            },
            PersistedToolsConfig {
                shell_enabled: false,
                shell_mode: ShellMode::FullYolo,
                ..base.clone()
            },
            PersistedToolsConfig {
                shell_timeout_secs: 0,
                ..base.clone()
            },
            PersistedToolsConfig {
                shell_timeout_secs: 301,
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
                xai_model: "grok-2-vision-1212".to_owned(),
                gemini_model: "gemini-4-neon".to_owned(),
                local_endpoint: None,
                local_model: None,
                max_dimension: 1024,
                jpeg_quality: 72,
            },
            per_tool_overrides: BTreeMap::new(),
            allow_all_standard_tools: false,
            shell_enabled: false,
            shell_mode: ShellMode::Ask,
            reset_yolo_on_sleep: true,
            shell_timeout_secs: 30,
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
            vision_xai_model: "grok-2-vision-1212".to_owned(),
            vision_gemini_model: Some("gemini-2.5-flash".to_owned()),
            vision_gemini_configured: Some(true),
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
            per_tool_overrides: Some(BTreeMap::from([(
                "open_url".to_owned(),
                ToolPolicyOverrideWire::ReadOnly,
            )])),
            allow_all_standard_tools: Some(true),
            shell_enabled: Some(true),
            shell_mode: Some(ShellModeWire::TaintAwareYolo),
            reset_yolo_on_sleep: Some(false),
            shell_timeout_secs: Some(45),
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
        assert_eq!(merged.vision.gemini_model, "gemini-2.5-flash");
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
        assert_eq!(
            merged.per_tool_overrides.get("open_url"),
            Some(&ToolPolicyOverride::ReadOnly)
        );
        assert!(merged.allow_all_standard_tools);
        assert!(merged.shell_enabled);
        assert_eq!(merged.shell_mode, ShellMode::TaintAwareYolo);
        assert!(!merged.reset_yolo_on_sleep);
        assert_eq!(merged.shell_timeout_secs, 45);

        // Safety normalization: explicitly disabling shell_enabled forces shell_mode back to Ask.
        let mut disable_shell = incoming;
        disable_shell.shell_enabled = Some(false);
        disable_shell.shell_mode = Some(ShellModeWire::FullYolo);
        let normalized = merged.merge_ipc(&disable_shell);
        assert!(!normalized.shell_enabled);
        assert_eq!(normalized.shell_mode, ShellMode::Ask);
        validate_tools(&normalized).expect("normalized shell_disabled config is valid");
    }

    #[test]
    fn legacy_app_js_tools_settings_json_preserves_all_phase25_policy_and_shell_fields() {
        let persisted = PersistedToolsConfig {
            enabled: true,
            confirm_timeout_secs: 20,
            screen_capture_enabled: false,
            vision: PersistedVisionConfig {
                gemini_model: "gemini-2.5-pro".to_owned(),
                ..PersistedVisionConfig::default()
            },
            per_tool_overrides: BTreeMap::from([
                ("open_url".to_owned(), ToolPolicyOverride::ReadOnly),
                ("launch_app".to_owned(), ToolPolicyOverride::Disabled),
            ]),
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::TaintAwareYolo,
            reset_yolo_on_sleep: false,
            shell_timeout_secs: 90,
            ..PersistedToolsConfig::default()
        };

        // Exact payload shape emitted by pre-Phase-2.5 app.js (lacking all 6 new fields).
        let legacy_json = r#"{
            "enabled": true,
            "confirm_timeout_secs": 35,
            "screen_capture_enabled": true,
            "vision_provider": "auto",
            "vision_xai_model": "grok-2-vision-latest",
            "vision_local_endpoint": null,
            "vision_local_model": null,
            "orca_enabled": true,
            "orca_environment": "prod",
            "mcp_servers": []
        }"#;
        let legacy_incoming: ToolsSettings =
            serde_json::from_str(legacy_json).expect("deserialize legacy app.js ToolsSettings");
        assert!(legacy_incoming.vision_gemini_model.is_none());
        assert!(legacy_incoming.vision_gemini_configured.is_none());
        assert!(legacy_incoming.per_tool_overrides.is_none());
        assert!(legacy_incoming.allow_all_standard_tools.is_none());
        assert!(legacy_incoming.shell_enabled.is_none());
        assert!(legacy_incoming.shell_mode.is_none());
        assert!(legacy_incoming.reset_yolo_on_sleep.is_none());
        assert!(legacy_incoming.shell_timeout_secs.is_none());

        let merged = persisted.merge_ipc(&legacy_incoming);
        // Updated legacy fields apply cleanly.
        assert_eq!(merged.confirm_timeout_secs, 35);
        assert!(merged.screen_capture_enabled);
        assert_eq!(merged.orca.environment.as_deref(), Some("prod"));
        // All 6 Phase 2.5 fields and persisted gemini_model remain completely untouched.
        assert_eq!(merged.vision.gemini_model, "gemini-2.5-pro");
        assert_eq!(merged.per_tool_overrides, persisted.per_tool_overrides);
        assert!(merged.allow_all_standard_tools);
        assert!(merged.shell_enabled);
        assert_eq!(merged.shell_mode, ShellMode::TaintAwareYolo);
        assert!(!merged.reset_yolo_on_sleep);
        assert_eq!(merged.shell_timeout_secs, 90);
        validate_tools(&merged).expect("merged legacy update remains valid");

        // to_ipc() always emits concrete Some(...) values for new UIs.
        let wire = merged.to_ipc();
        assert_eq!(wire.vision_gemini_model.as_deref(), Some("gemini-2.5-pro"));
        assert!(wire.vision_gemini_configured.is_some());
        assert_eq!(
            wire.per_tool_overrides,
            Some(BTreeMap::from([
                ("open_url".to_owned(), ToolPolicyOverrideWire::ReadOnly),
                ("launch_app".to_owned(), ToolPolicyOverrideWire::Disabled),
            ]))
        );
        assert_eq!(wire.allow_all_standard_tools, Some(true));
        assert_eq!(wire.shell_enabled, Some(true));
        assert_eq!(wire.shell_mode, Some(ShellModeWire::TaintAwareYolo));
        assert_eq!(wire.reset_yolo_on_sleep, Some(false));
        assert_eq!(wire.shell_timeout_secs, Some(90));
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

    #[test]
    fn legacy_config_loads_hybrid_cascaded_defaults_and_persists_zero_secrets() {
        let path = temp_config_path("cascaded-legacy");
        let root = path.parent().expect("parent").to_path_buf();
        fs::create_dir_all(&root).expect("mkdir");

        // Legacy v1 config without `backend` or `cascaded` fields.
        fs::write(
            &path,
            r#"{"version":1,"barge_in":{"enabled":true,"hold_ms":200}}"#,
        )
        .expect("write legacy");
        let loaded = load_from(&path).expect("load legacy");
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.backend, None);
        assert_eq!(loaded.cascaded, PersistedCascadedConfig::default());
        assert_eq!(loaded.cascaded.stt_provider, "local-moonshine");
        assert_eq!(loaded.cascaded.llm_provider, "xai");
        assert_eq!(loaded.cascaded.tts_provider, "local-kokoro");
        assert!(loaded.cascaded.allow_thinking_barge_in);
        validate_cascaded(&loaded.cascaded).expect("hybrid defaults valid");

        // Save cascaded config and verify round-trip + zero secrets written.
        let mut updated = loaded;
        updated.backend = Some(VoiceBackend::Cascaded);
        updated.cascaded = PersistedCascadedConfig::from_ipc(&CascadedSettings {
            stt_provider: "DEEPGRAM".to_owned(),
            stt_model: Some("nova-3".to_owned()),
            stt_base_url: None,
            stt_language: Some("en-US".to_owned()),
            llm_provider: "Gemini".to_owned(),
            llm_model: Some("gemini-4-neon".to_owned()),
            llm_base_url: None,
            tts_provider: "ElevenLabs".to_owned(),
            tts_model: Some("eleven_flash_v2_5".to_owned()),
            tts_voice: Some("JBFqnCBsd6RMkjVDRZzb".to_owned()),
            tts_base_url: None,
            allow_thinking_barge_in: false,
        });
        validate_cascaded(&updated.cascaded).expect("cloud fast valid");
        save_to(&path, &updated).expect("save cascaded");

        let raw = fs::read_to_string(&path).expect("read raw");
        assert!(!raw.contains("api_key"));
        assert!(!raw.contains("secret"));
        let reloaded = load_from(&path).expect("reload");
        assert_eq!(reloaded.backend, Some(VoiceBackend::Cascaded));
        assert_eq!(reloaded.cascaded.stt_provider, "deepgram");
        assert_eq!(reloaded.cascaded.llm_provider, "gemini");
        assert_eq!(reloaded.cascaded.tts_provider, "elevenlabs");
        assert!(!reloaded.cascaded.allow_thinking_barge_in);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn validate_cascaded_rejects_unknown_providers_bad_urls_traversal_and_ctrl_chars() {
        let base = PersistedCascadedConfig::default();

        // Valid Gemini STT/TTS and Groq STT accepted.
        validate_cascaded(&PersistedCascadedConfig {
            stt_provider: "groq".to_owned(),
            stt_model: Some("whisper-large-v3-turbo".to_owned()),
            llm_provider: "gemini".to_owned(),
            llm_model: Some("gemini-4-neon".to_owned()),
            tts_provider: "gemini".to_owned(),
            tts_model: Some("gemini-3.8-flash-tts".to_owned()),
            tts_voice: Some("Kore".to_owned()),
            ..base.clone()
        })
        .expect("valid groq + gemini cascaded");
        validate_cascaded(&PersistedCascadedConfig {
            stt_provider: "gemini".to_owned(),
            stt_model: Some("gemini-4-neon".to_owned()),
            llm_provider: "xai".to_owned(),
            tts_provider: "xai".to_owned(),
            tts_voice: Some("eve".to_owned()),
            ..base.clone()
        })
        .expect("valid gemini stt + xai tts");

        // Valid custom-openai and local-llama URLs accepted.
        validate_cascaded(&PersistedCascadedConfig {
            stt_provider: "custom-openai".to_owned(),
            stt_base_url: Some("http://127.0.0.1:8081/v1".to_owned()),
            llm_provider: "local-llama".to_owned(),
            llm_base_url: Some("http://127.0.0.1:8080".to_owned()),
            tts_provider: "custom-openai".to_owned(),
            tts_base_url: Some("https://tts.internal.example/v1".to_owned()),
            ..base.clone()
        })
        .expect("valid custom-openai and local-llama");

        let invalid_cases = [
            // Unknown provider IDs
            PersistedCascadedConfig {
                stt_provider: "whisper-magic".to_owned(),
                ..base.clone()
            },
            PersistedCascadedConfig {
                llm_provider: "bedrock".to_owned(),
                ..base.clone()
            },
            PersistedCascadedConfig {
                tts_provider: "polly".to_owned(),
                ..base.clone()
            },
            // Missing custom-openai base_url
            PersistedCascadedConfig {
                stt_provider: "custom-openai".to_owned(),
                stt_base_url: None,
                ..base.clone()
            },
            PersistedCascadedConfig {
                llm_provider: "custom-openai".to_owned(),
                llm_base_url: None,
                ..base.clone()
            },
            PersistedCascadedConfig {
                tts_provider: "custom-openai".to_owned(),
                tts_base_url: None,
                ..base.clone()
            },
            // Invalid URL schemes / empty host / embedded userinfo secrets
            PersistedCascadedConfig {
                llm_provider: "custom-openai".to_owned(),
                llm_base_url: Some("ftp://evil.example".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                llm_provider: "custom-openai".to_owned(),
                llm_base_url: Some("https://".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                llm_provider: "custom-openai".to_owned(),
                llm_base_url: Some("https://user:secret@example.com/v1".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                stt_provider: "custom-openai".to_owned(),
                stt_base_url: Some("http://token@127.0.0.1:8081/v1".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                tts_provider: "custom-openai".to_owned(),
                tts_base_url: Some("https://user:pass@tts.example.com?foo=1".to_owned()),
                ..base.clone()
            },
            // Gemini path traversal / query injection across STT, LLM, and TTS
            PersistedCascadedConfig {
                stt_provider: "gemini".to_owned(),
                stt_model: Some("../evil:generateContent".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                llm_provider: "gemini".to_owned(),
                llm_model: Some("../other:generate".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                llm_provider: "gemini".to_owned(),
                llm_model: Some("gemini-4-neon?key=leak".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                tts_provider: "gemini".to_owned(),
                tts_model: Some("gemini-3.8-flash-tts?key=leak".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                tts_provider: "gemini".to_owned(),
                tts_voice: Some("Kore\nInjected".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                stt_provider: "groq".to_owned(),
                stt_model: Some("whisper-large-v3-turbo\r\nBad".to_owned()),
                ..base.clone()
            },
            // ElevenLabs bad voice ID (traversal / slash / control char)
            PersistedCascadedConfig {
                tts_provider: "elevenlabs".to_owned(),
                tts_voice: Some("../evil".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                tts_provider: "elevenlabs".to_owned(),
                tts_voice: Some("voice/inject".to_owned()),
                ..base.clone()
            },
            // CR/LF injection in OpenAI STT model & language
            PersistedCascadedConfig {
                stt_provider: "openai".to_owned(),
                stt_model: Some("whisper-1\r\nX-Injected: 1".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                stt_provider: "xai".to_owned(),
                stt_language: Some("en\n--boundary".to_owned()),
                ..base.clone()
            },
            // Deepgram query injection
            PersistedCascadedConfig {
                stt_provider: "deepgram".to_owned(),
                stt_model: Some("nova-3&evil=1".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                stt_provider: "deepgram".to_owned(),
                stt_language: Some("en/../../etc".to_owned()),
                ..base.clone()
            },
            // CR/LF in generic LLM / TTS model
            PersistedCascadedConfig {
                llm_provider: "xai".to_owned(),
                llm_model: Some("grok-3-mini\n".to_owned()),
                ..base.clone()
            },
            PersistedCascadedConfig {
                tts_provider: "openai".to_owned(),
                tts_voice: Some("alloy\r".to_owned()),
                ..base
            },
        ];

        for bad in invalid_cases {
            assert!(
                validate_cascaded(&bad).is_err(),
                "expected validate_cascaded to reject {bad:?}"
            );
        }
    }
}
