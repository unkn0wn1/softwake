//! JSON messages shared by the daemon and its clients (Phase-1 voice core).
//!
//! Voice states use the same spellings as `softwake-state`: `sleep`, `awake`,
//! and `hibernate`. Commands cover the Phase-1 lifecycle (`get_status`,
//! `subscribe_events`, `wake_from_ui`, `sleep`, `hibernate`, `ui_resume`,
//! `reload_soul`, `get_setup_status`, plus `set_mic_mute` and `send_text_turn`).
//!
//! Subscribed clients receive newline-delimited [`DaemonEvent`] push frames
//! instead of polling status on a timer.

use std::collections::BTreeMap;

use serde::de::Error as DeserializeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Protocol generation negotiated when a client connects.
///
/// The client and the daemon must send this exact value. There is no
/// compatibility range inside one generation.
pub const PROTOCOL_VERSION: u32 = 1;

/// Fixed voice-state vocabulary on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceState {
    /// Listening locally for a wake phrase. Conversation engine is idle.
    Sleep,
    /// Local voice conversation session is active.
    Awake,
    /// Capture and wake detection are off. Only `ui_resume` can leave.
    Hibernate,
}

impl VoiceState {
    /// Stable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::Awake => "awake",
            Self::Hibernate => "hibernate",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "sleep" => Some(Self::Sleep),
            "awake" => Some(Self::Awake),
            "hibernate" => Some(Self::Hibernate),
            _ => None,
        }
    }
}

impl std::fmt::Display for VoiceState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for VoiceState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for VoiceState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = <&str>::deserialize(deserializer)?;
        Self::parse(value).ok_or_else(|| {
            DeserializeError::unknown_variant(value, &["sleep", "awake", "hibernate"])
        })
    }
}

/// Swappable awake voice backend.
///
/// The local Sleep Gate (`Silero VAD v5` + `sherpa-onnx` KWS) always remains
/// 100% local in all modes; this selects only the awake conversation engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceBackend {
    /// 100% local STT -> LLM -> Kokoro TTS pipeline.
    #[default]
    Local,
    /// Modular cascaded STT -> LLM -> TTS pipeline (mixing local and/or cloud stages).
    Cascaded,
    /// xAI `grok-voice-latest` realtime Speech-to-Speech WebSocket backend.
    XaiS2s,
}

impl VoiceBackend {
    /// Stable wire and CLI spelling (`"local"`, `"cascaded"`, or `"xai-s2s"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cascaded => "cascaded",
            Self::XaiS2s => "xai-s2s",
        }
    }

    /// Parse `"local"`, `"cascaded"`, or `"xai-s2s"` (case-insensitive).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local" => Some(Self::Local),
            "cascaded" => Some(Self::Cascaded),
            "xai-s2s" => Some(Self::XaiS2s),
            _ => None,
        }
    }
}

impl std::fmt::Display for VoiceBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Active conversation turn phase reported while `Awake` (and `Idle` otherwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    /// Not in an awake conversation turn (`Sleep` or `Hibernate`).
    #[default]
    Idle,
    /// Awake and listening for the user's utterance.
    Listening,
    /// Running STT and/or waiting for streamed LLM tokens.
    Thinking,
    /// Synthesizing and playing assistant TTS audio.
    Speaking,
}

impl TurnPhase {
    /// Stable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Listening => "listening",
            Self::Thinking => "thinking",
            Self::Speaking => "speaking",
        }
    }
}

impl std::fmt::Display for TurnPhase {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Phase-1 command request from a client to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Ask for the current voice state and status snapshot.
    GetStatus,
    /// Subscribe this connection to NDJSON push [`DaemonEvent`] frames.
    SubscribeEvents,
    /// Enter awake from sleep via the UI (requires a valid soul pack).
    WakeFromUi,
    /// Ask the daemon to return to sleep from awake.
    Sleep,
    /// Enter hibernate from sleep or awake, stopping capture.
    Hibernate,
    /// Leave hibernate and land in sleep (never directly in awake).
    UiResume,
    /// Re-read the four-file soul pack from disk.
    ReloadSoul,
    /// Inspect installed local ONNX/GGUF models and soul-pack readiness.
    GetSetupStatus,
    /// Submit a typed text turn while awake (payload rides [`ClientMessage::SendTextTurn`]).
    SendTextTurn,
}

impl Command {
    /// Stable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GetStatus => "get_status",
            Self::SubscribeEvents => "subscribe_events",
            Self::WakeFromUi => "wake_from_ui",
            Self::Sleep => "sleep",
            Self::Hibernate => "hibernate",
            Self::UiResume => "ui_resume",
            Self::ReloadSoul => "reload_soul",
            Self::GetSetupStatus => "get_setup_status",
            Self::SendTextTurn => "send_text_turn",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "get_status" => Some(Self::GetStatus),
            "subscribe_events" => Some(Self::SubscribeEvents),
            "wake_from_ui" => Some(Self::WakeFromUi),
            "sleep" => Some(Self::Sleep),
            "hibernate" => Some(Self::Hibernate),
            "ui_resume" => Some(Self::UiResume),
            "reload_soul" => Some(Self::ReloadSoul),
            "get_setup_status" => Some(Self::GetSetupStatus),
            "send_text_turn" => Some(Self::SendTextTurn),
            _ => None,
        }
    }

    const VARIANTS: &'static [&'static str] = &[
        "get_status",
        "subscribe_events",
        "wake_from_ui",
        "sleep",
        "hibernate",
        "ui_resume",
        "reload_soul",
        "get_setup_status",
        "send_text_turn",
    ];
}

impl std::fmt::Display for Command {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for Command {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Command {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = <&str>::deserialize(deserializer)?;
        Self::parse(value).ok_or_else(|| DeserializeError::unknown_variant(value, Self::VARIANTS))
    }
}

/// Failure a client can show.
///
/// Command failures travel in a [`ResponseBody::Err`]. [`DaemonEvent::Error`] is
/// for asynchronous daemon failures outside a single request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcError {
    /// The command is not legal from the current voice state.
    #[error("cannot apply {command} from {from}: {reason}")]
    IllegalTransition {
        /// State the daemon was in.
        from: VoiceState,
        /// Command that was rejected.
        command: Command,
        /// Why that pair is rejected.
        reason: String,
    },

    /// A phrase command arrived inside its cooldown.
    #[error("cannot apply {command} during cooldown ({remaining_ms} ms remaining)")]
    Cooldown {
        /// Command that was rejected.
        command: Command,
        /// Time left before the command can apply, in milliseconds.
        remaining_ms: u64,
        /// Extra text when the daemon has it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },

    /// Entering awake was refused because the four-file soul pack is invalid.
    #[error("soul pack is invalid: {reason}")]
    SoulInvalid {
        /// Validation failure summary.
        reason: String,
    },

    /// A socket or file operation failed.
    #[error("io: {message}")]
    Io {
        /// What failed.
        message: String,
    },

    /// The peer did not follow this protocol generation.
    #[error("protocol: {message}")]
    Protocol {
        /// What the receiver objected to.
        message: String,
    },
}

impl IpcError {
    /// Protocol failure with a display message.
    #[must_use]
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol {
            message: message.into(),
        }
    }

