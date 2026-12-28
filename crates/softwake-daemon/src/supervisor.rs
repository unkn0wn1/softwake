//! Supervisor / State Actor Thread (`supervisor`).
//!
//! Sole owner of [`softwake_state::Machine`], the validated four-file soul pack,
//! active [`TurnPhase`], and connected push-event IPC subscribers.
//!
//! Zero `Mutex<Runtime>`: IPC handlers, the real-time audio thread, and the
//! conversation worker thread communicate exclusively via bounded `mpsc` channels.
//!
//! Strict boot invariant: ALWAYS boots in [`VoiceState::Sleep`] with zero
//! network calls.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use softwake_audio::{AudioDuplex, Earcon, PlaybackControl};
use softwake_ipc::{
    BargeInSettings, CascadedSettings, Command, DaemonEvent, IpcError, ServerMessage, SetupStatus,
    SoulReport, Status, ToolConfirmRequest, ToolTierWire, ToolsSettings, TurnPhase, VoiceBackend,
    VoiceState as IpcVoiceState, WakePhrasesSettings,
};
use softwake_soul::{SoulDir, SoulPack, SoulStatus};
use softwake_state::{
    CooldownConfig, Effect, Event as StateEvent, Machine, StateError, VoiceState,
};
use softwake_tools::{
    ConfirmOutcome, PendingConfirmInfo, ToolPolicyOverride, compose_instructions, is_shell_tool,
    parse_confirmation_utterance,
};
use softwake_voice::{
    ProviderKeyId, TurnDetector, TurnEvent, VoiceError, XAI_S2S_DEFAULT_SPEED,
    XAI_S2S_DEFAULT_VOICE, XAI_S2S_INSTRUCTIONS_MAX_CHARS, XAI_S2S_MODEL_DEFAULT, clamp_s2s_speed,
    remove_key, set_key, validate_xai_voice,
};
use softwake_wake::{DefaultPhrases, SleepGate, VadEngine, WakeDetector};

use crate::audio_loop::{BargeInConfig, spawn_audio_loop};
use crate::audio_sink::{ActiveCancel, AudioControl, AwakeAudioMode, PlaybackAudioSink};
use crate::build_stamp;
use crate::cascaded::{ProviderKeyStoreConfig, validate_cascaded_credentials};
use crate::config::{
    PersistedBargeInConfig, PersistedCascadedConfig, PersistedPhrasesConfig, PersistedToolsConfig,
    USER_CONFIG_VERSION, UserConfig, save_to, validate_barge_in, validate_cascaded,
    validate_phrases, validate_tools,
};
use crate::s2s_bridge::{LiveS2sProvider, S2sBridgeEvent, S2sProvider, S2sSessionConfig};
use crate::serve::{build_barge_in_vad, build_wake_detector_strict};
use crate::setup::{DEFAULT_LLM_URL, check_setup_status};
use crate::tools_runtime::{ToolsBackends, ToolsRuntime};
use crate::worker::{ConfirmationTranscriber, DaemonConversationEngine, WorkerCmd, spawn_worker};

/// Factory invoked off the audio thread to rebuild the KWS [`WakeDetector`]
/// when wake, sleep, or hibernate phrases change at runtime.
pub type WakeDetectorFactory = Arc<
    dyn Fn(&Path, &DefaultPhrases) -> Result<Option<Box<dyn WakeDetector + Send>>, String>
        + Send
        + Sync,
>;

const SUPERVISOR_CHANNEL_CAP: usize = 512;
const AUDIO_CHANNEL_CAP: usize = 256;
const WORKER_CHANNEL_CAP: usize = 64;
const S2S_MIC_STREAM_CAP: usize = 64;
const CONFIRM_PCM_CHANNEL_CAP: usize = 8;
const SHUTDOWN_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// Configuration for the Supervisor actor.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Four-file soul pack directory.
    pub soul_dir: SoulDir,
    /// Root model data directory inspected by `GetSetupStatus`.
    pub data_dir: PathBuf,
    /// Configured local LLM base URL reported by `GetSetupStatus`.
    pub llm_endpoint: String,
    /// Phrase cooldown durations (default 800 ms post-wake / post-sleep).
    pub cooldowns: CooldownConfig,
    /// Initial awake voice backend (`local`, `cascaded`, or `xai-s2s`).
    pub backend: VoiceBackend,
    /// Configured xAI S2S voice name (`eve`, `ara`, `leo`, `rex`, `sal`).
    pub xai_voice: String,
    /// Configured xAI S2S speech speed (`0.7..=1.5`).
    pub xai_speed: f64,
    /// Configured xAI realtime model ID (default `"grok-voice-latest"`).
    pub xai_model: String,
    /// Playback barge-in gating, echo tail, and optional manual AEC3 delay config.
    pub barge_in: BargeInConfig,
    /// Validated wake, sleep, and hibernate phrases active in `SleepGate`.
    pub phrases: DefaultPhrases,
    /// Guarded Phase 2 tools, Orca bridge, allowlisted apps, MCP, and vision config.
    pub tools: PersistedToolsConfig,
    /// Modular cascaded voice pipeline configuration (`Listen` / `Think` / `Speak`).
    pub cascaded: PersistedCascadedConfig,
    /// Provider API key store paths and env lookup hook (zero secrets).
    pub key_store: ProviderKeyStoreConfig,
    /// Optional path to `config.json` for persisting live IPC setting updates.
    pub config_path: Option<PathBuf>,
}

impl SupervisorConfig {
    /// Construct a default configuration using XDG / `AppData` model directories.
    #[must_use]
    pub fn with_defaults(soul_dir: SoulDir) -> Self {
        Self {
            soul_dir,
            data_dir: softwake_wake::softwake_data_dir(),
            llm_endpoint: DEFAULT_LLM_URL.to_owned(),
            cooldowns: CooldownConfig::default(),
            backend: VoiceBackend::Local,
            xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
            xai_speed: XAI_S2S_DEFAULT_SPEED,
            xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
            barge_in: BargeInConfig::default(),
            phrases: DefaultPhrases::default(),
            tools: PersistedToolsConfig::default(),
            cascaded: PersistedCascadedConfig::default(),
            key_store: ProviderKeyStoreConfig::default(),
            config_path: None,
        }
    }
}

