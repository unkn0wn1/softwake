//! Softwake Phase-1 event-driven local voice daemon (`softwaked`).
//!
//! Strictly scoped to local **Sleep -> Wake -> Duplex Conversation (with AEC
//! barge-in) -> Sleep** (ADR-0054):
//!
//! - [`audio_loop`]: Real-time 10 ms DSP thread (`FullDuplexProcessor` WebRTC
//!   AEC3 + `SleepGate` Silero VAD/KWS + `<20 ms` barge-in + `TurnDetector`).
//! - [`supervisor`]: State actor owning `softwake-state::Machine`, four-file
//!   `softwake-soul`, and push-event IPC subscribers. Always boots in `Sleep`
//!   with zero network I/O.
//! - [`worker`]: Conversation worker streaming `STT -> LLM -> Kokoro TTS` into
//!   [`PlaybackAudioSink`] without ever blocking the audio or supervisor threads.
//! - [`setup`] & [`doctor`]: One-command local model provisioning and consumer
//!   hardware / Intel Arc Vulkan diagnostics.

pub mod audio_loop;
pub mod audio_sink;
pub mod cascaded;
pub mod cli;
pub mod config;
pub mod doctor;
pub mod s2s_bridge;
pub mod serve;
pub mod setup;
pub mod supervisor;
pub mod tools_runtime;
pub mod worker;

pub use audio_loop::BargeInConfig;
pub use audio_sink::{
    ActiveCancel, AudioControl, AwakeAudioMode, DirectPlaybackSink, PlaybackAudioSink,
};
pub use cascaded::{
    DEFAULT_OPENAI_LLM_MODEL, DEFAULT_OPENROUTER_LLM_MODEL, DEFAULT_XAI_LLM_MODEL,
    DEFAULT_XAI_STT_MODEL, DEFAULT_XAI_TTS_MODEL, LazySharedStt, LazySharedTts, LocalLlmFactory,
    OPENAI_LLM_API_BASE, OPENROUTER_API_BASE, ProviderKeyStoreConfig, SwappableConversationEngine,
    provider_key_source_str, provider_key_status_to_dto, required_llm_provider_key,
    required_stt_provider_key, required_tts_provider_key, validate_cascaded_credentials,
};
pub use cli::execute;
pub use config::{
    CASCADED_LLM_PROVIDERS, CASCADED_STT_PROVIDERS, CASCADED_TTS_PROVIDERS, CONFIG_FILE_NAME,
    DEFAULT_CONFIRM_TIMEOUT_SECS, DEFAULT_SHELL_TIMEOUT_SECS, MAX_CONFIRM_TIMEOUT_SECS,
    MAX_SHELL_TIMEOUT_SECS, MIN_CONFIRM_TIMEOUT_SECS, MIN_SHELL_TIMEOUT_SECS,
    PersistedBargeInConfig, PersistedCascadedConfig, PersistedOrcaConfig, PersistedPhrasesConfig,
    PersistedToolsConfig, PersistedVisionConfig, USER_CONFIG_VERSION, UserConfig,
    default_config_dir, default_config_path, load as load_config, load_from as load_config_from,
    save as save_config, save_to as save_config_to, shell_mode_from_wire, shell_mode_to_wire,
    tool_policy_override_from_wire, tool_policy_override_to_wire, tool_tier_to_wire,
    validate_barge_in, validate_cascaded, validate_phrases, validate_tools,
};
pub use doctor::{
    CascadedDoctorStatus, CascadedStageStatus, DoctorOptions, DoctorReport, VisionDoctorStatus,
    build_cascaded_doctor_status, format_doctor_report, run_doctor,
};
pub use s2s_bridge::{
    LiveS2sProvider, S2sBridgeEvent, S2sBridgeHandle, S2sProvider, S2sSessionConfig,
};
pub use serve::{ServeError, ServeOptions, run as run_serve, serve_with_handle};
pub use setup::{
    AssetArchiveFormat, DEFAULT_LLM_URL, OrtArchiveSpec, PlannedAsset, SetupError, SetupOptions,
    SetupReport, SttChoice, check_setup_status, ensure_default_soul_pack, format_setup_report,
    ort_archive_for_target, run_setup,
};
pub use supervisor::{
    ActorDaemon, DaemonHandle, SupervisorConfig, SupervisorMsg, WakeDetectorFactory,
};
pub use tools_runtime::{DaemonToolDispatcher, ToolsBackends, ToolsRuntime};
pub use worker::{
    BoxLlm, BoxStt, BoxTts, ConfirmationTranscriber, DaemonConversationEngine, LocalEngineAdapter,
    MissingStt, SharedStt, SilentTts, TextOverrideStt, WorkerCmd,
};

/// Compile-time daemon build stamp (`0.1.0 · abc1234 · stamp`).
#[must_use]
pub fn build_stamp() -> String {
    format!(
        "{} · {} · {}",
        env!("SOFTWAKE_DAEMON_VERSION"),
        env!("SOFTWAKE_DAEMON_GIT_SHA"),
        env!("SOFTWAKE_DAEMON_BUILT_AT"),
    )
}