    /// I/O failure with a display message.
    #[must_use]
    pub fn io(message: impl Into<String>) -> Self {
        Self::Io {
            message: message.into(),
        }
    }
}

/// Last soul-pack read status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulReport {
    /// The last read passed validation.
    pub ok: bool,
    /// Why `ok` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Presence check for one local Phase-1 model pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCheckStatus {
    /// Stable model identifier (e.g. `"silero-vad-v5"`).
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Pipeline stage (`vad`, `kws`, `turn`, `stt`, `tts`, `llm`).
    pub stage: String,
    /// Whether all required files exist on disk.
    pub installed: bool,
    /// Target directory on disk.
    pub path: String,
    /// Relative filenames still missing when `installed` is `false`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_files: Vec<String>,
}

/// Aggregated setup readiness returned by `GetSetupStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupStatus {
    /// `true` when soul pack and required local voice models are present.
    pub ready: bool,
    /// Whether the four-file soul pack is currently valid.
    pub soul_ready: bool,
    /// Why `soul_ready` is false, if invalid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul_reason: Option<String>,
    /// Resolved Softwake local data directory for models.
    pub data_dir: String,
    /// Resolved Softwake soul directory.
    pub soul_dir: String,
    /// Individual model installation checks.
    #[serde(default)]
    pub models: Vec<ModelCheckStatus>,
    /// Human-readable list of missing required model names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_models: Vec<String>,
    /// Configured local LLM endpoint URL.
    pub llm_endpoint: String,
}

/// Playback barge-in and AEC delay settings carried over IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BargeInSettings {
    /// Whether playback barge-in (local + server VAD) is enabled.
    pub enabled: bool,
    /// Consecutive speech hold duration in milliseconds (`50..=5000`).
    pub hold_ms: u32,
    /// Minimum AEC-cleaned capture RMS (`0.0..=1.0`).
    pub min_rms: f32,
    /// Dedicated barge-in VAD threshold (`0.0..=1.0`).
    pub vad_threshold: f32,
    /// Optional manual AEC3 render-to-capture delay override in milliseconds (`0..=600`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aec_delay_ms: Option<i32>,
}

impl Default for BargeInSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            hold_ms: 200,
            min_rms: 0.015,
            vad_threshold: 0.65,
            aec_delay_ms: None,
        }
    }
}

/// Configured wake, sleep, and hibernate phrases carried over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WakePhrasesSettings {
    /// Wake phrases (at least one required).
    pub wake: Vec<String>,
    /// Sleep phrases (at least one required).
    pub sleep: Vec<String>,
    /// Hibernate phrases (may be empty).
    pub hibernate: Vec<String>,
}

impl Default for WakePhrasesSettings {
    fn default() -> Self {
        Self {
            wake: vec!["hey softwake".to_owned()],
            sleep: vec!["softwake sleep".to_owned(), "go to sleep".to_owned()],
            hibernate: vec!["softwake hibernate".to_owned()],
        }
    }
}

/// Wire representation of a tool's execution safety tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTierWire {
    /// Tier 1: executes automatically while `Awake`.
    ReadOnly,
    /// Tier 2: requires explicit user confirmation while `Awake`.
    #[default]
    ConfirmRequired,
}

impl ToolTierWire {
    /// Stable protocol spelling (`"read_only"` or `"confirm_required"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ConfirmRequired => "confirm_required",
        }
    }
}

impl std::fmt::Display for ToolTierWire {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Wire representation of a per-tool policy override (`read_only`, `confirm_required`, `disabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPolicyOverrideWire {
    /// Auto-run while `Awake` (never applied to `run_shell`).
    ReadOnly,
    /// Require Tier 2 confirmation before executing.
    ConfirmRequired,
    /// Block execution entirely.
    Disabled,
}

impl ToolPolicyOverrideWire {
    /// Stable protocol spelling (`"read_only"`, `"confirm_required"`, or `"disabled"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ConfirmRequired => "confirm_required",
            Self::Disabled => "disabled",
        }
    }
}

impl std::fmt::Display for ToolPolicyOverrideWire {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Wire representation of the 3-way confirmation mode for opt-in `run_shell`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellModeWire {
    /// Always require Tier 2 confirmation for `run_shell`.
    #[default]
    Ask,
    /// Auto-run `run_shell` on clean awake sessions; downgrade to confirmation once tainted.
    TaintAwareYolo,
    /// Auto-run `run_shell` unconditionally while `Awake` and `shell_enabled == true`.
    FullYolo,
}

impl ShellModeWire {
    /// Stable protocol spelling (`"ask"`, `"taint_aware_yolo"`, or `"full_yolo"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::TaintAwareYolo => "taint_aware_yolo",
            Self::FullYolo => "full_yolo",
        }
    }
}

impl std::fmt::Display for ShellModeWire {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Pending Tier 2 tool confirmation snapshot carried on [`Status`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolConfirmRequest {
    /// Unique tool call identifier.
    pub call_id: String,
    /// Registered tool name awaiting confirmation.
    pub tool_name: String,
    /// Concise human-readable description of what the tool will do.
    pub summary: String,
    /// Maximum confirmation window in milliseconds.
    pub timeout_ms: u64,
    /// Whether the UI may offer an `"Always allow"` action (`false` fail-closed default,
    /// always `false` for `run_shell` and tainted sessions).
    #[serde(default)]
    pub allow_always_allowed: bool,
    /// Optional banner explanation when untrusted external tool output tainted the awake session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taint_reason: Option<String>,
}

/// Secret-redacted summary of one configured MCP server carried over IPC.
///
/// Detailed `command`, `args`, `env`, `url`, and `headers` stay in `config.json`
/// so secrets never cross the IPC wire.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerSummary {
    /// Stable server identifier (`mcp__<id>__<tool>`).
    pub id: String,
    /// Whether this MCP server is enabled.
    pub enabled: bool,
    /// Transport kind (`"stdio"` or `"http"`).
    pub transport: String,
    /// Default safety tier for tools discovered from this server.
    pub default_tier: ToolTierWire,
}

/// Editable tools, vision, Orca bridge, policy overrides, shell, and MCP summary settings carried over IPC.
///
/// Phase 2.5 policy and shell fields are `Option<T>` so legacy clients that omit
/// them preserve persisted `config.json` values during `merge_ipc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsSettings {
    /// Master switch enabling tool calling while `Awake` (default `true`).
    pub enabled: bool,
    /// Tier 2 confirmation timeout in seconds (`5..=120`, default `20`).
    pub confirm_timeout_secs: u64,
    /// Explicit privacy opt-in for single-frame `capture_screen` (default `false`).
    pub screen_capture_enabled: bool,
    /// Vision backend selection (`"auto"`, `"xai"`, `"gemini"`, or `"local"`, default `"auto"`).
    pub vision_provider: String,
    /// xAI Vision model identifier (default `"grok-2-vision-1212"`).
    pub vision_xai_model: String,
    /// Google Gemini Vision model identifier (default `"gemini-4-neon"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_gemini_model: Option<String>,
    /// Read-only daemon status indicating whether `GEMINI_API_KEY` is configured
    /// (ignored on incoming `SetToolsSettings`; zero secrets ever cross IPC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_gemini_configured: Option<bool>,
    /// Optional local OpenAI-compatible multimodal endpoint URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_local_endpoint: Option<String>,
    /// Optional local multimodal model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_local_model: Option<String>,
    /// Whether built-in Orca CLI bridge tools are enabled (default `true`).
    pub orca_enabled: bool,
    /// Optional saved Orca environment selector (`--environment`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orca_environment: Option<String>,
    /// Configured MCP server summaries (read/toggle `enabled` state over IPC).
    #[serde(default)]
    pub mcp_servers: Vec<McpServerSummary>,
    /// Explicit per-tool policy overrides (`read_only`, `confirm_required`, `disabled`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_tool_overrides: Option<BTreeMap<String, ToolPolicyOverrideWire>>,
    /// Auto-approve standard built-in and MCP tools unless overridden (never affects `run_shell`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_all_standard_tools: Option<bool>,
    /// Explicit opt-in switch for `run_shell`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_enabled: Option<bool>,
    /// Three-way confirmation policy for `run_shell`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_mode: Option<ShellModeWire>,
    /// Automatically disarm `ShellModeWire::FullYolo -> ShellModeWire::Ask` on `Sleep`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_yolo_on_sleep: Option<bool>,
    /// Maximum shell command timeout in seconds (`1..=300`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_timeout_secs: Option<u64>,
}