/// Messages processed sequentially by the Supervisor actor thread.
pub enum SupervisorMsg {
    /// IPC client command (`GetStatus`, `WakeFromUi`, `Sleep`, `Hibernate`, etc.).
    ClientCommand {
        /// Command to apply.
        command: Command,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client mic mute toggle.
    SetMicMute {
        /// `true` mutes mic listening.
        muted: bool,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client typed text turn (`SendTextTurn`).
    SendTextTurn {
        /// User message text.
        text: String,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client backend switch (`SetBackend`).
    SetBackend {
        /// Target awake voice backend (`local` or `xai-s2s`).
        backend: VoiceBackend,
        /// Optional xAI voice name.
        voice: Option<String>,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client live barge-in settings update (`SetBargeIn`).
    SetBargeIn {
        /// Requested playback barge-in settings.
        barge_in: BargeInSettings,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client live wake/sleep/hibernate phrase update (`SetPhrases`).
    SetPhrases {
        /// Requested phrase lists.
        phrases: WakePhrasesSettings,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client response to a pending Tier 2 tool confirmation (`RespondToolConfirm`).
    RespondToolConfirm {
        /// Tool call identifier being approved or denied.
        call_id: String,
        /// `true` to approve execution; `false` to deny.
        approved: bool,
        /// Optional `"Always allow"` persistence flag (only permitted when `approved == true`,
        /// non-shell tool, and untainted confirmation).
        always_allow: bool,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client live tools settings update (`SetToolsSettings`).
    SetToolsSettings {
        /// Requested editable tools settings.
        tools: ToolsSettings,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client live cascaded voice settings update (`SetCascadedSettings`).
    SetCascadedSettings {
        /// Requested cascaded pipeline settings.
        settings: CascadedSettings,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client read-only provider credential status query (`GetProviderKeyStatuses`).
    GetProviderKeyStatuses {
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client save cloud provider API key (`SetProviderKey`).
    SetProviderKey {
        /// Provider identifier.
        provider: String,
        /// Secret API key (never logged or echoed).
        api_key: String,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// IPC client remove saved cloud provider API key (`RemoveProviderKey`).
    RemoveProviderKey {
        /// Provider identifier.
        provider: String,
        /// One-shot reply channel.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// Guarded tool runtime registered a pending Tier 2 confirmation request.
    ToolConfirmRequested(PendingConfirmInfo),
    /// Guarded tool runtime resolved a pending Tier 2 confirmation request.
    ToolConfirmResolved {
        /// Unique tool call identifier.
        call_id: String,
        /// Registered tool name.
        tool_name: String,
        /// Final fail-closed outcome.
        outcome: ConfirmOutcome,
    },
    /// Guarded tool execution started while `Awake`.
    ToolExecutionStarted {
        /// Unique tool call identifier.
        call_id: String,
        /// Registered tool name.
        tool_name: String,
        /// Effective execution tier.
        tier: ToolTierWire,
        /// Optional single-line scrubbed preview (`<= 160` bytes).
        command_preview: Option<String>,
        /// Optional scrubbed arguments/command detail (`<= 4 KiB`).
        args_detail: Option<String>,
    },
    /// Guarded tool execution completed.
    ToolExecutionFinished {
        /// Unique tool call identifier.
        call_id: String,
        /// Registered tool name.
        tool_name: String,
        /// Whether the tool succeeded.
        ok: bool,
        /// Concise result summary.
        summary: String,
        /// Optional scrubbed bounded output detail (`<= 16 KiB`).
        output_detail: Option<String>,
        /// Optional process exit code (`run_shell`).
        exit_code: Option<i32>,
        /// Optional execution duration in milliseconds.
        duration_ms: Option<u64>,
    },
    /// On-demand single-frame screen capture UI indicator update.
    ScreenCaptureIndicator {
        /// `true` while capturing; `false` when complete.
        active: bool,
        /// Optional capture detail text.
        detail: Option<String>,
    },
    /// Spoken confirmation utterance transcribed by the side-channel STT helper.
    ConfirmUtteranceTranscript(String),
    /// Register an IPC client's push-event writer channel.
    Subscribe {
        /// Unique per-connection client ID.
        client_id: u64,
        /// Bounded writer channel for push [`ServerMessage::Event`] frames.
        tx: SyncSender<ServerMessage>,
        /// One-shot reply carrying the current [`Status`] snapshot.
        reply: SyncSender<Result<Status, IpcError>>,
    },
    /// Unregister an IPC client when its connection closes.
    Unsubscribe {
        /// Client ID to remove.
        client_id: u64,
    },
    /// Throttled (~18 Hz) RMS level + VAD flag from the audio thread.
    AudioLevel {
        /// Peak-normalized RMS amplitude.
        rms: f32,
        /// Whether Sleep Gate VAD currently sees speech.
        speech_active: bool,
    },
    /// Wake phrase detected by `SleepGate`.
    WakePhrase {
        /// Matched phrase text.
        phrase: String,
        /// Confidence / trigger score.
        score: f32,
    },
    /// Sleep phrase detected by `SleepGate`.
    SleepPhrase {
        /// Matched phrase text.
        phrase: String,
        /// Confidence / trigger score.
        score: f32,
    },
    /// Hibernate phrase detected by `SleepGate`.
    HibernatePhrase {
        /// Matched phrase text.
        phrase: String,
        /// Confidence / trigger score.
        score: f32,
    },
    /// AEC-clean barge-in detected and flushed by the audio thread.
    BargeIn {
        /// New playback generation counter after flush.
        generation: u64,
    },
    /// Finalized awake user utterance ready for STT -> LLM -> TTS.
    UtteranceFinalized {
        /// 16 kHz mono `f32` utterance audio.
        pcm: Vec<f32>,
    },
    /// Audio thread reports buffered TTS playback finished draining.
    PlaybackDrained,
    /// Non-fatal audio capture error reported by the audio thread.
    AudioError(String),
    /// Incremental turn event emitted by the conversation worker.
    WorkerEvent {
        /// Turn sequence ID for stale-event filtering.
        turn_id: u64,
        /// Event payload.
        event: TurnEvent,
    },
    /// Worker finished a turn whose STT transcript was empty.
    WorkerEmptyTranscript {
        /// Turn sequence ID.
        turn_id: u64,
    },
    /// Worker encountered a backend error during a turn.
    WorkerError {
        /// Turn sequence ID.
        turn_id: u64,
        /// Human-readable error detail.
        message: String,
    },
    /// Event emitted by an active awake xAI S2S session thread.
    S2sEvent {
        /// Monotonic S2S session sequence ID for stale-event filtering.
        session_id: u64,
        /// Bridge event payload.
        event: S2sBridgeEvent,
    },
    /// Deterministic clock advance helper for unit/integration tests.
    AdvanceClock(Duration),
    /// Shut down supervisor, audio thread, and worker thread cleanly.
    Shutdown,
}

/// Cloneable, non-blocking handle for sending commands and subscribing to events
/// on a running [`ActorDaemon`].
#[derive(Debug, Clone)]
pub struct DaemonHandle {
    tx: SyncSender<SupervisorMsg>,
}

impl DaemonHandle {
    /// Apply one [`Command`] synchronously against the Supervisor actor.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the command is rejected or the daemon is stopped.
    pub fn command(&self, command: Command) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::ClientCommand {
                command,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Toggle microphone mute.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the supervisor is stopped.
    pub fn set_mic_mute(&self, muted: bool) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SetMicMute {
                muted,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Submit a typed text turn while awake.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if not awake, empty text, or daemon stopped.
    pub fn send_text_turn(&self, text: String) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SendTextTurn {
                text,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Switch the active awake voice backend (`local` or `xai-s2s`) and optional xAI voice.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the voice name is invalid or the daemon is stopped.
    pub fn set_backend(
        &self,
        backend: VoiceBackend,
        voice: Option<String>,
    ) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SetBackend {
                backend,
                voice,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Update playback barge-in settings live and persist them to `config.json`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if validation fails, persistence fails, or the daemon is stopped.
    pub fn set_barge_in(&self, barge_in: BargeInSettings) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SetBargeIn {
                barge_in,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Validate, hot-reload KWS, and persist wake/sleep/hibernate phrases.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if validation or detector build fails, persistence fails, or the daemon is stopped.
    pub fn set_phrases(&self, phrases: WakePhrasesSettings) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SetPhrases {
                phrases,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Approve or deny a pending Tier 2 tool confirmation request.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the supervisor is stopped or the response is rejected.
    pub fn respond_tool_confirm(
        &self,
        call_id: String,
        approved: bool,
    ) -> Result<Status, IpcError> {
        self.respond_tool_confirm_with_options(call_id, approved, false)
    }

    /// Approve or deny a pending Tier 2 tool confirmation request, optionally
    /// persisting an `"Always allow"` (`read_only`) per-tool override.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if `"Always allow"` is rejected, persistence fails,
    /// or the supervisor is stopped.
    pub fn respond_tool_confirm_with_options(
        &self,
        call_id: String,
        approved: bool,
        always_allow: bool,
    ) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::RespondToolConfirm {
                call_id,
                approved,
                always_allow,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Merge, validate, apply live, and persist editable tools settings to `config.json`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if validation fails, persistence fails, or the daemon is stopped.
    pub fn set_tools_settings(&self, tools: ToolsSettings) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SetToolsSettings {
                tools,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Validate, persist, and (when Cascaded is active) hot-swap cascaded voice settings.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if validation, credential check, persistence, or worker reconfigure fails.
    pub fn set_cascaded_settings(&self, settings: CascadedSettings) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SetCascadedSettings {
                settings,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Query read-only credential readiness statuses for all supported cloud providers.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the supervisor is stopped.
    pub fn get_provider_key_statuses(&self) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::GetProviderKeyStatuses { reply: reply_tx })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Validate and atomically save a cloud provider API key to `0600` `provider-keys.json`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if provider ID or key is invalid, persistence fails, or daemon stopped.
    pub fn set_provider_key(&self, provider: String, api_key: String) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::SetProviderKey {
                provider,
                api_key,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Remove a saved cloud provider API key from `provider-keys.json`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if provider ID is invalid, persistence fails, or daemon stopped.
    pub fn remove_provider_key(&self, provider: String) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::RemoveProviderKey {
                provider,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Register a push-event subscriber channel for `client_id`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the supervisor is stopped.
    pub fn subscribe(
        &self,
        client_id: u64,
        writer_tx: SyncSender<ServerMessage>,
    ) -> Result<Status, IpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(SupervisorMsg::Subscribe {
                client_id,
                tx: writer_tx,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::io("daemon supervisor stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| IpcError::io("daemon supervisor closed reply channel"))?
    }

    /// Remove a disconnected push-event subscriber.
    pub fn unsubscribe(&self, client_id: u64) {
        let _ = self.tx.try_send(SupervisorMsg::Unsubscribe { client_id });
    }

    /// Advance the state machine's phrase-cooldown clock (for deterministic tests).
    pub fn advance_clock(&self, elapsed: Duration) {
        let _ = self.tx.send(SupervisorMsg::AdvanceClock(elapsed));
    }

    /// Trigger a clean actor shutdown.
    pub fn request_shutdown(&self) {
        let _ = self.tx.send(SupervisorMsg::Shutdown);
    }
}

/// Running actor daemon (`audio_loop`, `supervisor`, `worker`, plus optional `confirm-stt`).
pub struct ActorDaemon {
    handle: DaemonHandle,
    tools_runtime: Arc<ToolsRuntime>,
    supervisor_thread: Option<JoinHandle<()>>,
    audio_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
    confirm_stt_thread: Option<JoinHandle<()>>,
}

impl ActorDaemon {
    /// Spawn all three decoupled actor threads strictly in [`VoiceState::Sleep`]
    /// with zero network activity on boot.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn a daemon thread.
    #[must_use]
    pub fn spawn<D, V, K, T, E>(
        config: SupervisorConfig,
        duplex: D,
        playback_ctrl: PlaybackControl,
        sleep_gate: SleepGate<V, K>,
        turn_detector: T,
        engine: E,
    ) -> Self
    where
        D: AudioDuplex + Send + 'static,
        V: VadEngine + Send + 'static,
        K: WakeDetector + Send + 'static,
        T: TurnDetector + Send + 'static,
        E: DaemonConversationEngine,
    {
        Self::spawn_with_s2s(
            config,
            duplex,
            playback_ctrl,
            sleep_gate,
            turn_detector,
            engine,
            Arc::new(LiveS2sProvider::default()),
        )
    }

    /// Spawn all three decoupled actor threads with an explicit [`S2sProvider`]
    /// (used for deterministic offline S2S integration testing).
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn a daemon thread.
    #[must_use]
    pub fn spawn_with_s2s<D, V, K, T, E>(
        config: SupervisorConfig,
        duplex: D,
        playback_ctrl: PlaybackControl,
        sleep_gate: SleepGate<V, K>,
        turn_detector: T,
        engine: E,
        s2s_provider: Arc<dyn S2sProvider>,
    ) -> Self
    where
        D: AudioDuplex + Send + 'static,
        V: VadEngine + Send + 'static,
        K: WakeDetector + Send + 'static,
        T: TurnDetector + Send + 'static,
        E: DaemonConversationEngine,
    {
        Self::spawn_with_options(
            config,
            duplex,
            playback_ctrl,
            sleep_gate,
            turn_detector,
            engine,
            None,
            s2s_provider,
        )
    }

    /// Spawn all three decoupled actor threads with an optional dedicated
    /// playback barge-in [`VadEngine`] and explicit [`S2sProvider`].
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn a daemon thread.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_options<D, V, K, T, E>(
        config: SupervisorConfig,
        duplex: D,
        playback_ctrl: PlaybackControl,
        sleep_gate: SleepGate<V, K>,
        turn_detector: T,
        engine: E,
        barge_in_vad: Option<Box<dyn VadEngine + Send>>,
        s2s_provider: Arc<dyn S2sProvider>,
    ) -> Self
    where
        D: AudioDuplex + Send + 'static,
        V: VadEngine + Send + 'static,
        K: WakeDetector + Send + 'static,
        T: TurnDetector + Send + 'static,
        E: DaemonConversationEngine,
    {
        Self::spawn_with_wake_factory(
            config,
            duplex,
            playback_ctrl,
            sleep_gate,
            turn_detector,
            engine,
            barge_in_vad,
            s2s_provider,
            Arc::new(build_wake_detector_strict),
        )
    }

    /// Spawn all three decoupled actor threads with explicit [`S2sProvider`] and
    /// injectable [`WakeDetectorFactory`] (used for deterministic live KWS reload tests).
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn a daemon thread.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_wake_factory<D, V, K, T, E>(
        config: SupervisorConfig,
        duplex: D,
        playback_ctrl: PlaybackControl,
        sleep_gate: SleepGate<V, K>,
        turn_detector: T,
        engine: E,
        barge_in_vad: Option<Box<dyn VadEngine + Send>>,
        s2s_provider: Arc<dyn S2sProvider>,
        wake_detector_factory: WakeDetectorFactory,
    ) -> Self
    where
        D: AudioDuplex + Send + 'static,
        V: VadEngine + Send + 'static,
        K: WakeDetector + Send + 'static,
        T: TurnDetector + Send + 'static,
        E: DaemonConversationEngine,
    {
        Self::spawn_with_tools(
            config,
            duplex,
            playback_ctrl,
            sleep_gate,
            turn_detector,
            engine,
            barge_in_vad,
            s2s_provider,
            wake_detector_factory,
            ToolsBackends::default(),
        )
    }

    /// Spawn all daemon actor threads with injectable [`ToolsBackends`] (used for
    /// deterministic Phase 2 tool/confirmation/screen-capture integration tests).
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn a daemon thread.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_tools<D, V, K, T, E>(
        config: SupervisorConfig,
        duplex: D,
        playback_ctrl: PlaybackControl,
        sleep_gate: SleepGate<V, K>,
        turn_detector: T,
        engine: E,
        barge_in_vad: Option<Box<dyn VadEngine + Send>>,
        s2s_provider: Arc<dyn S2sProvider>,
        wake_detector_factory: WakeDetectorFactory,
        tools_backends: ToolsBackends,
    ) -> Self
    where
        D: AudioDuplex + Send + 'static,
        V: VadEngine + Send + 'static,
        K: WakeDetector + Send + 'static,
        T: TurnDetector + Send + 'static,
        E: DaemonConversationEngine,
    {
        let (supervisor_tx, supervisor_rx) = mpsc::sync_channel(SUPERVISOR_CHANNEL_CAP);
        let (audio_tx, audio_rx) = mpsc::sync_channel(AUDIO_CHANNEL_CAP);
        let (worker_tx, worker_rx) = mpsc::sync_channel(WORKER_CHANNEL_CAP);
        let (confirm_pcm_tx, confirm_pcm_rx) = mpsc::sync_channel(CONFIRM_PCM_CHANNEL_CAP);
        let active_cancel = ActiveCancel::new();

        // Boot invariant: strictly asleep -> zero tools / zero MCP at startup.
        let tools_awake = Arc::new(AtomicBool::new(false));
        let tools_runtime = Arc::new(ToolsRuntime::new(
            config.tools.clone(),
            Arc::clone(&tools_awake),
            supervisor_tx.clone(),
            tools_backends,
        ));

        let confirm_stt_thread = engine.confirmation_transcriber().map(|transcribe| {
            spawn_confirm_stt_thread(
                transcribe,
                confirm_pcm_rx,
                Arc::clone(&tools_runtime),
                active_cancel.clone(),
                supervisor_tx.clone(),
            )
        });

        let awaiting_confirmation_flag = tools_runtime.awaiting_confirmation_flag();
        let audio_thread = spawn_audio_loop(
            duplex,
            sleep_gate,
            turn_detector,
            config.barge_in.clone(),
            barge_in_vad,
            audio_rx,
            supervisor_tx.clone(),
            active_cancel.clone(),
            Arc::clone(&awaiting_confirmation_flag),
        );

        let audio_sink = PlaybackAudioSink::new(playback_ctrl.clone(), audio_tx.clone());
        let worker_thread = spawn_worker(
            engine,
            Arc::clone(&s2s_provider),
            Arc::clone(&tools_runtime),
            worker_rx,
            supervisor_tx.clone(),
            audio_sink,
        );

        let supervisor_thread = spawn_supervisor(
            config,
            supervisor_rx,
            audio_tx,
            worker_tx,
            confirm_pcm_tx,
            playback_ctrl,
            active_cancel,
            s2s_provider,
            wake_detector_factory,
            tools_awake,
            Arc::clone(&tools_runtime),
        );

        Self {
            handle: DaemonHandle { tx: supervisor_tx },
            tools_runtime,
            supervisor_thread: Some(supervisor_thread),
            audio_thread: Some(audio_thread),
            worker_thread: Some(worker_thread),
            confirm_stt_thread,
        }
    }

    /// Obtain a cloneable handle for IPC clients and tests.
    #[must_use]
    pub fn handle(&self) -> DaemonHandle {
        self.handle.clone()
    }

    /// Access the shared guarded [`ToolsRuntime`] (useful for Sleep-gate tests).
    #[must_use]
    pub fn tools_runtime(&self) -> Arc<ToolsRuntime> {
        Arc::clone(&self.tools_runtime)
    }

    /// Gracefully stop and join all actor threads.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.handle.request_shutdown();
        if let Some(t) = self.supervisor_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.confirm_stt_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.audio_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.worker_thread.take() {
            let _ = t.join();
        }
    }
}

fn spawn_confirm_stt_thread(
    transcribe: ConfirmationTranscriber,
    confirm_pcm_rx: Receiver<Vec<f32>>,
    tools_runtime: Arc<ToolsRuntime>,
    active_cancel: ActiveCancel,
    supervisor_tx: SyncSender<SupervisorMsg>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("softwaked-confirm-stt".to_owned())
        .spawn(move || {
            while let Ok(pcm) = confirm_pcm_rx.recv() {
                if !tools_runtime.is_awake() || !tools_runtime.confirmation_hub().has_pending() {
                    continue;
                }
                let cancel = active_cancel.current();
                match transcribe(&pcm, &cancel) {
                    Ok(text) => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty()
                            && tools_runtime.is_awake()
                            && tools_runtime.confirmation_hub().has_pending()
                            && let Some(approved) = parse_confirmation_utterance(trimmed)
                        {
                            tracing::info!(
                                approved,
                                transcript = %trimmed,
                                "resolved pending Tier 2 confirmation via spoken local utterance"
                            );
                            let _ = supervisor_tx.try_send(
                                SupervisorMsg::ConfirmUtteranceTranscript(trimmed.to_owned()),
                            );
                            tools_runtime.confirmation_hub().resolve_current(approved);
                        }
                    }
                    Err(softwake_voice::VoiceError::Cancelled) => {}
                    Err(err) => {
                        tracing::warn!(error = %err, "confirmation utterance STT failed");
                    }
                }
            }
        })
        .expect("spawn softwaked-confirm-stt thread")
}

impl Drop for ActorDaemon {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_supervisor(
    config: SupervisorConfig,
    rx: Receiver<SupervisorMsg>,
    audio_tx: SyncSender<AudioControl>,
    worker_tx: SyncSender<WorkerCmd>,
    confirm_pcm_tx: SyncSender<Vec<f32>>,
    playback_ctrl: PlaybackControl,
    active_cancel: ActiveCancel,
    s2s_provider: Arc<dyn S2sProvider>,
    wake_detector_factory: WakeDetectorFactory,
    tools_awake: Arc<AtomicBool>,
    tools_runtime: Arc<ToolsRuntime>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("softwaked-supervisor".to_owned())
        .spawn(move || {
            let mut actor = SupervisorActor::new(
                config,
                audio_tx,
                worker_tx,
                confirm_pcm_tx,
                playback_ctrl,
                active_cancel,
                s2s_provider,
                wake_detector_factory,
                tools_awake,
                tools_runtime,
            );
            actor.run(&rx);
        })
        .expect("spawn softwaked-supervisor thread")
}

#[allow(clippy::struct_excessive_bools)]
struct SupervisorActor {
    machine: Machine,
    last_tick: Instant,
    soul_dir: SoulDir,
    data_dir: PathBuf,
    config_path: Option<PathBuf>,
    llm_endpoint: String,
    backend: VoiceBackend,
    xai_voice: String,
    xai_speed: f64,
    xai_model: String,
    barge_in: BargeInConfig,
    phrases: DefaultPhrases,
    tools_config: PersistedToolsConfig,
    cascaded_config: PersistedCascadedConfig,
    key_store: ProviderKeyStoreConfig,
    tools_awake: Arc<AtomicBool>,
    tools_runtime: Arc<ToolsRuntime>,
    pending_confirm: Option<ToolConfirmRequest>,
    allow_server_barge_in: Arc<AtomicBool>,
    s2s_provider: Arc<dyn S2sProvider>,
    wake_detector_factory: WakeDetectorFactory,
    soul_status: SoulStatus,
    loaded_pack: Option<SoulPack>,
    active_base_instructions: Option<String>,
    last_prompt_taint_sources: Vec<String>,
    soul_reload_pending: bool,
    turn_phase: TurnPhase,
    capture_running: bool,
    mic_muted: bool,
    last_capture_level: Option<f32>,
    last_detail: Option<String>,
    subscribers: HashMap<u64, SyncSender<ServerMessage>>,
    audio_tx: SyncSender<AudioControl>,
    worker_tx: SyncSender<WorkerCmd>,
    confirm_pcm_tx: SyncSender<Vec<f32>>,
    playback_ctrl: PlaybackControl,
    active_cancel: ActiveCancel,
    turn_seq: u64,
    s2s_session_seq: u64,
}

impl SupervisorActor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: SupervisorConfig,
        audio_tx: SyncSender<AudioControl>,
        worker_tx: SyncSender<WorkerCmd>,
        confirm_pcm_tx: SyncSender<Vec<f32>>,
        playback_ctrl: PlaybackControl,
        active_cancel: ActiveCancel,
        s2s_provider: Arc<dyn S2sProvider>,
        wake_detector_factory: WakeDetectorFactory,
        tools_awake: Arc<AtomicBool>,
        tools_runtime: Arc<ToolsRuntime>,
    ) -> Self {
        let machine = Machine::new(config.cooldowns);
        debug_assert_eq!(machine.state(), VoiceState::Sleep);
        tools_awake.store(machine.permit_tool_dispatch().is_ok(), Ordering::Release);

        // Strict boot invariant: local-only soul read, start local audio capture,
        // ZERO network calls, ZERO LLM/STT/TTS/S2S/MCP invocations.
        let initial_load = config.soul_dir.load();
        let soul_status = SoulStatus::from_result(&initial_load);
        let loaded_pack = initial_load.ok();

        let capture_running = start_capture_sync(&audio_tx);
        let xai_voice = validate_xai_voice(&config.xai_voice)
            .unwrap_or_else(|_| XAI_S2S_DEFAULT_VOICE.to_owned());
        let allow_server_barge_in = Arc::new(AtomicBool::new(config.barge_in.enabled));

        Self {
            machine,
            last_tick: Instant::now(),
            soul_dir: config.soul_dir,
            data_dir: config.data_dir,
            config_path: config.config_path,
            llm_endpoint: config.llm_endpoint,
            backend: config.backend,
            xai_voice,
            xai_speed: clamp_s2s_speed(config.xai_speed),
            xai_model: config.xai_model,
            barge_in: config.barge_in,
            phrases: config.phrases,
            tools_config: config.tools,
            cascaded_config: config.cascaded,
            key_store: config.key_store,
            tools_awake,
            tools_runtime,
            pending_confirm: None,
            allow_server_barge_in,
            s2s_provider,
            wake_detector_factory,
            soul_status,
            loaded_pack,
            active_base_instructions: None,
            last_prompt_taint_sources: Vec::new(),
            soul_reload_pending: false,
            turn_phase: TurnPhase::Idle,
            capture_running,
            mic_muted: false,
            last_capture_level: None,
            last_detail: Some("booted in sleep".to_owned()),
            subscribers: HashMap::new(),
            audio_tx,
            worker_tx,
            confirm_pcm_tx,
            playback_ctrl,
            active_cancel,
            turn_seq: 0,
            s2s_session_seq: 0,
        }
    }

    fn run(&mut self, rx: &Receiver<SupervisorMsg>) {
        while let Ok(msg) = rx.recv() {
            if !self.handle_message(msg) {
                break;
            }
        }
        self.tools_awake.store(false, Ordering::Release);
        self.tools_runtime.confirmation_hub().cancel_all();
        self.tools_runtime
            .awaiting_confirmation_flag()
            .store(false, Ordering::Release);
        self.pending_confirm = None;
        self.active_cancel.cancel_current();
        let _ = self.playback_ctrl.flush();
        let _ = self.worker_tx.send(WorkerCmd::Stop);
        let _ = self.audio_tx.send(AudioControl::Shutdown);
        self.tools_runtime.shutdown_mcp_servers();
    }

    fn advance_wall_clock(&mut self) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        self.machine.advance(elapsed);
    }

    #[allow(clippy::too_many_lines)]
    fn handle_message(&mut self, msg: SupervisorMsg) -> bool {
        match msg {
            SupervisorMsg::ClientCommand { command, reply } => {
                self.advance_wall_clock();
                let result = self.handle_command(command);
                let _ = reply.send(result);
            }
            SupervisorMsg::SetMicMute { muted, reply } => {
                self.advance_wall_clock();
                let status = self.set_mic_mute(muted);
                let _ = reply.send(Ok(status));
            }
            SupervisorMsg::SendTextTurn { text, reply } => {
                self.advance_wall_clock();
                let result = self.handle_text_turn(&text);
                let _ = reply.send(result);
            }
            SupervisorMsg::SetBackend {
                backend,
                voice,
                reply,
            } => {
                self.advance_wall_clock();
                let result = self.handle_set_backend(backend, voice.as_deref());
                let _ = reply.send(result);
            }
            SupervisorMsg::SetBargeIn { barge_in, reply } => {
                self.advance_wall_clock();
                let result = self.handle_set_barge_in(&barge_in);
                let _ = reply.send(result);
            }
            SupervisorMsg::SetPhrases { phrases, reply } => {
                self.advance_wall_clock();
                let result = self.handle_set_phrases(&phrases);
                let _ = reply.send(result);
            }
            SupervisorMsg::RespondToolConfirm {
                call_id,
                approved,
                always_allow,
                reply,
            } => {
                self.advance_wall_clock();
                let result = self.handle_respond_tool_confirm(&call_id, approved, always_allow);
                let _ = reply.send(result);
            }
            SupervisorMsg::SetToolsSettings { tools, reply } => {
                self.advance_wall_clock();
                let result = self.handle_set_tools_settings(&tools);
                let _ = reply.send(result);
            }
            SupervisorMsg::SetCascadedSettings { settings, reply } => {
                self.advance_wall_clock();
                let result = self.handle_set_cascaded_settings(&settings);
                let _ = reply.send(result);
            }
            SupervisorMsg::GetProviderKeyStatuses { reply } => {
                self.advance_wall_clock();
                let _ = reply.send(Ok(self.status(None)));
            }
            SupervisorMsg::SetProviderKey {
                provider,
                api_key,
                reply,
            } => {
                self.advance_wall_clock();
                let result = self.handle_set_provider_key(&provider, &api_key);
                let _ = reply.send(result);
            }
            SupervisorMsg::RemoveProviderKey { provider, reply } => {
                self.advance_wall_clock();
                let result = self.handle_remove_provider_key(&provider);
                let _ = reply.send(result);
            }
            SupervisorMsg::ToolConfirmRequested(info) => {
                if self.machine.state() != VoiceState::Awake
                    || !self.tools_awake.load(Ordering::Acquire)
                {
                    return true;
                }
                let req = ToolConfirmRequest {
                    call_id: info.call_id.clone(),
                    tool_name: info.tool_name.clone(),
                    summary: info.summary.clone(),
                    timeout_ms: info.timeout_ms,
                    allow_always_allowed: info.allow_always_allowed,
                    taint_reason: info.taint_reason.clone(),
                };
                self.pending_confirm = Some(req);
                self.tools_runtime
                    .awaiting_confirmation_flag()
                    .store(true, Ordering::Release);
                self.last_detail = Some(format!("awaiting confirmation: {}", info.tool_name));
                let _ = self
                    .audio_tx
                    .send(AudioControl::SetAwaitingConfirmation(true));
                self.broadcast(&DaemonEvent::ToolConfirmRequested {
                    call_id: info.call_id,
                    tool_name: info.tool_name,
                    summary: info.summary,
                    timeout_ms: info.timeout_ms,
                    allow_always_allowed: info.allow_always_allowed,
                    taint_reason: info.taint_reason,
                });
            }
            SupervisorMsg::ToolConfirmResolved {
                call_id,
                tool_name,
                outcome,
            } => {
                if self
                    .pending_confirm
                    .as_ref()
                    .is_some_and(|p| p.call_id == call_id)
                {
                    self.pending_confirm = None;
                }
                if self.pending_confirm.is_none()
                    && !self.tools_runtime.confirmation_hub().has_pending()
                {
                    self.tools_runtime
                        .awaiting_confirmation_flag()
                        .store(false, Ordering::Release);
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetAwaitingConfirmation(false));
                }
                let (approved, reason) = match outcome {
                    ConfirmOutcome::Approved => (true, "approved".to_owned()),
                    ConfirmOutcome::Denied => (false, "denied".to_owned()),
                    ConfirmOutcome::TimedOut => (false, "timed_out".to_owned()),
                    ConfirmOutcome::Cancelled => (false, "cancelled".to_owned()),
                };
                self.last_detail = Some(format!("tool {tool_name} confirmation {reason}"));
                self.broadcast(&DaemonEvent::ToolConfirmResolved {
                    call_id,
                    approved,
                    reason,
                });
            }
            SupervisorMsg::ToolExecutionStarted {
                call_id,
                tool_name,
                tier,
                command_preview,
                args_detail,
            } => {
                self.last_detail = Some(format!("running tool: {tool_name}"));
                self.broadcast(&DaemonEvent::ToolExecutionStarted {
                    call_id,
                    tool_name,
                    tier,
                    command_preview,
                    args_detail,
                });
            }
            SupervisorMsg::ToolExecutionFinished {
                call_id,
                tool_name,
                ok,
                summary,
                output_detail,
                exit_code,
                duration_ms,
            } => {
                self.last_detail = Some(if ok {
                    format!("tool finished: {tool_name}")
                } else {
                    format!("tool failed: {tool_name}")
                });
                self.broadcast(&DaemonEvent::ToolExecutionFinished {
                    call_id,
                    tool_name,
                    ok,
                    summary,
                    output_detail,
                    exit_code,
                    duration_ms,
                });
                let current_taint = self.tools_runtime.session_taint().sources();
                if current_taint != self.last_prompt_taint_sources {
                    self.last_prompt_taint_sources = current_taint;
                    self.sync_s2s_session_if_awake();
                }
            }
            SupervisorMsg::ScreenCaptureIndicator { active, detail } => {
                self.broadcast(&DaemonEvent::ScreenCaptureIndicator { active, detail });
            }
            SupervisorMsg::ConfirmUtteranceTranscript(text) => {
                self.broadcast(&DaemonEvent::Transcript { text });
            }
            SupervisorMsg::Subscribe {
                client_id,
                tx,
                reply,
            } => {
                self.advance_wall_clock();
                self.subscribers.insert(client_id, tx);
                let _ = reply.send(Ok(self.status(None)));
            }
            SupervisorMsg::Unsubscribe { client_id } => {
                self.subscribers.remove(&client_id);
            }
            SupervisorMsg::AudioLevel { rms, speech_active } => {
                self.last_capture_level = Some(rms);
                self.broadcast(&DaemonEvent::AudioLevel { rms, speech_active });
            }
            SupervisorMsg::WakePhrase { phrase, score } => {
                self.advance_wall_clock();
                tracing::info!(
                    %phrase,
                    score = format_args!("{score:.3}"),
                    "KWS wake phrase detected"
                );
                match self.enter_awake(Some((phrase.clone(), score))) {
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(%phrase, %err, "wake phrase rejected");
                        self.broadcast(&DaemonEvent::Error {
                            message: err.to_string(),
                        });
                    }
                }
            }
            SupervisorMsg::SleepPhrase { phrase, score } => {
                self.advance_wall_clock();
                tracing::info!(
                    %phrase,
                    score = format_args!("{score:.3}"),
                    "KWS sleep phrase detected"
                );
                match self.apply_transition(
                    Command::Sleep,
                    StateEvent::SleepPhrase,
                    Some((phrase.clone(), score)),
                ) {
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(%phrase, %err, "sleep phrase rejected");
                    }
                }
            }
            SupervisorMsg::HibernatePhrase { phrase, score } => {
                self.advance_wall_clock();
                tracing::info!(
                    %phrase,
                    score = format_args!("{score:.3}"),
                    "KWS hibernate phrase detected"
                );
                match self.apply_transition(
                    Command::Hibernate,
                    StateEvent::HibernatePhrase,
                    Some((phrase.clone(), score)),
                ) {
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(%phrase, %err, "hibernate phrase rejected");
                    }
                }
            }
            SupervisorMsg::BargeIn { generation } => {
                if self.machine.state() == VoiceState::Awake {
                    if self.pending_confirm.is_some()
                        || self.tools_runtime.confirmation_hub().has_pending()
                        || self
                            .tools_runtime
                            .awaiting_confirmation_flag()
                            .load(Ordering::Acquire)
                    {
                        tracing::debug!(
                            generation,
                            backend = %self.backend,
                            "ignoring BargeIn while Tier 2 tool confirmation is pending"
                        );
                        return true;
                    }
                    tracing::info!(generation, backend = %self.backend, "AEC-clean barge-in triggered");
                    self.tools_runtime.confirmation_hub().cancel_all();
                    self.active_cancel.cancel_current();
                    self.turn_seq = self.turn_seq.wrapping_add(1);
                    if self.backend == VoiceBackend::XaiS2s {
                        let _ = self.worker_tx.send(WorkerCmd::S2sBargeIn { generation });
                    }
                    self.last_detail = Some("barge-in".to_owned());
                    self.broadcast(&DaemonEvent::BargeIn);
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            SupervisorMsg::UtteranceFinalized { pcm } => {
                if self.machine.state() == VoiceState::Awake {
                    if self.tools_runtime.confirmation_hub().has_pending() {
                        // Do NOT queue WorkerCmd::RunAudioTurn while the worker is waiting
                        // on ConfirmationHub; route PCM to the dedicated confirmation STT side channel.
                        let _ = self.confirm_pcm_tx.try_send(pcm);
                    } else {
                        self.dispatch_audio_turn(pcm);
                    }
                }
            }
            SupervisorMsg::PlaybackDrained => {
                if self.machine.state() == VoiceState::Awake
                    && self.turn_phase == TurnPhase::Speaking
                {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            SupervisorMsg::AudioError(message) => {
                self.broadcast(&DaemonEvent::Error { message });
            }
            SupervisorMsg::WorkerEvent { turn_id, event } => {
                self.handle_worker_event(turn_id, event);
            }
            SupervisorMsg::WorkerEmptyTranscript { turn_id } => {
                if turn_id == self.turn_seq && self.machine.state() == VoiceState::Awake {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            SupervisorMsg::WorkerError { turn_id, message } => {
                if turn_id == self.turn_seq && self.machine.state() == VoiceState::Awake {
                    self.last_detail = Some(message.clone());
                    self.broadcast(&DaemonEvent::Error { message });
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            SupervisorMsg::S2sEvent { session_id, event } => {
                self.handle_s2s_event(session_id, event);
            }
            SupervisorMsg::AdvanceClock(elapsed) => {
                self.machine.advance(elapsed);
            }
            SupervisorMsg::Shutdown => return false,
        }
        true
    }

    fn handle_command(&mut self, command: Command) -> Result<Status, IpcError> {
        match command {
            Command::GetStatus | Command::SubscribeEvents => Ok(self.status(None)),
            Command::GetSetupStatus => {
                let setup = check_setup_status(&self.soul_dir, &self.data_dir, &self.llm_endpoint);
                Ok(self.status(Some(setup)))
            }
            Command::WakeFromUi => self.enter_awake(None),
            Command::Sleep => self.apply_transition(Command::Sleep, StateEvent::UiSleep, None),
            Command::Hibernate => {
                self.apply_transition(Command::Hibernate, StateEvent::UiHibernate, None)
            }
            Command::UiResume => {
                self.apply_transition(Command::UiResume, StateEvent::UiResume, None)
            }
            Command::ReloadSoul => Ok(self.reload_soul()),
            Command::SendTextTurn => Err(IpcError::protocol(
                "send_text_turn requires ClientMessage::SendTextTurn with text payload",
            )),
        }
    }

    fn set_mic_mute(&mut self, muted: bool) -> Status {
        self.mic_muted = muted;
        let _ = self.audio_tx.send(AudioControl::SetMicMuted(muted));
        self.last_detail = Some(if muted {
            "mic muted".to_owned()
        } else {
            "mic unmuted".to_owned()
        });
        self.broadcast_state_changed();
        self.status(None)
    }

    fn handle_text_turn(&mut self, text: &str) -> Result<Status, IpcError> {
        if self.machine.state() != VoiceState::Awake {
            return Err(IpcError::IllegalTransition {
                from: to_ipc_state(self.machine.state()),
                command: Command::SendTextTurn,
                reason: "daemon must be awake to run a conversation turn".to_owned(),
            });
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(IpcError::protocol("text turn cannot be empty"));
        }

        // Typed confirmation / cancellation while a Tier 2 tool is pending resolves
        // ConfirmationHub directly without interrupting the active turn or starting a new LLM turn.
        if self.tools_runtime.confirmation_hub().has_pending()
            && let Some(approved) = parse_confirmation_utterance(trimmed)
        {
            self.tools_runtime
                .confirmation_hub()
                .resolve_current(approved);
            self.pending_confirm = None;
            let _ = self
                .audio_tx
                .send(AudioControl::SetAwaitingConfirmation(false));
            self.last_detail = Some(if approved {
                "tool confirmed".to_owned()
            } else {
                "tool cancelled".to_owned()
            });
            return Ok(self.status(None));
        }

        let system_prompt = self.effective_instructions();
        self.last_prompt_taint_sources = self.tools_runtime.session_taint().sources();

        // Cancel any pending confirmation and in-flight turn before starting a brand-new turn.
        self.tools_runtime.confirmation_hub().cancel_all();
        let cancel = self.active_cancel.replace_fresh();
        let (flush_tx, flush_rx) = mpsc::sync_channel(1);
        let _ = self.audio_tx.send(AudioControl::Flush {
            ack: Some(flush_tx),
        });
        let _ = flush_rx.recv_timeout(CONTROL_ACK_TIMEOUT);

        if self.backend == VoiceBackend::XaiS2s {
            self.last_detail = Some("thinking".to_owned());
            self.broadcast(&DaemonEvent::Transcript {
                text: trimmed.to_owned(),
            });
            self.set_turn_phase(TurnPhase::Thinking);
            self.worker_tx
                .send(WorkerCmd::S2sTextTurn {
                    text: trimmed.to_owned(),
                })
                .map_err(|_| IpcError::io("conversation worker stopped"))?;
            return Ok(self.status(None));
        }

        self.turn_seq = self.turn_seq.wrapping_add(1);
        let turn_id = self.turn_seq;
        self.last_detail = Some("thinking".to_owned());
        self.set_turn_phase(TurnPhase::Thinking);

        self.worker_tx
            .send(WorkerCmd::RunTextTurn {
                turn_id,
                text: trimmed.to_owned(),
                system_prompt,
                cancel,
            })
            .map_err(|_| IpcError::io("conversation worker stopped"))?;

        Ok(self.status(None))
    }

    fn handle_set_backend(
        &mut self,
        backend: VoiceBackend,
        voice: Option<&str>,
    ) -> Result<Status, IpcError> {
        let next_voice = match voice {
            Some(v) => {
                Some(validate_xai_voice(v).map_err(|err| IpcError::protocol(err.to_string()))?)
            }
            None => None,
        };

        if backend == VoiceBackend::Cascaded {
            validate_cascaded(&self.cascaded_config).map_err(IpcError::protocol)?;
            validate_cascaded_credentials(&self.cascaded_config, &self.key_store)
                .map_err(IpcError::protocol)?;
        }

        let backend_changed = self.backend != backend;
        let voice_changed = next_voice
            .as_deref()
            .is_some_and(|v| v != self.xai_voice.as_str());

        self.persist_user_config(
            backend,
            &self.barge_in,
            &self.phrases,
            &self.tools_config,
            &self.cascaded_config,
        )?;

        let was_awake = self.machine.state() == VoiceState::Awake;
        if was_awake && (backend_changed || (backend == VoiceBackend::XaiS2s && voice_changed)) {
            self.teardown_awake_backend_sync();
        }

        if backend_changed {
            if let Err(err) = self.reconfigure_worker_backend(backend, &self.cascaded_config) {
                if was_awake {
                    let instructions = self.effective_instructions();
                    self.start_awake_backend(&instructions);
                    self.set_turn_phase(TurnPhase::Listening);
                }
                return Err(err);
            }
        }

        self.backend = backend;
        if let Some(v) = next_voice {
            self.xai_voice = v;
        }

        // If already Awake and backend (or S2S voice) changed, reset sticky session
        // taint and spin up the newly selected backend cleanly.
        if was_awake && (backend_changed || (self.backend == VoiceBackend::XaiS2s && voice_changed))
        {
            self.tools_runtime.reset_session_taint();
            self.last_prompt_taint_sources.clear();
            let instructions = self.effective_instructions();
            self.start_awake_backend(&instructions);
            self.set_turn_phase(TurnPhase::Listening);
        }

        self.last_detail = Some(format!("backend={} voice={}", self.backend, self.xai_voice));
        tracing::info!(
            backend = %self.backend,
            xai_voice = %self.xai_voice,
            state = %self.machine.state(),
            "voice backend updated"
        );
        self.broadcast_state_changed();
        Ok(self.status(None))
    }

    fn handle_set_cascaded_settings(
        &mut self,
        incoming: &CascadedSettings,
    ) -> Result<Status, IpcError> {
        let next = PersistedCascadedConfig::from_ipc(incoming);
        validate_cascaded(&next).map_err(IpcError::protocol)?;

        if self.backend == VoiceBackend::Cascaded {
            validate_cascaded_credentials(&next, &self.key_store).map_err(IpcError::protocol)?;
        }

        self.persist_user_config(
            self.backend,
            &self.barge_in,
            &self.phrases,
            &self.tools_config,
            &next,
        )?;

        if self.backend == VoiceBackend::Cascaded {
            let was_awake = self.machine.state() == VoiceState::Awake;
            if was_awake {
                self.teardown_awake_backend_sync();
            }
            if let Err(err) = self.reconfigure_worker_backend(VoiceBackend::Cascaded, &next) {
                if was_awake {
                    let instructions = self.effective_instructions();
                    self.start_awake_backend(&instructions);
                    self.set_turn_phase(TurnPhase::Listening);
                }
                return Err(err);
            }
            self.cascaded_config = next;
            if was_awake {
                let instructions = self.effective_instructions();
                self.start_awake_backend(&instructions);
                self.set_turn_phase(TurnPhase::Listening);
            }
        } else {
            self.cascaded_config = next;
        }

        self.last_detail = Some(format!(
            "cascaded settings updated (stt={} llm={} tts={} thinking_barge_in={})",
            self.cascaded_config.stt_provider,
            self.cascaded_config.llm_provider,
            self.cascaded_config.tts_provider,
            self.cascaded_config.allow_thinking_barge_in
        ));
        tracing::info!(
            stt_provider = %self.cascaded_config.stt_provider,
            llm_provider = %self.cascaded_config.llm_provider,
            tts_provider = %self.cascaded_config.tts_provider,
            allow_thinking_barge_in = self.cascaded_config.allow_thinking_barge_in,
            active_backend = %self.backend,
            "cascaded voice settings updated"
        );
        self.broadcast(&DaemonEvent::CascadedSettingsChanged {
            settings: self.cascaded_config.to_ipc(),
        });
        Ok(self.status(None))
    }

    fn handle_set_provider_key(
        &mut self,
        provider: &str,
        api_key: &str,
    ) -> Result<Status, IpcError> {
        let provider_id: ProviderKeyId = provider
            .parse()
            .map_err(|err: VoiceError| IpcError::protocol(err.to_string()))?;

        set_key(&self.key_store.keys_path, provider_id, api_key).map_err(|err| match err {
            VoiceError::InvalidInput(msg) => IpcError::protocol(msg),
            other => IpcError::io(other.to_string()),
        })?;

        let statuses = self.key_store.all_status_dtos();
        self.last_detail = Some(format!("saved API key for {}", provider_id.as_str()));
        tracing::info!(
            provider = provider_id.as_str(),
            "saved cloud provider API key"
        );
        self.broadcast(&DaemonEvent::ProviderKeysChanged { statuses });
        if provider_id == ProviderKeyId::Gemini {
            self.broadcast(&DaemonEvent::ToolsSettingsChanged {
                tools: self.current_tools_settings(),
            });
        }
        Ok(self.status(None))
    }

    fn handle_remove_provider_key(&mut self, provider: &str) -> Result<Status, IpcError> {
        let provider_id: ProviderKeyId = provider
            .parse()
            .map_err(|err: VoiceError| IpcError::protocol(err.to_string()))?;

        remove_key(&self.key_store.keys_path, provider_id).map_err(|err| match err {
            VoiceError::InvalidInput(msg) => IpcError::protocol(msg),
            other => IpcError::io(other.to_string()),
        })?;

        let statuses = self.key_store.all_status_dtos();
        self.last_detail = Some(format!(
            "removed saved API key for {}",
            provider_id.as_str()
        ));
        tracing::info!(
            provider = provider_id.as_str(),
            "removed saved cloud provider API key"
        );
        self.broadcast(&DaemonEvent::ProviderKeysChanged { statuses });
        if provider_id == ProviderKeyId::Gemini {
            self.broadcast(&DaemonEvent::ToolsSettingsChanged {
                tools: self.current_tools_settings(),
            });
        }
        Ok(self.status(None))
    }

    fn reconfigure_worker_backend(
        &self,
        backend: VoiceBackend,
        cascaded: &PersistedCascadedConfig,
    ) -> Result<(), IpcError> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.worker_tx
            .send(WorkerCmd::ReconfigureBackend {
                backend,
                cascaded: cascaded.clone(),
                ack: ack_tx,
            })
            .map_err(|_| IpcError::io("conversation worker stopped"))?;
        match ack_rx.recv_timeout(SHUTDOWN_ACK_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(IpcError::protocol(msg)),
            Err(_) => Err(IpcError::io(
                "timed out waiting for conversation worker backend reconfigure",
            )),
        }
    }

    fn handle_set_barge_in(&mut self, incoming: &BargeInSettings) -> Result<Status, IpcError> {
        let persisted = PersistedBargeInConfig::from_ipc(incoming);
        validate_barge_in(&persisted).map_err(IpcError::protocol)?;

        let next_runtime = persisted.to_runtime_with_base(&self.barge_in);
        let barge_in_vad = if !next_runtime.enabled {
            Some(None)
        } else if !self.barge_in.enabled
            || (next_runtime.vad_threshold - self.barge_in.vad_threshold).abs() > f32::EPSILON
        {
            let (vad, _) = build_barge_in_vad(&self.data_dir, &next_runtime);
            Some(vad)
        } else {
            None
        };

        self.persist_user_config(
            self.backend,
            &next_runtime,
            &self.phrases,
            &self.tools_config,
            &self.cascaded_config,
        )?;

        self.barge_in = next_runtime.clone();
        self.allow_server_barge_in
            .store(self.barge_in.enabled, Ordering::Release);
        let _ = self.audio_tx.send(AudioControl::UpdateBargeIn {
            config: next_runtime,
            barge_in_vad,
        });

        self.last_detail = Some(format!(
            "barge-in updated (enabled={} hold={}ms rms={:.3} threshold={:.2})",
            self.barge_in.enabled,
            self.barge_in.hold_ms,
            self.barge_in.min_rms,
            self.barge_in.vad_threshold
        ));
        tracing::info!(
            enabled = self.barge_in.enabled,
            hold_ms = self.barge_in.hold_ms,
            min_rms = self.barge_in.min_rms,
            vad_threshold = self.barge_in.vad_threshold,
            aec_delay_ms = ?self.barge_in.aec_delay_ms,
            "barge-in settings updated live"
        );
        self.broadcast_settings_changed();
        Ok(self.status(None))
    }

    fn handle_set_phrases(&mut self, incoming: &WakePhrasesSettings) -> Result<Status, IpcError> {
        let persisted = PersistedPhrasesConfig::from_ipc(incoming);
        let validated = validate_phrases(&persisted).map_err(IpcError::protocol)?;

        // Build replacement WakeDetector OFF the real-time audio thread BEFORE persisting.
        let maybe_detector =
            (self.wake_detector_factory)(&self.data_dir, &validated).map_err(IpcError::protocol)?;

        // Persist ONLY AFTER validation and detector build succeed.
        self.persist_user_config(
            self.backend,
            &self.barge_in,
            &validated,
            &self.tools_config,
            &self.cascaded_config,
        )?;

        if let Some(detector) = maybe_detector {
            let _ = self
                .audio_tx
                .send(AudioControl::ReplaceWakeDetector { detector });
        }

        self.phrases = validated;
        self.last_detail = Some("wake phrases updated".to_owned());
        tracing::info!(
            wake_count = self.phrases.wake.len(),
            sleep_count = self.phrases.sleep.len(),
            hibernate_count = self.phrases.hibernate.len(),
            "wake/sleep/hibernate phrases updated live"
        );
        self.broadcast_settings_changed();
        Ok(self.status(None))
    }

    fn handle_respond_tool_confirm(
        &mut self,
        call_id: &str,
        approved: bool,
        always_allow: bool,
    ) -> Result<Status, IpcError> {
        let pending = self
            .tools_runtime
            .confirmation_hub()
            .pending_info_for(call_id);

        if approved && always_allow {
            let Some(info) = pending.as_ref() else {
                return Err(IpcError::protocol(format!(
                    "cannot persist always_allow: no pending confirmation for {call_id}"
                )));
            };
            if is_shell_tool(&info.tool_name) || !info.allow_always_allowed {
                return Err(IpcError::protocol(format!(
                    "always_allow is not permitted for tool '{}'",
                    info.tool_name
                )));
            }
        }

        let resolved = self
            .tools_runtime
            .confirmation_hub()
            .resolve(call_id, approved);
        if resolved {
            if self
                .pending_confirm
                .as_ref()
                .is_some_and(|p| p.call_id == call_id)
            {
                self.pending_confirm = None;
            }
            let _ = self
                .audio_tx
                .send(AudioControl::SetAwaitingConfirmation(false));
        }

        if resolved && approved && always_allow {
            if let Some(info) = pending.as_ref() {
                let mut next_tools = self.tools_config.clone();
                next_tools
                    .per_tool_overrides
                    .insert(info.tool_name.clone(), ToolPolicyOverride::ReadOnly);
                validate_tools(&next_tools).map_err(IpcError::protocol)?;

                self.tools_config = next_tools.clone();
                self.tools_runtime.update_policy(next_tools);
                self.sync_s2s_session_if_awake();
                self.broadcast(&DaemonEvent::ToolsSettingsChanged {
                    tools: self.current_tools_settings(),
                });

                if let Err(err) = self.persist_user_config(
                    self.backend,
                    &self.barge_in,
                    &self.phrases,
                    &self.tools_config,
                    &self.cascaded_config,
                ) {
                    tracing::warn!(
                        tool = %info.tool_name,
                        error = %err,
                        "approved tool call but failed to persist always_allow override"
                    );
                    self.last_detail = Some(format!(
                        "approved tool call {call_id} (failed to persist always_allow)"
                    ));
                    return Err(err);
                }
            }
            self.last_detail = Some(format!("approved and always-allowed tool call {call_id}"));
        } else if resolved {
            self.last_detail = Some(if approved {
                format!("approved tool call {call_id}")
            } else {
                format!("denied tool call {call_id}")
            });
        } else {
            self.last_detail = Some(format!("no pending confirmation for {call_id}"));
        }

        Ok(self.status(None))
    }

    fn handle_set_tools_settings(&mut self, incoming: &ToolsSettings) -> Result<Status, IpcError> {
        let merged = self.tools_config.merge_ipc(incoming);
        validate_tools(&merged).map_err(IpcError::protocol)?;

        self.persist_user_config(
            self.backend,
            &self.barge_in,
            &self.phrases,
            &merged,
            &self.cascaded_config,
        )?;

        self.tools_config = merged.clone();
        self.tools_runtime.reconfigure(merged.clone());
        let _ = self
            .worker_tx
            .send(WorkerCmd::UpdateMaxToolSteps(merged.max_tool_steps));

        self.sync_s2s_session_if_awake();

        self.last_detail = Some(format!(
            "tools settings updated (enabled={} screen_capture={} timeout={}s)",
            self.tools_config.enabled,
            self.tools_config.screen_capture_enabled,
            self.tools_config.confirm_timeout_secs
        ));
        tracing::info!(
            enabled = self.tools_config.enabled,
            screen_capture_enabled = self.tools_config.screen_capture_enabled,
            confirm_timeout_secs = self.tools_config.confirm_timeout_secs,
            vision_provider = %self.tools_config.vision.provider,
            orca_enabled = self.tools_config.orca.enabled,
            mcp_servers = self.tools_config.mcp_servers.len(),
            allow_all_standard_tools = self.tools_config.allow_all_standard_tools,
            shell_enabled = self.tools_config.shell_enabled,
            shell_mode = ?self.tools_config.shell_mode,
            reset_yolo_on_sleep = self.tools_config.reset_yolo_on_sleep,
            shell_timeout_secs = self.tools_config.shell_timeout_secs,
            per_tool_overrides = self.tools_config.per_tool_overrides.len(),
            "tools settings updated live"
        );
        self.broadcast(&DaemonEvent::ToolsSettingsChanged {
            tools: self.current_tools_settings(),
        });
        Ok(self.status(None))
    }

    fn persist_user_config(
        &self,
        backend: VoiceBackend,
        barge_in: &BargeInConfig,
        phrases: &DefaultPhrases,
        tools: &PersistedToolsConfig,
        cascaded: &PersistedCascadedConfig,
    ) -> Result<(), IpcError> {
        let Some(path) = &self.config_path else {
            return Ok(());
        };
        let cfg = UserConfig {
            version: USER_CONFIG_VERSION,
            backend: Some(backend),
            barge_in: PersistedBargeInConfig::from_runtime(barge_in),
            phrases: PersistedPhrasesConfig::from_validated(phrases),
            tools: tools.clone(),
            cascaded: cascaded.clone(),
        };
        save_to(path, &cfg).map_err(IpcError::io)
    }

    fn current_tools_settings(&self) -> ToolsSettings {
        self.tools_config
            .to_ipc_with_gemini_configured(self.key_store.is_configured(ProviderKeyId::Gemini))
    }

    fn current_barge_in_settings(&self) -> BargeInSettings {
        PersistedBargeInConfig::from_runtime(&self.barge_in).to_ipc()
    }

    fn current_phrases_settings(&self) -> WakePhrasesSettings {
        PersistedPhrasesConfig::from_validated(&self.phrases).to_ipc()
    }

    fn broadcast_settings_changed(&mut self) {
        self.broadcast(&DaemonEvent::SettingsChanged {
            barge_in: self.current_barge_in_settings(),
            phrases: self.current_phrases_settings(),
        });
    }

    fn effective_instructions(&self) -> String {
        let base = self.active_base_instructions.as_deref().unwrap_or("");
        let policy = self.tools_config.to_tool_policy();
        let taint_sources = self.tools_runtime.session_taint().sources();
        let enabled_tools: Vec<String> = if self.tools_config.enabled {
            self.tools_runtime
                .tool_specs()
                .into_iter()
                .map(|spec| spec.name)
                .collect()
        } else {
            Vec::new()
        };
        let live_policy = policy.render_runtime_prompt(&taint_sources, &enabled_tools);
        let max_chars = match self.backend {
            VoiceBackend::XaiS2s => XAI_S2S_INSTRUCTIONS_MAX_CHARS,
            VoiceBackend::Local | VoiceBackend::Cascaded => usize::MAX,
        };
        compose_instructions(base, &live_policy, max_chars)
    }

    fn sync_s2s_session_if_awake(&mut self) {
        if self.machine.state() != VoiceState::Awake || self.backend != VoiceBackend::XaiS2s {
            return;
        }
        self.last_prompt_taint_sources = self.tools_runtime.session_taint().sources();
        let instructions = self.effective_instructions();
        let _ = self
            .worker_tx
            .send(WorkerCmd::S2sRefreshSession { instructions });
    }

    fn dispatch_audio_turn(&mut self, pcm: Vec<f32>) {
        let system_prompt = self.effective_instructions();
        self.last_prompt_taint_sources = self.tools_runtime.session_taint().sources();
        let cancel = self.active_cancel.replace_fresh();
        self.turn_seq = self.turn_seq.wrapping_add(1);
        let turn_id = self.turn_seq;
        self.last_detail = Some("thinking".to_owned());
        self.set_turn_phase(TurnPhase::Thinking);

        let _ = self.worker_tx.send(WorkerCmd::RunAudioTurn {
            turn_id,
            pcm,
            system_prompt,
            cancel,
        });
    }

    fn enter_awake(&mut self, wake_phrase: Option<(String, f32)>) -> Result<Status, IpcError> {
        if self.machine.state() != VoiceState::Sleep {
            return Err(IpcError::IllegalTransition {
                from: to_ipc_state(self.machine.state()),
                command: Command::WakeFromUi,
                reason: format!("cannot wake from {}", self.machine.state()),
            });
        }

        // Fail closed: re-validate the four-file soul pack before entering awake.
        let load_result = self.soul_dir.load();
        self.soul_status = SoulStatus::from_result(&load_result);
        let pack = match load_result {
            Ok(pack) => {
                self.loaded_pack = Some(pack.clone());
                pack
            }
            Err(error) => {
                self.loaded_pack = None;
                return Err(IpcError::SoulInvalid {
                    reason: error.to_string(),
                });
            }
        };

        let applied = self
            .machine
            .apply(StateEvent::WakePhrase)
            .map_err(|error| map_state_error(Command::WakeFromUi, error))?;

        if let Some((phrase, score)) = wake_phrase {
            self.broadcast(&DaemonEvent::WakeDetected { phrase, score });
        }

        self.apply_effects(applied.effects, applied.to, Some(&pack));
        self.soul_reload_pending = false;

        let detail = format!("{} -> {}", applied.from, applied.to);
        tracing::info!(from = %applied.from, to = %applied.to, "daemon state transition");
        self.last_detail = Some(detail);
        self.broadcast_state_changed();
        self.broadcast(&DaemonEvent::TurnPhaseChanged {
            phase: self.turn_phase,
        });
        Ok(self.status(None))
    }

    fn apply_transition(
        &mut self,
        command: Command,
        event: StateEvent,
        sleep_phrase: Option<(String, f32)>,
    ) -> Result<Status, IpcError> {
        let applied = self
            .machine
            .apply(event)
            .map_err(|error| map_state_error(command, error))?;

        if let Some((phrase, score)) = sleep_phrase {
            self.broadcast(&DaemonEvent::SleepDetected { phrase, score });
        }

        self.apply_effects(applied.effects, applied.to, None);

        let detail = format!("{} -> {}", applied.from, applied.to);
        tracing::info!(from = %applied.from, to = %applied.to, "daemon state transition");
        self.last_detail = Some(detail);
        self.broadcast_state_changed();
        self.broadcast(&DaemonEvent::TurnPhaseChanged {
            phase: self.turn_phase,
        });
        Ok(self.status(None))
    }

    fn apply_effects(
        &mut self,
        effects: &[Effect],
        target_state: VoiceState,
        wake_pack: Option<&SoulPack>,
    ) {
        for effect in effects {
            match effect {
                Effect::OpenSession => {
                    // Synchronize hard Awake gate strictly with Machine::permit_tool_dispatch()
                    // and start every awake session with a clean TurnTaint tracker.
                    self.tools_runtime.reset_session_taint();
                    self.last_prompt_taint_sources.clear();
                    self.tools_awake.store(
                        self.machine.permit_tool_dispatch().is_ok(),
                        Ordering::Release,
                    );
                    let base_instructions = wake_pack
                        .map(SoulPack::render_instructions)
                        .unwrap_or_default();
                    self.active_base_instructions = Some(base_instructions);
                    let instructions = self.effective_instructions();
                    self.turn_phase = TurnPhase::Listening;
                    self.start_awake_backend(&instructions);
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetVoiceState(VoiceState::Awake));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetTurnPhase(TurnPhase::Listening));
                    let _ = self.audio_tx.send(AudioControl::PlayEarcon {
                        earcon: Earcon::Wake,
                    });
                }
                Effect::ReleaseActingResources => {
                    // Hard Sleep/Hibernate invariant: flip tools_awake to false and cancel
                    // any pending Tier 2 confirmation IMMEDIATELY before tearing down backends
                    // and shutting down active MCP subprocesses.
                    let teardown_start = Instant::now();
                    self.tools_awake.store(false, Ordering::Release);
                    self.tools_runtime.confirmation_hub().cancel_all();
                    self.tools_runtime
                        .awaiting_confirmation_flag()
                        .store(false, Ordering::Release);
                    self.pending_confirm = None;
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetAwaitingConfirmation(false));

                    // Synchronous teardown: detach S2S stream sender, cancel active turn,
                    // flush speaker, play local chime, and wait for WorkerCmd::Shutdown
                    // (which sends response.cancel, closes WS, joins S2S thread, and stops
                    // any managed llama-server).
                    let chime = if target_state == VoiceState::Hibernate {
                        Earcon::Hibernate
                    } else {
                        Earcon::Sleep
                    };
                    self.teardown_awake_backend_with_chime(Some(chime));
                    self.tools_runtime.shutdown_mcp_servers();
                    self.tools_runtime.reset_session_taint();
                    self.disarm_yolo_on_sleep();

                    self.active_base_instructions = None;
                    self.last_prompt_taint_sources.clear();
                    self.turn_phase = TurnPhase::Idle;
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetVoiceState(target_state));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetTurnPhase(TurnPhase::Idle));
                    tracing::info!(
                        target = %target_state,
                        backend = %self.backend,
                        teardown_ms = u64::try_from(teardown_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "synchronous sleep teardown complete"
                    );
                }
                Effect::StopCapture => {
                    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetVoiceState(VoiceState::Hibernate));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetTurnPhase(TurnPhase::Idle));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::StopCapture { ack: Some(ack_tx) });
                    let _ = ack_rx.recv_timeout(CONTROL_ACK_TIMEOUT);
                    self.capture_running = false;
                    self.last_capture_level = None;
                    self.turn_phase = TurnPhase::Idle;
                }
                Effect::StartCapture => {
                    self.capture_running = start_capture_sync(&self.audio_tx);
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetVoiceState(VoiceState::Sleep));
                    let _ = self
                        .audio_tx
                        .send(AudioControl::SetTurnPhase(TurnPhase::Idle));
                    self.turn_phase = TurnPhase::Idle;
                }
            }
        }
    }

    fn disarm_yolo_on_sleep(&mut self) {
        let mut policy = self.tools_config.to_tool_policy();
        if !policy.on_sleep() {
            return;
        }
        self.tools_config.shell_mode = policy.shell_mode;
        if let Err(err) = self.persist_user_config(
            self.backend,
            &self.barge_in,
            &self.phrases,
            &self.tools_config,
            &self.cascaded_config,
        ) {
            tracing::warn!(
                error = %err,
                "failed to persist reset_yolo_on_sleep update to config.json"
            );
        }
        self.tools_runtime.update_policy(self.tools_config.clone());
        self.broadcast(&DaemonEvent::ToolsSettingsChanged {
            tools: self.current_tools_settings(),
        });
    }

    fn start_awake_backend(&mut self, instructions: &str) {
        match self.backend {
            VoiceBackend::Local => {
                let _ = self.audio_tx.send(AudioControl::SetStreamSender(None));
                let _ = self
                    .audio_tx
                    .send(AudioControl::SetAwakeAudioMode(AwakeAudioMode::Utterance));
                let _ = self.audio_tx.send(AudioControl::SetThinkingBargeIn(false));
                let _ = self.worker_tx.send(WorkerCmd::PrepareSession);
            }
            VoiceBackend::Cascaded => {
                let _ = self.audio_tx.send(AudioControl::SetStreamSender(None));
                let _ = self
                    .audio_tx
                    .send(AudioControl::SetAwakeAudioMode(AwakeAudioMode::Utterance));
                let _ = self.audio_tx.send(AudioControl::SetThinkingBargeIn(
                    self.cascaded_config.allow_thinking_barge_in,
                ));
                let _ = self.worker_tx.send(WorkerCmd::PrepareSession);
            }
            VoiceBackend::XaiS2s => {
                self.s2s_session_seq = self.s2s_session_seq.wrapping_add(1);
                let session_id = self.s2s_session_seq;
                let (stream_tx, stream_rx) = mpsc::sync_channel(S2S_MIC_STREAM_CAP);
                let _ = self.audio_tx.send(AudioControl::SetThinkingBargeIn(false));
                let _ = self.audio_tx.send(AudioControl::SetAwakeAudioMode(
                    AwakeAudioMode::ContinuousStream,
                ));
                let _ = self
                    .audio_tx
                    .send(AudioControl::SetStreamSender(Some(stream_tx)));
                let config = S2sSessionConfig {
                    session_id,
                    model: self.xai_model.clone(),
                    voice: self.xai_voice.clone(),
                    instructions: instructions.to_owned(),
                    speed: self.xai_speed,
                    allow_server_barge_in: Arc::clone(&self.allow_server_barge_in),
                    tools_runtime: Some(Arc::clone(&self.tools_runtime)),
                };
                let _ = self.worker_tx.send(WorkerCmd::StartS2sSession {
                    config,
                    mic_rx: stream_rx,
                });
            }
        }
    }

    fn teardown_awake_backend_sync(&mut self) {
        self.teardown_awake_backend_with_chime(None);
    }

    fn teardown_awake_backend_with_chime(&mut self, chime: Option<Earcon>) {
        self.tools_runtime.confirmation_hub().cancel_all();
        self.tools_runtime
            .awaiting_confirmation_flag()
            .store(false, Ordering::Release);
        self.pending_confirm = None;
        let _ = self
            .audio_tx
            .send(AudioControl::SetAwaitingConfirmation(false));
        let _ = self.audio_tx.send(AudioControl::SetThinkingBargeIn(false));

        self.active_cancel.cancel_current();
        self.turn_seq = self.turn_seq.wrapping_add(1);
        self.s2s_session_seq = self.s2s_session_seq.wrapping_add(1);

        let _ = self.audio_tx.send(AudioControl::SetStreamSender(None));
        let _ = self
            .audio_tx
            .send(AudioControl::SetAwakeAudioMode(AwakeAudioMode::Utterance));

        let (flush_tx, flush_rx) = mpsc::sync_channel(1);
        let _ = self.audio_tx.send(AudioControl::Flush {
            ack: Some(flush_tx),
        });
        let _ = flush_rx.recv_timeout(CONTROL_ACK_TIMEOUT);

        if let Some(earcon) = chime {
            let _ = self.audio_tx.send(AudioControl::PlayEarcon { earcon });
        }

        let (shutdown_tx, shutdown_rx) = mpsc::sync_channel(1);
        if self
            .worker_tx
            .send(WorkerCmd::Shutdown { ack: shutdown_tx })
            .is_ok()
        {
            let _ = shutdown_rx.recv_timeout(SHUTDOWN_ACK_TIMEOUT);
        }
    }

    fn handle_s2s_event(&mut self, session_id: u64, event: S2sBridgeEvent) {
        if session_id != self.s2s_session_seq || self.machine.state() != VoiceState::Awake {
            return;
        }
        match event {
            S2sBridgeEvent::Transcript(text) => {
                self.broadcast(&DaemonEvent::Transcript { text });
            }
            S2sBridgeEvent::AssistantDelta(text) => {
                self.broadcast(&DaemonEvent::AssistantDelta { text });
            }
            S2sBridgeEvent::ThinkingStarted => {
                self.last_detail = Some("thinking".to_owned());
                self.set_turn_phase(TurnPhase::Thinking);
            }
            S2sBridgeEvent::SpeakingStarted => {
                self.last_detail = Some("speaking".to_owned());
                self.set_turn_phase(TurnPhase::Speaking);
            }
            S2sBridgeEvent::TurnCompleted { full_reply } => {
                self.last_detail = Some("turn completed".to_owned());
                self.broadcast(&DaemonEvent::TurnCompleted { reply: full_reply });
                if self.turn_phase == TurnPhase::Speaking {
                    let _ = self.audio_tx.try_send(AudioControl::CheckPlaybackDrained);
                } else {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            S2sBridgeEvent::ServerBargeIn { generation } => {
                tracing::info!(generation, "xAI S2S server VAD barge-in triggered");
                self.last_detail = Some("barge-in".to_owned());
                self.broadcast(&DaemonEvent::BargeIn);
                self.set_turn_phase(TurnPhase::Listening);
            }
            S2sBridgeEvent::Error(message) => {
                self.last_detail = Some(message.clone());
                self.broadcast(&DaemonEvent::Error { message });
                if self.turn_phase != TurnPhase::Listening {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
        }
    }

    fn reload_soul(&mut self) -> Status {
        let result = self.soul_dir.load();
        self.soul_status = SoulStatus::from_result(&result);
        match result {
            Ok(pack) => {
                self.loaded_pack = Some(pack);
                if self.machine.state() == VoiceState::Awake {
                    self.soul_reload_pending = true;
                    self.last_detail =
                        Some("soul reloaded; applies on next transition to awake".to_owned());
                } else {
                    self.soul_reload_pending = false;
                    self.last_detail = Some("soul pack reloaded".to_owned());
                }
            }
            Err(error) => {
                self.loaded_pack = None;
                self.soul_reload_pending = true;
                self.last_detail = Some(format!("soul reload invalid: {error}"));
            }
        }
        self.broadcast_state_changed();
        self.status(None)
    }

    fn handle_worker_event(&mut self, turn_id: u64, event: TurnEvent) {
        if turn_id != self.turn_seq || self.machine.state() != VoiceState::Awake {
            return;
        }
        match event {
            TurnEvent::Transcript(text) => {
                self.broadcast(&DaemonEvent::Transcript { text });
            }
            TurnEvent::AssistantDelta(text) => {
                self.broadcast(&DaemonEvent::AssistantDelta { text });
            }
            TurnEvent::ToolCallStarted { name, .. } => {
                self.last_detail = Some(format!("running tool: {name}"));
            }
            TurnEvent::ToolCallFinished { name, ok, .. } => {
                self.last_detail = Some(if ok {
                    format!("tool finished: {name}")
                } else {
                    format!("tool failed: {name}")
                });
            }
            TurnEvent::SpeakingStarted => {
                self.last_detail = Some("speaking".to_owned());
                self.set_turn_phase(TurnPhase::Speaking);
            }
            TurnEvent::TurnCompleted { full_reply } => {
                self.last_detail = Some("turn completed".to_owned());
                self.broadcast(&DaemonEvent::TurnCompleted { reply: full_reply });
                if self.turn_phase == TurnPhase::Speaking {
                    // FIFO barrier: audio_loop drains all queued EnqueuePcm16k chunks
                    // first, then reports PlaybackDrained once speaker playback finishes.
                    let _ = self.audio_tx.try_send(AudioControl::CheckPlaybackDrained);
                } else {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
            TurnEvent::TurnCancelled => {
                if self.turn_phase != TurnPhase::Listening {
                    self.set_turn_phase(TurnPhase::Listening);
                }
            }
        }
    }

    fn set_turn_phase(&mut self, phase: TurnPhase) {
        if self.turn_phase != phase {
            self.turn_phase = phase;
            let _ = self.audio_tx.send(AudioControl::SetTurnPhase(phase));
            self.broadcast(&DaemonEvent::TurnPhaseChanged { phase });
        }
    }

    fn broadcast_state_changed(&mut self) {
        self.broadcast(&DaemonEvent::StateChanged {
            state: to_ipc_state(self.machine.state()),
            turn_phase: self.turn_phase,
            mic_muted: self.mic_muted,
            soul_ready: self.soul_status.is_valid(),
            capture_running: self.capture_running,
            detail: self.last_detail.clone(),
            backend: self.backend,
            xai_signed_in: self.s2s_provider.is_signed_in(),
            xai_voice: self.xai_voice.clone(),
        });
    }

    fn broadcast(&mut self, event: &DaemonEvent) {
        if self.subscribers.is_empty() {
            return;
        }
        let is_level = matches!(event, DaemonEvent::AudioLevel { .. });
        let mut dead = Vec::new();
        for (&id, tx) in &self.subscribers {
            match tx.try_send(ServerMessage::Event {
                body: event.clone(),
            }) {
                Ok(()) => {}
                Err(TrySendError::Disconnected(_)) => dead.push(id),
                Err(TrySendError::Full(_)) => {
                    if !is_level {
                        tracing::debug!(client_id = id, "dropping IPC event for slow subscriber");
                    }
                }
            }
        }
        for id in dead {
            self.subscribers.remove(&id);
        }
    }

    fn status(&self, setup: Option<SetupStatus>) -> Status {
        Status {
            state: to_ipc_state(self.machine.state()),
            turn_phase: self.turn_phase,
            capture_running: self.capture_running,
            capture_level: if self.capture_running {
                self.last_capture_level
            } else {
                None
            },
            mic_muted: self.mic_muted,
            soul_reload_pending: self.soul_reload_pending,
            soul: Some(SoulReport {
                ok: self.soul_status.is_valid(),
                reason: self.soul_status.reason().map(str::to_owned),
            }),
            setup,
            detail: self.last_detail.clone(),
            build: Some(build_stamp()),
            backend: self.backend,
            xai_signed_in: self.s2s_provider.is_signed_in(),
            xai_voice: self.xai_voice.clone(),
            soul_dir: Some(self.soul_dir.path().display().to_string()),
            barge_in: Some(self.current_barge_in_settings()),
            phrases: Some(self.current_phrases_settings()),
            tools: Some(self.current_tools_settings()),
            pending_confirm: self.pending_confirm.clone(),
            cascaded_settings: Some(self.cascaded_config.to_ipc()),
            provider_keys: Some(self.key_store.all_status_dtos()),
        }
    }
}

fn start_capture_sync(audio_tx: &SyncSender<AudioControl>) -> bool {
    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
    if audio_tx
        .send(AudioControl::StartCapture { ack: Some(ack_tx) })
        .is_err()
    {
        return false;
    }
    match ack_rx.recv_timeout(CONTROL_ACK_TIMEOUT) {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to start audio capture");
            false
        }
        Err(_) => false,
    }
}

const fn to_ipc_state(state: VoiceState) -> IpcVoiceState {
    match state {
        VoiceState::Sleep => IpcVoiceState::Sleep,
        VoiceState::Awake => IpcVoiceState::Awake,
        VoiceState::Hibernate => IpcVoiceState::Hibernate,
    }
}

fn map_state_error(command: Command, error: StateError) -> IpcError {
    match error {
        StateError::IllegalTransition {
            from,
            event,
            reason,
        } => IpcError::IllegalTransition {
            from: to_ipc_state(from),
            command,
            reason: format!("{event} rejected: {reason}"),
        },
        StateError::Cooldown { remaining, .. } => IpcError::Cooldown {
            command,
            remaining_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
            detail: Some("phrase cooldown active".to_owned()),
        },
        StateError::ToolsForbidden { state } => IpcError::IllegalTransition {
            from: to_ipc_state(state),
            command,
            reason: format!("acting forbidden while {state}"),
        },
    }
}