impl Default for ToolsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            confirm_timeout_secs: 20,
            screen_capture_enabled: false,
            vision_provider: "auto".to_owned(),
            vision_xai_model: "grok-2-vision-1212".to_owned(),
            vision_gemini_model: None,
            vision_gemini_configured: None,
            vision_local_endpoint: None,
            vision_local_model: None,
            orca_enabled: true,
            orca_environment: None,
            mcp_servers: Vec::new(),
            per_tool_overrides: None,
            allow_all_standard_tools: None,
            shell_enabled: None,
            shell_mode: None,
            reset_yolo_on_sleep: None,
            shell_timeout_secs: None,
        }
    }
}

/// Wire DTO configuring the three modular stages (`Listen` / `Think` / `Speak`)
/// of [`VoiceBackend::Cascaded`] (strictly zero secrets).
///
/// Default is the **Hybrid** preset: `local-moonshine` STT -> `xai` LLM -> `local-kokoro` TTS,
/// with `allow_thinking_barge_in: true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CascadedSettings {
    /// Listen (STT) provider (`"local-moonshine"`, `"openai"`, `"xai"`, `"deepgram"`, `"custom-openai"`).
    pub stt_provider: String,
    /// Optional STT model identifier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_model: Option<String>,
    /// Optional STT base URL (required for `"custom-openai"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_base_url: Option<String>,
    /// Optional BCP-47 / ISO-639-1 STT language hint (e.g. `"en"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_language: Option<String>,
    /// Think (LLM) provider (`"xai"`, `"gemini"`, `"anthropic"`, `"openai"`, `"openrouter"`, `"custom-openai"`, `"local-llama"`).
    pub llm_provider: String,
    /// Optional LLM model identifier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_model: Option<String>,
    /// Optional LLM base URL (required for `"custom-openai"`; optional for `"local-llama"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_base_url: Option<String>,
    /// Speak (TTS) provider (`"local-kokoro"`, `"openai"`, `"xai"`, `"elevenlabs"`, `"custom-openai"`).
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
    /// Allow interrupting in-flight cloud STT/LLM thinking turns by speaking (default `true`).
    pub allow_thinking_barge_in: bool,
}

impl Default for CascadedSettings {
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

/// Read-only credential readiness status for one cloud provider (strictly zero secrets
/// or masked prefixes ever cross the IPC wire).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderKeyStatusDto {
    /// Canonical provider identifier (`"openai"`, `"anthropic"`, `"gemini"`, `"openrouter"`, `"xai"`, `"deepgram"`, `"elevenlabs"`).
    pub provider: String,
    /// Whether any credential source is currently configured for this provider.
    pub configured: bool,
    /// Winning credential source (`"oauth"`, `"file"`, `"env"`, or `"none"`).
    pub source: String,
}

/// Daemon status snapshot returned by a successful command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Status is a flat JSON wire DTO with independent boolean capability flags"
)]
pub struct Status {
    /// Current voice state.
    pub state: VoiceState,
    /// Active turn phase (`idle`, `listening`, `thinking`, `speaking`).
    #[serde(default)]
    pub turn_phase: TurnPhase,
    /// Whether capture is running after the command.
    pub capture_running: bool,
    /// Peak-normalized RMS of the latest capture window, when PCM was scored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_level: Option<f32>,
    /// Operator muted the microphone (wake/conversation audio gated).
    #[serde(default, skip_serializing_if = "is_false")]
    pub mic_muted: bool,
    /// A `reload_soul` has not yet been applied on an awake entry.
    pub soul_reload_pending: bool,
    /// Last soul-pack validation summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul: Option<SoulReport>,
    /// Populated on `GetSetupStatus` (and optionally on initial status).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<SetupStatus>,
    /// Short transition or status note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Daemon build stamp (`0.1.0 · abc1234 · built_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// Active awake voice backend (`local`, `cascaded`, or `xai-s2s`).
    #[serde(default)]
    pub backend: VoiceBackend,
    /// Whether xAI OAuth credentials or `XAI_API_KEY` are currently configured.
    #[serde(default)]
    pub xai_signed_in: bool,
    /// Configured xAI S2S voice name (default `"eve"`).
    #[serde(default = "default_xai_voice")]
    pub xai_voice: String,
    /// Resolved four-file soul directory path on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul_dir: Option<String>,
    /// Active playback barge-in and AEC delay settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barge_in: Option<BargeInSettings>,
    /// Active wake, sleep, and hibernate phrase lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phrases: Option<WakePhrasesSettings>,
    /// Active guarded tools, vision, Orca bridge, and MCP settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsSettings>,
    /// Currently pending Tier 2 tool confirmation request, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_confirm: Option<ToolConfirmRequest>,
    /// Active cascaded voice pipeline settings (strictly zero secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cascaded_settings: Option<CascadedSettings>,
    /// Read-only credential status list for all supported cloud providers (zero secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_keys: Option<Vec<ProviderKeyStatusDto>>,
}

fn default_xai_voice() -> String {
    "eve".to_owned()
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Successful status or a structured error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Ok carries Status inline on the wire; Err is only returned on rejected commands"
)]
pub enum ResponseBody {
    /// The command was applied, or status was read.
    Ok {
        /// Fields of [`Status`], inline so a client sees one object.
        #[serde(flatten)]
        snapshot: Status,
    },
    /// The command was rejected. The daemon's state is unchanged.
    Err {
        /// Why the command did not apply.
        error: IpcError,
    },
}

impl ResponseBody {
    /// Wrap a status snapshot.
    #[must_use]
    pub fn ok(snapshot: Status) -> Self {
        Self::Ok { snapshot }
    }

    /// Status when the command succeeded.
    #[must_use]
    pub fn status(&self) -> Option<&Status> {
        match self {
            Self::Ok { snapshot } => Some(snapshot),
            Self::Err { .. } => None,
        }
    }
}

/// Push event streamed as NDJSON lines from `softwaked` to subscribed clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    /// Voice state, turn phase, mute, or soul readiness changed.
    StateChanged {
        /// Current voice state.
        state: VoiceState,
        /// Current conversation turn phase.
        turn_phase: TurnPhase,
        /// Whether the microphone is muted.
        mic_muted: bool,
        /// Whether the soul pack is currently valid.
        soul_ready: bool,
        /// Whether audio capture is running.
        #[serde(default)]
        capture_running: bool,
        /// Optional human-readable transition note.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// Active awake voice backend (`local` or `xai-s2s`).
        #[serde(default)]
        backend: VoiceBackend,
        /// Whether xAI OAuth credentials or `XAI_API_KEY` are currently configured.
        #[serde(default)]
        xai_signed_in: bool,
        /// Configured xAI S2S voice name.
        #[serde(default = "default_xai_voice")]
        xai_voice: String,
    },
    /// Throttled (~15-20 Hz) microphone RMS level and VAD speech flag.
    AudioLevel {
        /// Normalized RMS amplitude in `[0.0, 1.0]`.
        rms: f32,
        /// Whether the local Sleep Gate VAD currently sees active speech.
        speech_active: bool,
    },
    /// Local KWS detected a wake phrase.
    WakeDetected {
        /// Matched phrase text.
        phrase: String,
        /// Detection confidence or trigger score.
        score: f32,
    },
    /// Local KWS detected a sleep (or hibernate) phrase.
    SleepDetected {
        /// Matched phrase text.
        phrase: String,
        /// Detection confidence or trigger score.
        score: f32,
    },
    /// Awake turn phase changed (`idle`, `listening`, `thinking`, `speaking`).
    TurnPhaseChanged {
        /// New active turn phase.
        phase: TurnPhase,
    },
    /// Finalized user transcript for an awake voice or text turn.
    Transcript {
        /// User utterance text.
        text: String,
    },
    /// Incremental assistant text delta streamed from the local LLM.
    AssistantDelta {
        /// Streamed token or text fragment.
        text: String,
    },
    /// Awake conversation turn completed cleanly.
    TurnCompleted {
        /// Full assembled assistant reply.
        reply: String,
    },
    /// User interrupted active TTS playback (AEC-clean barge-in flushed audio).
    BargeIn,
    /// Persisted daemon settings (`barge_in` or `phrases`) were updated live.
    SettingsChanged {
        /// Active playback barge-in settings.
        barge_in: BargeInSettings,
        /// Active wake, sleep, and hibernate phrases.
        phrases: WakePhrasesSettings,
    },
    /// A Tier 2 tool call is waiting for explicit user confirmation.
    ToolConfirmRequested {
        /// Unique tool call identifier.
        call_id: String,
        /// Registered tool name awaiting confirmation.
        tool_name: String,
        /// Concise human-readable description of what the tool will do.
        summary: String,
        /// Maximum confirmation window in milliseconds.
        timeout_ms: u64,
        /// Whether the UI may offer an `"Always allow"` button (`false` fail-closed default).
        #[serde(default)]
        allow_always_allowed: bool,
        /// Optional banner explanation when untrusted external tool output tainted the awake session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        taint_reason: Option<String>,
    },
    /// A pending Tier 2 tool confirmation resolved (`approved`, `denied`, `timed_out`, `cancelled`).
    ToolConfirmResolved {
        /// Unique tool call identifier.
        call_id: String,
        /// `true` only when the user explicitly approved the tool call.
        approved: bool,
        /// Machine-readable resolution reason (`"approved"`, `"denied"`, `"timed_out"`, `"cancelled"`).
        reason: String,
    },
    /// A guarded tool invocation began executing while `Awake`.
    ToolExecutionStarted {
        /// Unique tool call identifier.
        call_id: String,
        /// Registered tool name.
        tool_name: String,
        /// Effective execution safety tier.
        tier: ToolTierWire,
        /// Optional single-line scrubbed command or primary argument preview (`<= 160` bytes).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command_preview: Option<String>,
        /// Optional scrubbed full command or formatted arguments detail (`<= 4 KiB`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args_detail: Option<String>,
    },
    /// A guarded tool invocation completed.
    ToolExecutionFinished {
        /// Unique tool call identifier.
        call_id: String,
        /// Registered tool name.
        tool_name: String,
        /// Whether the tool completed cleanly.
        ok: bool,
        /// Concise human-readable result summary.
        summary: String,
        /// Optional scrubbed bounded output detail (`<= 16 KiB`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_detail: Option<String>,
        /// Optional process exit code (populated for `run_shell`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// Optional wall-clock execution duration in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    /// Unmistakable UI flash indicator for single-frame on-demand screen capture.
    ScreenCaptureIndicator {
        /// `true` while capturing a single frame; `false` once finished.
        active: bool,
        /// Optional human-readable capture context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Persisted tools settings were updated live.
    ToolsSettingsChanged {
        /// Updated active tools settings.
        tools: ToolsSettings,
    },
    /// Persisted cascaded voice pipeline settings were updated live.
    CascadedSettingsChanged {
        /// Updated cascaded voice settings (strictly zero secrets).
        settings: CascadedSettings,
    },
    /// Local cloud provider credential statuses changed (zero secrets).
    ProviderKeysChanged {
        /// Fresh read-only credential statuses for all supported providers.
        statuses: Vec<ProviderKeyStatusDto>,
    },
    /// Asynchronous daemon or pipeline error.
    Error {
        /// Operator-facing error description.
        message: String,
    },
}

/// Backwards-compatible alias for [`DaemonEvent`].
pub type Event = DaemonEvent;

/// First and later messages from a client.
///
/// Implements manual [`std::fmt::Debug`] so [`ClientMessage::SetProviderKey`]
/// NEVER exposes raw `api_key` bytes in logs or debug output.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// Must be the first message on a connection.
    Hello {
        /// [`PROTOCOL_VERSION`] the client speaks.
        protocol_version: u32,
    },
    /// One command. `id` is copied onto the response.
    Request {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Command to apply.
        command: Command,
    },
    /// Mute or unmute microphone listening.
    SetMicMute {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// `true` mutes mic listening.
        muted: bool,
    },
    /// Submit a typed text turn while awake (HUD / CLI text fallback).
    SendTextTurn {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// User message text to process via LLM + TTS.
        text: String,
    },
    /// Switch the active awake voice backend (`local`, `cascaded`, or `xai-s2s`) and optional xAI voice.
    SetBackend {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Target awake voice backend.
        backend: VoiceBackend,
        /// Optional xAI S2S voice (`eve`, `ara`, `leo`, `rex`, `sal`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voice: Option<String>,
    },
    /// Update playback barge-in settings live and persist them to `config.json`.
    SetBargeIn {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Requested barge-in settings.
        barge_in: BargeInSettings,
    },
    /// Validate, hot-reload KWS, and persist wake/sleep/hibernate phrases.
    SetPhrases {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Requested wake, sleep, and hibernate phrases.
        phrases: WakePhrasesSettings,
    },
    /// Approve or deny a currently pending Tier 2 tool confirmation request.
    RespondToolConfirm {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Tool call identifier being confirmed or denied.
        call_id: String,
        /// `true` to approve execution; `false` to deny.
        approved: bool,
        /// Optional `"Always allow"` persistence flag (valid only when `approved == true`
        /// and permitted for the pending tool).
        #[serde(default)]
        always_allow: bool,
    },
    /// Merge, validate, apply live, and persist editable tools settings to `config.json`.
    SetToolsSettings {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Requested tools settings.
        tools: ToolsSettings,
    },
    /// Validate, persist, and (when Cascaded is active) hot-swap cascaded voice settings.
    SetCascadedSettings {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Requested cascaded pipeline settings.
        settings: CascadedSettings,
    },
    /// Query read-only credential readiness statuses for all supported cloud providers.
    GetProviderKeyStatuses {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
    },
    /// Save a cloud provider API key atomically to `0600` `provider-keys.json`.
    SetProviderKey {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Provider identifier (`openai`, `anthropic`, `gemini`, `openrouter`, `xai`, `deepgram`, `elevenlabs`).
        provider: String,
        /// Secret API key (redacted in [`std::fmt::Debug`]; never echoed in responses/events/logs).
        api_key: String,
    },
    /// Remove a saved cloud provider API key from `provider-keys.json`.
    RemoveProviderKey {
        /// Client-chosen id. The daemon echoes it and does not interpret it.
        id: u64,
        /// Provider identifier to remove.
        provider: String,
    },
}

impl std::fmt::Debug for ClientMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hello { protocol_version } => formatter
                .debug_struct("Hello")
                .field("protocol_version", protocol_version)
                .finish(),
            Self::Request { id, command } => formatter
                .debug_struct("Request")
                .field("id", id)
                .field("command", command)
                .finish(),
            Self::SetMicMute { id, muted } => formatter
                .debug_struct("SetMicMute")
                .field("id", id)
                .field("muted", muted)
                .finish(),
            Self::SendTextTurn { id, text } => formatter
                .debug_struct("SendTextTurn")
                .field("id", id)
                .field("text", text)
                .finish(),
            Self::SetBackend { id, backend, voice } => formatter
                .debug_struct("SetBackend")
                .field("id", id)
                .field("backend", backend)
                .field("voice", voice)
                .finish(),
            Self::SetBargeIn { id, barge_in } => formatter
                .debug_struct("SetBargeIn")
                .field("id", id)
                .field("barge_in", barge_in)
                .finish(),
            Self::SetPhrases { id, phrases } => formatter
                .debug_struct("SetPhrases")
                .field("id", id)
                .field("phrases", phrases)
                .finish(),
            Self::RespondToolConfirm {
                id,
                call_id,
                approved,
                always_allow,
            } => formatter
                .debug_struct("RespondToolConfirm")
                .field("id", id)
                .field("call_id", call_id)
                .field("approved", approved)
                .field("always_allow", always_allow)
                .finish(),
            Self::SetToolsSettings { id, tools } => formatter
                .debug_struct("SetToolsSettings")
                .field("id", id)
                .field("tools", tools)
                .finish(),
            Self::SetCascadedSettings { id, settings } => formatter
                .debug_struct("SetCascadedSettings")
                .field("id", id)
                .field("settings", settings)
                .finish(),
            Self::GetProviderKeyStatuses { id } => formatter
                .debug_struct("GetProviderKeyStatuses")
                .field("id", id)
                .finish(),
            Self::SetProviderKey {
                id,
                provider,
                api_key: _,
            } => formatter
                .debug_struct("SetProviderKey")
                .field("id", id)
                .field("provider", provider)
                .field("api_key", &"<redacted>")
                .finish(),
            Self::RemoveProviderKey { id, provider } => formatter
                .debug_struct("RemoveProviderKey")
                .field("id", id)
                .field("provider", provider)
                .finish(),
        }
    }
}

/// Daemon messages after a client connects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Response carries Status inline on the wire"
)]
pub enum ServerMessage {
    /// The versions matched. Further messages may be requests.
    HelloOk {
        /// [`PROTOCOL_VERSION`] the daemon speaks.
        protocol_version: u32,
    },
    /// The versions differed, or the first message was not a hello.
    ///
    /// The daemon closes the connection after this message.
    HelloRejected {
        /// Version the client sent, when the first message was a hello.
        protocol_version: u32,
        /// Version the daemon speaks.
        expected: u32,
        /// Why the connection will close.
        message: String,
    },
    /// Reply to one client request.
    Response {
        /// Id copied from the request.
        id: u64,
        /// Status or error.
        body: ResponseBody,
    },
    /// Broadcast push event while the client is subscribed.
    Event {
        /// What happened.
        body: DaemonEvent,
    },
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        BargeInSettings, CascadedSettings, ClientMessage, Command, DaemonEvent, IpcError,
        McpServerSummary, ModelCheckStatus, PROTOCOL_VERSION, ProviderKeyStatusDto, ResponseBody,
        ServerMessage, SetupStatus, ShellModeWire, SoulReport, Status, ToolConfirmRequest,
        ToolPolicyOverrideWire, ToolTierWire, ToolsSettings, TurnPhase, VoiceBackend, VoiceState,
        WakePhrasesSettings,
    };

    fn assert_round_trip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).expect("encode");
        assert!(
            !json.contains('\n'),
            "one message must stay on one line: {json}"
        );
        let decoded: T = serde_json::from_str(&json).expect("decode");
        assert_eq!(&decoded, value);
    }

    fn status() -> Status {
        Status {
            state: VoiceState::Sleep,
            turn_phase: TurnPhase::Idle,
            capture_running: true,
            capture_level: None,
            mic_muted: false,
            soul_reload_pending: false,
            soul: Some(SoulReport {
                ok: true,
                reason: None,
            }),
            setup: None,
            detail: Some("booted in sleep".to_owned()),
            build: None,
            backend: VoiceBackend::Local,
            xai_signed_in: false,
            xai_voice: "eve".to_owned(),
            soul_dir: Some("/home/user/.config/softwake/soul".to_owned()),
            barge_in: Some(BargeInSettings::default()),
            phrases: Some(WakePhrasesSettings::default()),
            tools: Some(ToolsSettings::default()),
            pending_confirm: None,
            cascaded_settings: None,
            provider_keys: None,
        }
    }

    #[test]
    fn commands_round_trip_as_snake_case_strings() {
        for command in [
            Command::GetStatus,
            Command::SubscribeEvents,
            Command::WakeFromUi,
            Command::Sleep,
            Command::Hibernate,
            Command::UiResume,
            Command::ReloadSoul,
            Command::GetSetupStatus,
            Command::SendTextTurn,
        ] {
            let message = ClientMessage::Request { id: 7, command };
            assert_round_trip(&message);
            let json = serde_json::to_string(&message).expect("encode");
            assert!(json.contains(&format!("\"command\":\"{}\"", command.as_str())));
        }
        assert_round_trip(&ClientMessage::SetMicMute { id: 8, muted: true });
        assert_round_trip(&ClientMessage::SendTextTurn {
            id: 9,
            text: "Hello Softwake".to_owned(),
        });
        let set_backend = ClientMessage::SetBackend {
            id: 10,
            backend: VoiceBackend::XaiS2s,
            voice: Some("ara".to_owned()),
        };
        assert_round_trip(&set_backend);
        let encoded = serde_json::to_string(&set_backend).expect("encode");
        assert!(encoded.contains("\"backend\":\"xai-s2s\""));

        let set_barge_in = ClientMessage::SetBargeIn {
            id: 11,
            barge_in: BargeInSettings {
                enabled: false,
                hold_ms: 250,
                min_rms: 0.02,
                vad_threshold: 0.7,
                aec_delay_ms: Some(45),
            },
        };
        assert_round_trip(&set_barge_in);
        let encoded_barge = serde_json::to_string(&set_barge_in).expect("encode");
        assert!(encoded_barge.contains("\"type\":\"set_barge_in\""));

        let set_phrases = ClientMessage::SetPhrases {
            id: 12,
            phrases: WakePhrasesSettings {
                wake: vec!["hey nova".to_owned()],
                sleep: vec!["nova sleep".to_owned()],
                hibernate: vec![],
            },
        };
        assert_round_trip(&set_phrases);
        let encoded_phrases = serde_json::to_string(&set_phrases).expect("encode");
        assert!(encoded_phrases.contains("\"type\":\"set_phrases\""));

        let respond_confirm = ClientMessage::RespondToolConfirm {
            id: 13,
            call_id: "call-42".to_owned(),
            approved: true,
            always_allow: true,
        };
        assert_round_trip(&respond_confirm);
        let encoded_confirm = serde_json::to_string(&respond_confirm).expect("encode");
        assert!(encoded_confirm.contains("\"type\":\"respond_tool_confirm\""));
        assert!(encoded_confirm.contains("\"always_allow\":true"));

        let set_tools = ClientMessage::SetToolsSettings {
            id: 14,
            tools: ToolsSettings {
                enabled: true,
                confirm_timeout_secs: 30,
                screen_capture_enabled: true,
                vision_provider: "local".to_owned(),
                vision_xai_model: "grok-2-vision-1212".to_owned(),
                vision_gemini_model: Some("gemini-4-neon".to_owned()),
                vision_gemini_configured: Some(true),
                vision_local_endpoint: Some("http://127.0.0.1:8080/v1/chat/completions".to_owned()),
                vision_local_model: Some("qwen2.5-vl".to_owned()),
                orca_enabled: false,
                orca_environment: Some("prod".to_owned()),
                mcp_servers: vec![McpServerSummary {
                    id: "fs".to_owned(),
                    enabled: true,
                    transport: "stdio".to_owned(),
                    default_tier: ToolTierWire::ConfirmRequired,
                }],
                per_tool_overrides: Some(BTreeMap::from([
                    ("open_url".to_owned(), ToolPolicyOverrideWire::ReadOnly),
                    ("launch_app".to_owned(), ToolPolicyOverrideWire::Disabled),
                ])),
                allow_all_standard_tools: Some(true),
                shell_enabled: Some(true),
                shell_mode: Some(ShellModeWire::TaintAwareYolo),
                reset_yolo_on_sleep: Some(false),
                shell_timeout_secs: Some(45),
            },
        };
        assert_round_trip(&set_tools);
        let encoded_tools = serde_json::to_string(&set_tools).expect("encode");
        assert!(encoded_tools.contains("\"type\":\"set_tools_settings\""));
        assert!(encoded_tools.contains("\"shell_mode\":\"taint_aware_yolo\""));
        assert!(encoded_tools.contains("\"open_url\":\"read_only\""));
    }

    #[test]
    fn daemon_events_round_trip() {
        let events = [
            DaemonEvent::StateChanged {
                state: VoiceState::Awake,
                turn_phase: TurnPhase::Listening,
                mic_muted: false,
                soul_ready: true,
                capture_running: true,
                detail: Some("sleep -> awake".to_owned()),
                backend: VoiceBackend::XaiS2s,
                xai_signed_in: true,
                xai_voice: "eve".to_owned(),
            },
            DaemonEvent::AudioLevel {
                rms: 0.25,
                speech_active: true,
            },
            DaemonEvent::WakeDetected {
                phrase: "hey softwake".to_owned(),
                score: 0.42,
            },
            DaemonEvent::SleepDetected {
                phrase: "softwake sleep".to_owned(),
                score: 0.39,
            },
            DaemonEvent::TurnPhaseChanged {
                phase: TurnPhase::Speaking,
            },
            DaemonEvent::Transcript {
                text: "what time is it".to_owned(),
            },
            DaemonEvent::AssistantDelta {
                text: "It is ".to_owned(),
            },
            DaemonEvent::TurnCompleted {
                reply: "It is noon.".to_owned(),
            },
            DaemonEvent::BargeIn,
            DaemonEvent::SettingsChanged {
                barge_in: BargeInSettings {
                    enabled: true,
                    hold_ms: 200,
                    min_rms: 0.015,
                    vad_threshold: 0.65,
                    aec_delay_ms: Some(30),
                },
                phrases: WakePhrasesSettings {
                    wake: vec!["hey nova".to_owned()],
                    sleep: vec!["go to sleep".to_owned()],
                    hibernate: vec!["softwake hibernate".to_owned()],
                },
            },
            DaemonEvent::ToolConfirmRequested {
                call_id: "call-1".to_owned(),
                tool_name: "open_url".to_owned(),
                summary: "Open https://example.com".to_owned(),
                timeout_ms: 20_000,
                allow_always_allowed: true,
                taint_reason: Some("External data read in this awake session".to_owned()),
            },
            DaemonEvent::ToolConfirmResolved {
                call_id: "call-1".to_owned(),
                approved: true,
                reason: "approved".to_owned(),
            },
            DaemonEvent::ToolExecutionStarted {
                call_id: "call-1".to_owned(),
                tool_name: "open_url".to_owned(),
                tier: ToolTierWire::ConfirmRequired,
                command_preview: Some("https://example.com".to_owned()),
                args_detail: Some("{\n  \"url\": \"https://example.com\"\n}".to_owned()),
            },
            DaemonEvent::ToolExecutionFinished {
                call_id: "call-1".to_owned(),
                tool_name: "open_url".to_owned(),
                ok: true,
                summary: "Opened URL".to_owned(),
                output_detail: Some("Opened https://example.com".to_owned()),
                exit_code: None,
                duration_ms: Some(42),
            },
            DaemonEvent::ScreenCaptureIndicator {
                active: true,
                detail: Some("Capturing screen".to_owned()),
            },
            DaemonEvent::ToolsSettingsChanged {
                tools: ToolsSettings::default(),
            },
            DaemonEvent::Error {
                message: "llm unreachable".to_owned(),
            },
        ];

        for event in events {
            assert_round_trip(&ServerMessage::Event { body: event });
        }
    }

    #[test]
    fn setup_status_and_responses_round_trip() {
        let setup = SetupStatus {
            ready: false,
            soul_ready: true,
            soul_reason: None,
            data_dir: "/home/user/.local/share/softwake".to_owned(),
            soul_dir: "/home/user/.config/softwake/soul".to_owned(),
            models: vec![ModelCheckStatus {
                id: "silero-vad-v5".to_owned(),
                name: "Silero VAD v5".to_owned(),
                stage: "vad".to_owned(),
                installed: false,
                path: "/home/user/.local/share/softwake/vad".to_owned(),
                missing_files: vec!["silero_vad.onnx".to_owned()],
            }],
            missing_models: vec!["Silero VAD v5".to_owned()],
            llm_endpoint: "http://127.0.0.1:8080".to_owned(),
        };
        let mut st = status();
        st.setup = Some(setup);
        let ok = ServerMessage::Response {
            id: 3,
            body: ResponseBody::ok(st),
        };
        assert_round_trip(&ok);

        let rejected = ServerMessage::Response {
            id: 4,
            body: ResponseBody::Err {
                error: IpcError::IllegalTransition {
                    from: VoiceState::Sleep,
                    command: Command::Sleep,
                    reason: "already asleep".to_owned(),
                },
            },
        };
        assert_round_trip(&rejected);
    }

    #[test]
    fn unknown_spellings_are_rejected() {
        assert!(serde_json::from_str::<Command>("\"GetStatus\"").is_err());
        assert!(serde_json::from_str::<VoiceState>("\"Sleep\"").is_err());
        assert!(serde_json::from_str::<TurnPhase>("\"Speaking\"").is_err());
        assert_eq!(PROTOCOL_VERSION, 1);
    }

    #[test]
    fn omitted_optional_fields_decode_as_defaults() {
        let decoded: Status = serde_json::from_str(
            r#"{"state":"awake","capture_running":true,"soul_reload_pending":false}"#,
        )
        .expect("status");
        assert_eq!(decoded.state, VoiceState::Awake);
        assert_eq!(decoded.turn_phase, TurnPhase::Idle);
        assert!(decoded.detail.is_none());
        assert!(decoded.setup.is_none());
        assert!(!decoded.mic_muted);
        assert_eq!(decoded.backend, VoiceBackend::Local);
        assert!(!decoded.xai_signed_in);
        assert_eq!(decoded.xai_voice, "eve");
        assert!(decoded.soul_dir.is_none());
        assert!(decoded.barge_in.is_none());
        assert!(decoded.phrases.is_none());
        assert!(decoded.tools.is_none());
        assert!(decoded.pending_confirm.is_none());

        // Partial settings structs also decode cleanly with defaults.
        let partial_barge: BargeInSettings =
            serde_json::from_str(r#"{"hold_ms":250}"#).expect("partial barge_in");
        assert!(partial_barge.enabled);
        assert_eq!(partial_barge.hold_ms, 250);
        assert!((partial_barge.min_rms - 0.015).abs() < 1e-6);
        assert!((partial_barge.vad_threshold - 0.65).abs() < 1e-6);
        assert_eq!(partial_barge.aec_delay_ms, None);

        let partial_phrases: WakePhrasesSettings =
            serde_json::from_str(r#"{"wake":["hey nova"]}"#).expect("partial phrases");
        assert_eq!(partial_phrases.wake, vec!["hey nova"]);
        assert_eq!(partial_phrases.sleep, vec!["softwake sleep", "go to sleep"]);
        assert_eq!(partial_phrases.hibernate, vec!["softwake hibernate"]);

        let partial_tools: ToolsSettings =
            serde_json::from_str(r#"{"confirm_timeout_secs":35}"#).expect("partial tools");
        assert!(partial_tools.enabled);
        assert_eq!(partial_tools.confirm_timeout_secs, 35);
        assert!(!partial_tools.screen_capture_enabled);
        assert_eq!(partial_tools.vision_provider, "auto");
        assert_eq!(partial_tools.vision_xai_model, "grok-2-vision-1212");
        assert!(partial_tools.vision_gemini_model.is_none());
        assert!(partial_tools.vision_gemini_configured.is_none());
        assert!(partial_tools.orca_enabled);
        assert_eq!(partial_tools.mcp_servers, Vec::<McpServerSummary>::new());
        assert!(partial_tools.per_tool_overrides.is_none());
        assert!(partial_tools.allow_all_standard_tools.is_none());
        assert!(partial_tools.shell_enabled.is_none());
        assert!(partial_tools.shell_mode.is_none());
        assert!(partial_tools.reset_yolo_on_sleep.is_none());
        assert!(partial_tools.shell_timeout_secs.is_none());

        let confirm_req = ToolConfirmRequest {
            call_id: "c9".to_owned(),
            tool_name: "clipboard_write".to_owned(),
            summary: "Write clipboard".to_owned(),
            timeout_ms: 20_000,
            allow_always_allowed: true,
            taint_reason: None,
        };
        assert_round_trip(&confirm_req);
        let mut st = status();
        st.pending_confirm = Some(confirm_req);
        assert_round_trip(&st);
    }

    #[test]
    fn legacy_phase25_tool_confirm_and_policy_wire_defaults() {
        // Legacy ToolConfirmRequest, ToolConfirmRequested, and RespondToolConfirm JSON without new fields decode fail-closed.
        let legacy_req: ToolConfirmRequest = serde_json::from_str(
            r#"{"call_id":"c-old","tool_name":"open_url","summary":"Open","timeout_ms":5000}"#,
        )
        .expect("legacy ToolConfirmRequest");
        assert!(!legacy_req.allow_always_allowed);
        assert_eq!(legacy_req.taint_reason, None);

        let legacy_ev: DaemonEvent = serde_json::from_str(
            r#"{"event":"tool_confirm_requested","call_id":"c-old","tool_name":"open_url","summary":"Open","timeout_ms":5000}"#,
        )
        .expect("legacy ToolConfirmRequested");
        assert_eq!(
            legacy_ev,
            DaemonEvent::ToolConfirmRequested {
                call_id: "c-old".to_owned(),
                tool_name: "open_url".to_owned(),
                summary: "Open".to_owned(),
                timeout_ms: 5000,
                allow_always_allowed: false,
                taint_reason: None,
            }
        );

        let legacy_resp: ClientMessage = serde_json::from_str(
            r#"{"type":"respond_tool_confirm","id":5,"call_id":"c-old","approved":true}"#,
        )
        .expect("legacy RespondToolConfirm");
        assert_eq!(
            legacy_resp,
            ClientMessage::RespondToolConfirm {
                id: 5,
                call_id: "c-old".to_owned(),
                approved: true,
                always_allow: false,
            }
        );

        for mode in [
            ShellModeWire::Ask,
            ShellModeWire::TaintAwareYolo,
            ShellModeWire::FullYolo,
        ] {
            assert_round_trip(&mode);
        }
        for ov in [
            ToolPolicyOverrideWire::ReadOnly,
            ToolPolicyOverrideWire::ConfirmRequired,
            ToolPolicyOverrideWire::Disabled,
        ] {
            assert_round_trip(&ov);
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cascaded_ipc_v1_round_trip_legacy_compat_and_secret_redaction() {
        assert_eq!(PROTOCOL_VERSION, 1);

        // VoiceBackend::Cascaded spelling and parsing.
        assert_eq!(VoiceBackend::Cascaded.as_str(), "cascaded");
        assert_eq!(
            VoiceBackend::parse("cascaded"),
            Some(VoiceBackend::Cascaded)
        );
        assert_eq!(
            VoiceBackend::parse("CASCADED"),
            Some(VoiceBackend::Cascaded)
        );
        assert_round_trip(&VoiceBackend::Cascaded);
        assert_eq!(
            serde_json::to_string(&VoiceBackend::Cascaded).expect("ser backend"),
            "\"cascaded\""
        );

        // Default CascadedSettings is Hybrid preset.
        let defaults = CascadedSettings::default();
        assert_eq!(defaults.stt_provider, "local-moonshine");
        assert_eq!(defaults.llm_provider, "xai");
        assert_eq!(defaults.tts_provider, "local-kokoro");
        assert!(defaults.allow_thinking_barge_in);
        assert!(defaults.stt_model.is_none());
        assert!(defaults.llm_model.is_none());
        assert!(defaults.tts_voice.is_none());
        assert_round_trip(&defaults);

        // Partial CascadedSettings decodes missing fields to Hybrid defaults.
        let partial: CascadedSettings =
            serde_json::from_str(r#"{"llm_provider":"gemini","allow_thinking_barge_in":false}"#)
                .expect("partial cascaded");
        assert_eq!(partial.stt_provider, "local-moonshine");
        assert_eq!(partial.llm_provider, "gemini");
        assert_eq!(partial.tts_provider, "local-kokoro");
        assert!(!partial.allow_thinking_barge_in);

        // Legacy Status JSON without cascaded_settings or provider_keys still decodes cleanly.
        let legacy: Status = serde_json::from_str(
            r#"{"state":"sleep","capture_running":true,"soul_reload_pending":false}"#,
        )
        .expect("legacy status");
        assert!(legacy.cascaded_settings.is_none());
        assert!(legacy.provider_keys.is_none());

        // New ClientMessage variants round-trip cleanly.
        let set_cascaded = ClientMessage::SetCascadedSettings {
            id: 21,
            settings: CascadedSettings {
                stt_provider: "deepgram".to_owned(),
                stt_model: Some("nova-3".to_owned()),
                stt_base_url: None,
                stt_language: Some("en".to_owned()),
                llm_provider: "anthropic".to_owned(),
                llm_model: Some("claude-sonnet-4-5".to_owned()),
                llm_base_url: None,
                tts_provider: "elevenlabs".to_owned(),
                tts_model: Some("eleven_flash_v2_5".to_owned()),
                tts_voice: Some("JBFqnCBsd6RMkjVDRZzb".to_owned()),
                tts_base_url: None,
                allow_thinking_barge_in: true,
            },
        };
        assert_round_trip(&set_cascaded);
        assert_round_trip(&ClientMessage::GetProviderKeyStatuses { id: 22 });
        assert_round_trip(&ClientMessage::RemoveProviderKey {
            id: 24,
            provider: "deepgram".to_owned(),
        });

        // CRITICAL: SetProviderKey Debug formatting MUST NEVER expose secret bytes.
        let secret = "sk-live-super-secret-value-99887766";
        let set_key = ClientMessage::SetProviderKey {
            id: 23,
            provider: "openai".to_owned(),
            api_key: secret.to_owned(),
        };
        assert_round_trip(&set_key);
        let debug_str = format!("{set_key:?}");
        assert!(
            !debug_str.contains(secret),
            "SetProviderKey Debug leaked secret: {debug_str}"
        );
        assert!(
            debug_str.contains("<redacted>"),
            "SetProviderKey Debug should redact api_key: {debug_str}"
        );

        // New DaemonEvent variants round-trip and never carry secrets.
        let statuses = vec![
            ProviderKeyStatusDto {
                provider: "openai".to_owned(),
                configured: true,
                source: "file".to_owned(),
            },
            ProviderKeyStatusDto {
                provider: "xai".to_owned(),
                configured: true,
                source: "oauth".to_owned(),
            },
            ProviderKeyStatusDto {
                provider: "deepgram".to_owned(),
                configured: false,
                source: "none".to_owned(),
            },
        ];
        assert_round_trip(&ServerMessage::Event {
            body: DaemonEvent::CascadedSettingsChanged {
                settings: defaults.clone(),
            },
        });
        assert_round_trip(&ServerMessage::Event {
            body: DaemonEvent::ProviderKeysChanged {
                statuses: statuses.clone(),
            },
        });

        let mut st = status();
        st.backend = VoiceBackend::Cascaded;
        st.cascaded_settings = Some(defaults);
        st.provider_keys = Some(statuses);
        assert_round_trip(&st);
        let encoded_st = serde_json::to_string(&st).expect("encode status");
        assert!(!encoded_st.contains(secret));
    }

    #[test]
    fn legacy_tool_execution_events_decode_without_new_detail_fields() {
        assert_eq!(PROTOCOL_VERSION, 1);

        let legacy_started = r#"{"type":"event","body":{"event":"tool_execution_started","call_id":"call-9","tool_name":"run_shell","tier":"confirm_required"}}"#;
        let decoded_started: ServerMessage =
            serde_json::from_str(legacy_started).expect("decode legacy started");
        assert_eq!(
            decoded_started,
            ServerMessage::Event {
                body: DaemonEvent::ToolExecutionStarted {
                    call_id: "call-9".to_owned(),
                    tool_name: "run_shell".to_owned(),
                    tier: ToolTierWire::ConfirmRequired,
                    command_preview: None,
                    args_detail: None,
                },
            }
        );

        let legacy_finished = r#"{"type":"event","body":{"event":"tool_execution_finished","call_id":"call-9","tool_name":"run_shell","ok":true,"summary":"Shell command exited with code 0"}}"#;
        let decoded_finished: ServerMessage =
            serde_json::from_str(legacy_finished).expect("decode legacy finished");
        assert_eq!(
            decoded_finished,
            ServerMessage::Event {
                body: DaemonEvent::ToolExecutionFinished {
                    call_id: "call-9".to_owned(),
                    tool_name: "run_shell".to_owned(),
                    ok: true,
                    summary: "Shell command exited with code 0".to_owned(),
                    output_detail: None,
                    exit_code: None,
                    duration_ms: None,
                },
            }
        );

        // Optional None fields must be omitted on serialization for clean backward compatibility.
        let encoded_started = serde_json::to_string(&decoded_started).expect("encode");
        assert!(!encoded_started.contains("command_preview"));
        assert!(!encoded_started.contains("args_detail"));
        let encoded_finished = serde_json::to_string(&decoded_finished).expect("encode");
        assert!(!encoded_finished.contains("output_detail"));
        assert!(!encoded_finished.contains("exit_code"));
        assert!(!encoded_finished.contains("duration_ms"));
    }
}
