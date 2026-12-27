//! Event-driven IPC server and production backend assembly for `softwaked serve`.
//!
//! Binds the local IPC endpoint (Unix domain socket on Linux/macOS, localhost
//! TCP port file on Windows) and bridges client connections cleanly onto the
//! Supervisor actor's bounded channels with zero shared runtime mutexes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;

use softwake_audio::{AudioDuplex, MockAudioDuplex, PlaybackControl};
use softwake_ipc::{
    ClientMessage, Command, IpcStream, Listener, ResponseBody, ServerConnection, ServerMessage,
    SocketError, VoiceBackend, connect_stream, resolve_socket_path,
};
use softwake_soul::SoulDir;
use softwake_state::CooldownConfig;
use softwake_voice::{
    GpuBackend, LlamaServerConfig, LlamaServerManager, LlamaServerMode, LocalLlmClient,
    LocalLlmConfig, ManagedLlmBackend, MockLlm, MockStt, MockTts, TurnDetector,
    VadSilenceTurnDetector, XAI_S2S_DEFAULT_SPEED, XAI_S2S_DEFAULT_VOICE, XAI_S2S_MODEL_DEFAULT,
    normalize_chat_completions_url,
};
use softwake_wake::{
    DefaultPhrases, EnergyFallbackVad, NullDetector, SleepGate, VadEngine, WakeDetector,
    softwake_data_dir,
};

use crate::audio_loop::BargeInConfig;
use crate::cascaded::{
    LazySharedStt, LazySharedTts, LocalLlmFactory, ProviderKeyStoreConfig,
    SwappableConversationEngine,
};
use crate::config::{PersistedCascadedConfig, PersistedToolsConfig, default_config_path};
use crate::doctor::{find_on_path, llama_server_binary_name};
use crate::s2s_bridge::LiveS2sProvider;
use crate::setup::{DEFAULT_LLM_URL, detect_installed_gguf};
use crate::supervisor::{ActorDaemon, DaemonHandle, SupervisorConfig};
use crate::worker::{BoxLlm, BoxStt, BoxTts, MissingStt, SilentTts};

const CLIENT_WRITER_CAP: usize = 128;

/// Errors starting or running `softwaked serve`.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// Socket path resolution or bind failed.
    #[error(transparent)]
    Socket(#[from] SocketError),
}

/// Runtime options for `softwaked serve`.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// Optional explicit IPC socket / port-file path.
    pub socket: Option<PathBuf>,
    /// Four-file soul pack directory.
    pub soul_dir: SoulDir,
    /// Local model data directory (`<data>/vad`, `kws`, `turn`, `asr`, `tts`, `llm`).
    pub data_dir: PathBuf,
    /// Optional external OpenAI-compatible LLM endpoint URL (e.g. Ollama / llama-server).
    pub llm_url: Option<String>,
    /// Model name sent in OpenAI-compatible chat payloads.
    pub llm_model: String,
    /// Optional explicit `llama-server` executable path.
    pub llama_bin: Option<PathBuf>,
    /// Optional explicit `.gguf` model file path for managed `llama-server`.
    pub gguf_path: Option<PathBuf>,
    /// GPU acceleration profile for managed `llama-server` (`Auto`, `Vulkan`, `Metal`, `Cpu`).
    pub gpu_backend: GpuBackend,
    /// Context window passed via `--ctx-size` to managed `llama-server` (default `4096`).
    pub ctx_size: u32,
    /// Optional explicit `llama-server --device` name (also reads `SOFTWAKE_LLAMA_DEVICE`).
    pub llama_device: Option<String>,
    /// Keep managed `llama-server` resident across `Sleep` transitions (`false` stops it for zero idle VRAM).
    pub keep_llm_warm: bool,
    /// Force `MockAudioDuplex` instead of opening native OS audio hardware.
    pub mock_audio: bool,
    /// Force mock STT/LLM/TTS engines (useful for offline UI testing).
    pub mock_voice: bool,
    /// Active awake voice backend (`local`, `cascaded`, or `xai-s2s`).
    pub backend: VoiceBackend,
    /// Configured xAI S2S voice name (`eve`, `ara`, `leo`, `rex`, `sal`).
    pub xai_voice: String,
    /// Playback barge-in gating, echo tail, and optional manual AEC3 delay config.
    pub barge_in: BargeInConfig,
    /// Validated wake, sleep, and hibernate phrases loaded into the Sleep Gate KWS.
    pub phrases: DefaultPhrases,
    /// Guarded Phase 2 tools, Orca bridge, allowlisted apps, MCP, and vision config.
    pub tools: PersistedToolsConfig,
    /// Modular cascaded voice pipeline configuration (`Listen` / `Think` / `Speak`).
    pub cascaded: PersistedCascadedConfig,
    /// Optional path to `config.json` for persisting live IPC setting updates.
    pub config_path: Option<PathBuf>,
}

impl ServeOptions {
    /// Build default serve options using XDG / `AppData` directories.
    #[must_use]
    pub fn with_defaults(soul_dir: SoulDir) -> Self {
        let env_llm_url = std::env::var("SOFTWAKE_LLM_URL")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let env_llama_device = std::env::var("SOFTWAKE_LLAMA_DEVICE")
            .ok()
            .filter(|v| !v.trim().is_empty());
        Self {
            socket: None,
            soul_dir,
            data_dir: softwake_data_dir(),
            llm_url: env_llm_url,
            llm_model: "local-model".to_owned(),
            llama_bin: None,
            gguf_path: None,
            gpu_backend: GpuBackend::Auto,
            ctx_size: 4096,
            llama_device: env_llama_device,
            keep_llm_warm: false,
            mock_audio: false,
            mock_voice: false,
            backend: VoiceBackend::Local,
            xai_voice: XAI_S2S_DEFAULT_VOICE.to_owned(),
            barge_in: BargeInConfig::default(),
            phrases: DefaultPhrases::default(),
            tools: PersistedToolsConfig::default(),
            cascaded: PersistedCascadedConfig::default(),
            config_path: default_config_path(),
        }
    }
}

/// Bind the IPC socket, spawn the 3-thread actor daemon (booting strictly in
/// `Sleep` with zero network I/O), install Ctrl-C / SIGTERM handlers, and serve
/// clients until stopped.
///
/// # Errors
///
/// Returns [`ServeError`] if the socket path cannot be resolved or bound.
pub fn run(options: &ServeOptions) -> Result<(), ServeError> {
    let path = resolve_socket_path(options.socket.as_deref())?;
    let listener = Listener::bind(&path)?;
    tracing::info!(socket = %path.display(), "softwaked IPC listener bound");

    let daemon = build_production_daemon(options);
    let stop = Arc::new(AtomicBool::new(false));
    install_signal_handler(Arc::clone(&stop), path);
    serve_until_stopped(listener, daemon, &stop)
}

fn install_signal_handler(stop: Arc<AtomicBool>, wake_path: PathBuf) {
    if let Err(err) = ctrlc::set_handler(move || {
        stop.store(true, Ordering::SeqCst);
        let _ = connect_stream(&wake_path);
    }) {
        tracing::warn!(error = %err, "failed to install Ctrl-C / SIGTERM handler");
    }
}

fn serve_until_stopped(
    listener: Listener,
    daemon: ActorDaemon,
    stop: &Arc<AtomicBool>,
) -> Result<(), ServeError> {
    let res = serve_with_handle(&listener, &daemon.handle(), stop);
    daemon.shutdown();
    drop(listener);
    res
}

/// Serve IPC clients on `listener` backed by an already-running [`DaemonHandle`].
///
/// Used by both production `softwaked serve` and deterministic E2E integration tests.
///
/// # Errors
///
/// Returns [`ServeError::Socket`] on unrecoverable accept errors.
pub fn serve_with_handle(
    listener: &Listener,
    handle: &DaemonHandle,
    stop: &Arc<AtomicBool>,
) -> Result<(), ServeError> {
    static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

    while !stop.load(Ordering::Acquire) {
        let stream = match listener.accept() {
            Ok(stream) => stream,
            Err(error) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                return Err(ServeError::Socket(error));
            }
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        let handle_ref = handle.clone();
        let _ = thread::Builder::new()
            .name(format!("softwaked-ipc-{client_id}"))
            .spawn(move || handle_client(client_id, stream, &handle_ref));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn handle_client(client_id: u64, stream: IpcStream, handle: &DaemonHandle) {
    let Ok(conn) = ServerConnection::handshake(stream) else {
        return;
    };
    let (mut reader, mut writer) = conn.split();
    let (writer_tx, writer_rx) = mpsc::sync_channel::<ServerMessage>(CLIENT_WRITER_CAP);

    // Dedicated per-client writer thread so slow readers never stall Supervisor.
    let writer_thread = thread::Builder::new()
        .name(format!("softwaked-ipc-tx-{client_id}"))
        .spawn(move || {
            while let Ok(msg) = writer_rx.recv() {
                if writer.write(&msg).is_err() {
                    break;
                }
            }
        })
        .ok();

    let mut subscribed = false;

    while let Ok(message) = reader.read() {
        let response = match message {
            ClientMessage::Hello { .. } => continue,
            ClientMessage::Request {
                id,
                command: Command::SubscribeEvents,
            } => {
                let body = match handle.subscribe(client_id, writer_tx.clone()) {
                    Ok(status) => {
                        subscribed = true;
                        ResponseBody::ok(status)
                    }
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::Request { id, command } => {
                let body = match handle.command(command) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SetMicMute { id, muted } => {
                let body = match handle.set_mic_mute(muted) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SendTextTurn { id, text } => {
                let body = match handle.send_text_turn(text) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SetBackend { id, backend, voice } => {
                let body = match handle.set_backend(backend, voice) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SetBargeIn { id, barge_in } => {
                let body = match handle.set_barge_in(barge_in) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SetPhrases { id, phrases } => {
                let body = match handle.set_phrases(phrases) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::RespondToolConfirm {
                id,
                call_id,
                approved,
                always_allow,
            } => {
                let body =
                    match handle.respond_tool_confirm_with_options(call_id, approved, always_allow)
                    {
                        Ok(status) => ResponseBody::ok(status),
                        Err(error) => ResponseBody::Err { error },
                    };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SetToolsSettings { id, tools } => {
                let body = match handle.set_tools_settings(tools) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SetCascadedSettings { id, settings } => {
                let body = match handle.set_cascaded_settings(settings) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::GetProviderKeyStatuses { id } => {
                let body = match handle.get_provider_key_statuses() {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::SetProviderKey {
                id,
                provider,
                api_key,
            } => {
                let body = match handle.set_provider_key(provider, api_key) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
            ClientMessage::RemoveProviderKey { id, provider } => {
                let body = match handle.remove_provider_key(provider) {
                    Ok(status) => ResponseBody::ok(status),
                    Err(error) => ResponseBody::Err { error },
                };
                ServerMessage::Response { id, body }
            }
        };

        if writer_tx.send(response).is_err() {
            break;
        }
    }

    if subscribed {
        handle.unsubscribe(client_id);
    }
    drop(writer_tx);
    if let Some(t) = writer_thread {
        let _ = t.join();
    }
}

struct BoxAudioDuplex(Box<dyn AudioDuplex<Error = softwake_audio::AudioError> + Send>);

impl softwake_audio::AudioPlayback for BoxAudioDuplex {
    type Error = softwake_audio::AudioError;

    fn enqueue_16k(&mut self, samples: &[f32], generation: u64) -> Result<usize, Self::Error> {
        self.0.enqueue_16k(samples, generation)
    }

    fn enqueue_pcm(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        generation: u64,
    ) -> Result<usize, Self::Error> {
        self.0.enqueue_pcm(samples, sample_rate_hz, generation)
    }

    fn flush(&mut self) -> u64 {
        self.0.flush()
    }

    fn is_playing(&self) -> bool {
        self.0.is_playing()
    }

    fn generation(&self) -> u64 {
        self.0.generation()
    }
}

impl AudioDuplex for BoxAudioDuplex {
    fn start(&mut self) -> Result<(), softwake_audio::AudioError> {
        self.0.start()
    }

    fn stop(&mut self) -> Result<(), softwake_audio::AudioError> {
        self.0.stop()
    }

    fn is_running(&self) -> bool {
        self.0.is_running()
    }

    fn poll_capture_frame(
        &mut self,
    ) -> Result<Option<softwake_audio::CapturedFrame>, softwake_audio::AudioError> {
        self.0.poll_capture_frame()
    }

    fn poll_render_reference(&mut self) -> Option<[f32; softwake_audio::FRAME_SAMPLES]> {
        self.0.poll_render_reference()
    }

    fn dropped_capture_frames(&self) -> u64 {
        self.0.dropped_capture_frames()
    }

    fn dropped_render_frames(&self) -> u64 {
        self.0.dropped_render_frames()
    }

    fn estimated_delay_ms(&self) -> Option<i32> {
        self.0.estimated_delay_ms()
    }

    fn ring_drop_counts(&self) -> (u64, u64, u64) {
        self.0.ring_drop_counts()
    }

    fn buffered_render_frames(&self) -> usize {
        self.0.buffered_render_frames()
    }

    fn buffered_capture_frames(&self) -> usize {
        self.0.buffered_capture_frames()
    }
}

struct BoxVad(Box<dyn VadEngine + Send>);

impl VadEngine for BoxVad {
    fn process_frame(&mut self, samples_f32: &[f32; 160]) -> softwake_wake::VadDecision {
        self.0.process_frame(samples_f32)
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

struct BoxTurnDetector(Box<dyn TurnDetector + Send>);

impl TurnDetector for BoxTurnDetector {
    fn is_turn_complete(
        &mut self,
        pcm_16khz: &[f32],
        trailing_silence_ms: u32,
    ) -> Result<softwake_voice::TurnDecision, softwake_voice::VoiceError> {
        self.0.is_turn_complete(pcm_16khz, trailing_silence_ms)
    }
}

fn build_production_daemon(options: &ServeOptions) -> ActorDaemon {
    let (duplex, playback_ctrl, audio_label) = open_audio_backend(options.mock_audio);
    let (vad, vad_label) = build_vad(&options.data_dir);
    let (barge_in_vad, barge_in_vad_label) =
        build_barge_in_vad(&options.data_dir, &options.barge_in);
    let (wake, kws_label) = build_wake_detector(&options.data_dir, &options.phrases);
    let sleep_gate = SleepGate::new(vad, wake);
    let (turn_detector, turn_label) = build_turn_detector(&options.data_dir);
    let key_store = ProviderKeyStoreConfig::default();
    let (engine, llm_endpoint, stt_label, llm_label, tts_label) =
        build_conversation_engine(options, key_store.clone());

    tracing::info!(
        state = "sleep",
        backend = %options.backend,
        xai_voice = %options.xai_voice,
        cascaded_stt = %options.cascaded.stt_provider,
        cascaded_llm = %options.cascaded.llm_provider,
        cascaded_tts = %options.cascaded.tts_provider,
        audio = %audio_label,
        vad = %vad_label,
        barge_in_vad = %barge_in_vad_label,
        barge_in_enabled = options.barge_in.enabled,
        barge_in_ms = options.barge_in.hold_ms,
        barge_in_rms = options.barge_in.min_rms,
        barge_in_threshold = options.barge_in.vad_threshold,
        aec_delay_ms = ?options.barge_in.aec_delay_ms,
        wake_phrases = options.phrases.wake.len(),
        sleep_phrases = options.phrases.sleep.len(),
        hibernate_phrases = options.phrases.hibernate.len(),
        kws = %kws_label,
        turn = %turn_label,
        stt = %stt_label,
        llm = %llm_label,
        tts = %tts_label,
        soul_dir = %options.soul_dir.path().display(),
        data_dir = %options.data_dir.display(),
        "softwaked ready in Sleep state"
    );

    let sup_cfg = SupervisorConfig {
        soul_dir: options.soul_dir.clone(),
        data_dir: options.data_dir.clone(),
        llm_endpoint,
        cooldowns: CooldownConfig::default(),
        backend: options.backend,
        xai_voice: options.xai_voice.clone(),
        xai_speed: XAI_S2S_DEFAULT_SPEED,
        xai_model: XAI_S2S_MODEL_DEFAULT.to_owned(),
        barge_in: options.barge_in.clone(),
        phrases: options.phrases.clone(),
        tools: options.tools.clone(),
        cascaded: options.cascaded.clone(),
        key_store,
        config_path: options.config_path.clone(),
    };

    ActorDaemon::spawn_with_options(
        sup_cfg,
        duplex,
        playback_ctrl,
        sleep_gate,
        turn_detector,
        engine,
        barge_in_vad,
        Arc::new(LiveS2sProvider::default()),
    )
}

fn open_audio_backend(force_mock: bool) -> (BoxAudioDuplex, PlaybackControl, &'static str) {
    #[cfg(any(feature = "cpal-native", target_os = "windows", target_os = "macos"))]
    if !force_mock {
        match softwake_audio::CpalDuplex::open(&softwake_audio::CpalConfig::default()) {
            Ok(cpal) => {
                let ctrl = cpal.playback_control();
                tracing::info!("opened native cpal full-duplex audio backend");
                return (BoxAudioDuplex(Box::new(cpal)), ctrl, "cpal-native");
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "native cpal audio unavailable; falling back to MockAudioDuplex"
                );
            }
        }
    }
    let _ = force_mock;
    let mock = MockAudioDuplex::new();
    let ctrl = mock.playback_control();
    (BoxAudioDuplex(Box::new(mock)), ctrl, "mock")
}

fn build_vad(data_dir: &Path) -> (BoxVad, &'static str) {
    #[cfg(feature = "sherpa-local")]
    {
        let vad_path = softwake_wake::SILERO_VAD_MODEL
            .install_dir(data_dir)
            .join("silero_vad.onnx");
        if vad_path.is_file() {
            let cfg = softwake_wake::SileroVadConfig {
                model_path: vad_path.clone(),
                ..softwake_wake::SileroVadConfig::default()
            };
            match softwake_wake::SherpaSileroVad::new(cfg) {
                Ok(vad) => {
                    tracing::info!(path = %vad_path.display(), "loaded Silero VAD v5");
                    return (BoxVad(Box::new(vad)), "silero-vad-v5");
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Silero VAD init failed; using EnergyFallbackVad");
                }
            }
        }
    }
    let _ = data_dir;
    (
        BoxVad(Box::new(EnergyFallbackVad::default())),
        "energy-fallback",
    )
}

pub(crate) fn build_barge_in_vad(
    data_dir: &Path,
    barge_in: &BargeInConfig,
) -> (Option<Box<dyn VadEngine + Send>>, &'static str) {
    if !barge_in.enabled {
        return (None, "disabled");
    }
    #[cfg(feature = "sherpa-local")]
    {
        let vad_path = softwake_wake::SILERO_VAD_MODEL
            .install_dir(data_dir)
            .join("silero_vad.onnx");
        if vad_path.is_file() {
            // SileroVadConfig validates threshold strictly inside (0.0, 1.0).
            let threshold = barge_in.vad_threshold.clamp(0.05, 0.99);
            let cfg = softwake_wake::SileroVadConfig {
                model_path: vad_path.clone(),
                threshold,
                min_silence_duration: 0.08,
                min_speech_duration: 0.06,
                ..softwake_wake::SileroVadConfig::default()
            };
            match softwake_wake::SherpaSileroVad::new(cfg) {
                Ok(vad) => {
                    tracing::info!(
                        path = %vad_path.display(),
                        threshold,
                        min_silence_s = 0.08,
                        min_speech_s = 0.06,
                        "loaded dedicated playback barge-in Silero VAD v5"
                    );
                    return (Some(Box::new(vad)), "silero-barge-in");
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "dedicated barge-in Silero VAD init failed; falling back to primary VAD"
                    );
                }
            }
        }
    }
    let _ = data_dir;
    (None, "primary-fallback")
}

fn build_wake_detector(
    data_dir: &Path,
    phrases: &DefaultPhrases,
) -> (Box<dyn WakeDetector + Send>, &'static str) {
    match build_wake_detector_strict(data_dir, phrases) {
        Ok(Some(detector)) => (detector, "sherpa-zipformer"),
        Ok(None) => (Box::new(NullDetector), "disabled"),
        Err(err) => {
            tracing::warn!(error = %err, "sherpa-onnx KWS init failed; using NullDetector");
            (Box::new(NullDetector), "disabled")
        }
    }
}

/// Strictly validate BPE encoding and build a live KWS [`WakeDetector`] off the
/// audio thread.
///
/// - Returns `Ok(Some(detector))` when `sherpa-local` is enabled and KWS weights
///   are installed.
/// - Returns `Ok(None)` (with a `tracing::warn!`) when KWS weights are not yet
///   installed (after verifying `tokens.txt` BPE encoding if present).
/// - Returns `Err(reason)` if any phrase fails BPE encoding or engine init fails.
pub(crate) fn build_wake_detector_strict(
    data_dir: &Path,
    phrases: &DefaultPhrases,
) -> Result<Option<Box<dyn WakeDetector + Send>>, String> {
    let kws_dir = softwake_wake::KWS_ZIPFORMER_MODEL.install_dir(data_dir);
    #[cfg(feature = "sherpa-local")]
    {
        if softwake_wake::KWS_ZIPFORMER_MODEL.is_installed(data_dir) {
            let thresholds = softwake_wake::KwsThresholds::default();
            let kws =
                softwake_wake::SherpaKwsDetector::try_new(&kws_dir, phrases.clone(), thresholds)
                    .map_err(|err| err.to_string())?;
            tracing::info!(dir = %kws_dir.display(), "loaded sherpa-onnx KWS");
            return Ok(Some(Box::new(kws)));
        }
        // Even if ONNX files aren't all installed, check tokens.txt BPE if present.
        validate_kws_tokens_if_present(&kws_dir, phrases)?;
        tracing::warn!(
            dir = %kws_dir.display(),
            "KWS weights not installed; skipping live KWS detector reload"
        );
        Ok(None)
    }
    #[cfg(not(feature = "sherpa-local"))]
    {
        validate_kws_tokens_if_present(&kws_dir, phrases)?;
        tracing::warn!(
            dir = %kws_dir.display(),
            "KWS sherpa-local feature not enabled; skipping live KWS detector reload"
        );
        Ok(None)
    }
}

fn validate_kws_tokens_if_present(kws_dir: &Path, phrases: &DefaultPhrases) -> Result<(), String> {
    let tokens_path = kws_dir.join(softwake_wake::models::KWS_TOKENS_FILENAME);
    if !tokens_path.is_file() {
        return Ok(());
    }
    let tokens_text = std::fs::read_to_string(&tokens_path).map_err(|err| {
        format!(
            "failed to read KWS token table {}: {err}",
            tokens_path.display()
        )
    })?;
    let pieces = softwake_wake::parse_token_pieces(&tokens_text);
    if pieces.is_empty() {
        return Err(format!(
            "KWS token table is empty: {}",
            tokens_path.display()
        ));
    }
    let bpe_model_path = kws_dir.join(softwake_wake::models::KWS_BPE_MODEL_FILENAME);
    if bpe_model_path.is_file() {
        let bpe_bytes = std::fs::read(&bpe_model_path).map_err(|err| {
            format!(
                "failed to read KWS SentencePiece model {}: {err}",
                bpe_model_path.display()
            )
        })?;
        let unigram = softwake_wake::UnigramModel::from_bytes(&bpe_bytes, &pieces)
            .map_err(|err| err.to_string())?;
        tracing::debug!(
            path = %bpe_model_path.display(),
            vocab_size = unigram.len(),
            "validating KWS keywords with SentencePiece Unigram Viterbi bpe.model"
        );
        unigram
            .build_keywords_buf(phrases)
            .map_err(|err| err.to_string())?;
    } else {
        tracing::debug!(
            dir = %kws_dir.display(),
            "bpe.model absent; validating KWS keywords with greedy longest-piece BPE encoding"
        );
        softwake_wake::build_keywords_buf(&pieces, phrases).map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn build_turn_detector(data_dir: &Path) -> (BoxTurnDetector, &'static str) {
    #[cfg(feature = "smart-turn")]
    {
        let turn_dir =
            crate::setup::voice_model_target_dir(data_dir, &softwake_voice::SMART_TURN_V3_2_CPU);
        let model_path = turn_dir.join("smart-turn-v3.2-cpu.onnx");
        if model_path.is_file() {
            let mut cfg = softwake_voice::SmartTurnConfig::new(&model_path);
            let ort_path = softwake_voice::discover_ort_dylib(data_dir)
                .unwrap_or_else(|| softwake_voice::managed_ort_dylib_path(data_dir));
            cfg.ort_dylib_path = Some(ort_path.clone());
            match softwake_voice::SmartTurnOnnx::load(&cfg) {
                Ok(detector) => {
                    tracing::info!(
                        path = %model_path.display(),
                        ort = %ort_path.display(),
                        "loaded Smart Turn v3.2 ONNX"
                    );
                    return (BoxTurnDetector(Box::new(detector)), "smart-turn-v3.2");
                }
                Err(softwake_voice::VoiceError::ModelMissing { path, detail }) => {
                    tracing::info!(
                        missing = %path.display(),
                        %detail,
                        "Smart Turn v3.2 unavailable; falling back to VadSilenceTurnDetector"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Smart Turn v3.2 load failed; falling back to VadSilenceTurnDetector"
                    );
                }
            }
        }
    }
    let _ = data_dir;
    (
        BoxTurnDetector(Box::new(VadSilenceTurnDetector::default())),
        "vad-silence",
    )
}

fn build_conversation_engine(
    options: &ServeOptions,
    key_store: ProviderKeyStoreConfig,
) -> (SwappableConversationEngine, String, String, String, String) {
    let llm_endpoint = options
        .llm_url
        .clone()
        .unwrap_or_else(|| DEFAULT_LLM_URL.to_owned());

    if options.mock_voice {
        let local_stt =
            LazySharedStt::from_ready(BoxStt(Box::new(MockStt::with_fixed("hello softwake"))));
        let local_tts = LazySharedTts::from_ready(BoxTts(Box::new(MockTts::new(2, 160))));
        let local_llm_factory: LocalLlmFactory = Box::new(|_url, _model| {
            BoxLlm(Box::new(MockLlm::with_fixed_deltas([
                "Hello from Softwake mock voice mode.",
            ])))
        });
        let engine = SwappableConversationEngine::new(
            options.backend,
            &options.cascaded,
            local_stt,
            local_tts,
            local_llm_factory,
            key_store,
        );
        return (
            engine,
            "mock://local".to_owned(),
            "mock".to_owned(),
            "mock".to_owned(),
            "mock".to_owned(),
        );
    }

    let stt_data_dir = options.data_dir.clone();
    let local_stt = LazySharedStt::new(move || build_stt(&stt_data_dir).0);
    let tts_data_dir = options.data_dir.clone();
    let local_tts = LazySharedTts::new(move || build_tts(&tts_data_dir).0);

    let llm_opts = options.clone();
    let local_llm_factory: LocalLlmFactory = Box::new(move |base_url_override, model_override| {
        let mut effective = llm_opts.clone();
        if let Some(url) = base_url_override {
            effective.llm_url = Some(url.to_owned());
        }
        if let Some(model) = model_override {
            model.clone_into(&mut effective.llm_model);
        }
        build_llm(&effective).0
    });

    let engine = SwappableConversationEngine::new(
        options.backend,
        &options.cascaded,
        local_stt,
        local_tts,
        local_llm_factory,
        key_store,
    );

    let (stt_label, llm_label, tts_label) = match options.backend {
        VoiceBackend::Local => (
            "local-lazy".to_owned(),
            "local-llama-lazy".to_owned(),
            "local-lazy".to_owned(),
        ),
        VoiceBackend::Cascaded => (
            format!("cascaded:{}", options.cascaded.stt_provider),
            format!("cascaded:{}", options.cascaded.llm_provider),
            format!("cascaded:{}", options.cascaded.tts_provider),
        ),
        VoiceBackend::XaiS2s => (
            "xai-s2s".to_owned(),
            "xai-s2s".to_owned(),
            "xai-s2s".to_owned(),
        ),
    };

    (engine, llm_endpoint, stt_label, llm_label, tts_label)
}

fn build_stt(data_dir: &Path) -> (BoxStt, String) {
    #[cfg(feature = "sherpa-local")]
    if let Some((spec, dir)) = crate::setup::detect_installed_stt(data_dir) {
        let kind = if spec.id == softwake_voice::PARAKEET_TDT_0_6B_INT8.id {
            softwake_voice::SttModelKind::parakeet_tdt_in_dir(&dir)
        } else {
            softwake_voice::SttModelKind::moonshine_v1_in_dir(&dir)
        };
        let cfg = softwake_voice::SherpaSttConfig::new(kind);
        match softwake_voice::SherpaStt::new(&cfg) {
            Ok(stt) => {
                tracing::info!(model = spec.id, dir = %dir.display(), "loaded sherpa-onnx STT");
                return (BoxStt(Box::new(stt)), spec.id.to_owned());
            }
            Err(err) => {
                tracing::warn!(error = %err, "sherpa-onnx STT init failed");
            }
        }
    }
    (
        BoxStt(Box::new(MissingStt {
            detail: data_dir.join("asr").display().to_string(),
        })),
        "missing".to_owned(),
    )
}

fn build_tts(data_dir: &Path) -> (BoxTts, String) {
    #[cfg(feature = "sherpa-local")]
    if let Some((spec, dir)) = crate::setup::detect_installed_tts(data_dir) {
        let cfg = if spec.id == softwake_voice::KOKORO_MULTI_LANG_V1_0.id {
            softwake_voice::KokoroTtsConfig::multi_lang_in_dir(&dir)
        } else {
            softwake_voice::KokoroTtsConfig::en_v0_19_in_dir(&dir)
        };
        match softwake_voice::SherpaKokoroTts::new(cfg) {
            Ok(tts) => {
                tracing::info!(model = spec.id, dir = %dir.display(), "loaded Kokoro-82M TTS");
                return (BoxTts(Box::new(tts)), spec.id.to_owned());
            }
            Err(err) => {
                tracing::warn!(error = %err, "Kokoro-82M TTS init failed; using SilentTts");
            }
        }
    }
    let _ = data_dir;
    (BoxTts(Box::new(SilentTts)), "silent".to_owned())
}

fn redact_url_for_log(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let host_and_path = rest.split_once('@').map_or(rest, |(_, tail)| tail);
        let without_query = host_and_path
            .split_once('?')
            .map_or(host_and_path, |(head, _)| head);
        format!("{scheme}://{without_query}")
    } else {
        url.split_once('?').map_or(url, |(head, _)| head).to_owned()
    }
}

fn build_llm(options: &ServeOptions) -> (BoxLlm, String, String) {
    if let Some(url) = &options.llm_url {
        let normalized = normalize_chat_completions_url(url);
        let cfg = LocalLlmConfig {
            endpoint: normalized,
            model: options.llm_model.clone(),
            ..LocalLlmConfig::default()
        };
        let manager = LlamaServerManager::new(LlamaServerMode::ExternalEndpoint(url.clone()));
        let backend = ManagedLlmBackend::new(manager, cfg, false);
        let label = format!("external ({})", redact_url_for_log(url));
        return (BoxLlm(Box::new(backend)), url.clone(), label);
    }

    let gguf = options
        .gguf_path
        .clone()
        .or_else(|| detect_installed_gguf(&options.data_dir));
    let llama_bin = options
        .llama_bin
        .clone()
        .or_else(|| find_on_path(llama_server_binary_name()));

    if let (Some(model_path), Some(binary_path)) = (gguf, llama_bin) {
        let mut server_cfg = LlamaServerConfig::new(model_path);
        server_cfg.binary_path = binary_path;
        server_cfg.gpu_backend = options.gpu_backend;
        server_cfg.ctx_size = options.ctx_size;
        server_cfg.device.clone_from(&options.llama_device);
        let base_url = server_cfg.base_url();
        let label = format!(
            "managed llama-server (backend={:?}, ctx={}, device={}, keep_warm={})",
            server_cfg.gpu_backend.resolved(),
            server_cfg.ctx_size,
            server_cfg.device.as_deref().unwrap_or("auto"),
            options.keep_llm_warm,
        );
        let llm_cfg = LocalLlmConfig {
            endpoint: server_cfg.chat_completions_url(),
            model: options.llm_model.clone(),
            ..LocalLlmConfig::default()
        };
        // ManagedLlmBackend is strictly lazy: spawns llama-server ONLY on awake turn,
        // NEVER during Sleep boot. By default stops synchronously on Sleep for zero idle VRAM;
        // `--keep-llm-warm` keeps it resident on 127.0.0.1 for instant next-wake TTFT.
        let stop_on_shutdown = !options.keep_llm_warm;
        let manager = LlamaServerManager::new(LlamaServerMode::Managed(server_cfg));
        let backend = ManagedLlmBackend::new(manager, llm_cfg, stop_on_shutdown);
        return (BoxLlm(Box::new(backend)), base_url, label);
    }

    let cfg = LocalLlmConfig {
        endpoint: normalize_chat_completions_url(DEFAULT_LLM_URL),
        model: options.llm_model.clone(),
        ..LocalLlmConfig::default()
    };
    (
        BoxLlm(Box::new(LocalLlmClient::new(cfg))),
        DEFAULT_LLM_URL.to_owned(),
        format!("external ({DEFAULT_LLM_URL})"),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::thread;

    use softwake_audio::MockAudioDuplex;
    use softwake_ipc::{Client, Command, Listener, VoiceState, connect_stream};
    use softwake_soul::SoulDir;
    use softwake_state::CooldownConfig;
    use softwake_voice::{
        CancelToken, ChatMessage, LlmBackend, MockStt, MockTts, VadSilenceTurnDetector, VoiceError,
    };
    use softwake_wake::{EnergyFallbackVad, NullDetector, SleepGate};

    use super::{serve_until_stopped, validate_kws_tokens_if_present};
    use crate::audio_loop::BargeInConfig;
    use crate::supervisor::{ActorDaemon, SupervisorConfig};
    use crate::worker::LocalEngineAdapter;

    struct ShutdownSpyLlm {
        shutdowns: Arc<AtomicUsize>,
    }

    impl LlmBackend for ShutdownSpyLlm {
        fn stream_chat(
            &mut self,
            _messages: &[ChatMessage],
            _cancel: &CancelToken,
            _on_delta: &mut dyn FnMut(&str),
        ) -> Result<String, VoiceError> {
            Ok("ok".to_owned())
        }

        fn shutdown(&mut self) {
            self.shutdowns.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn stop_flag_exits_serve_loop_runs_shutdown_and_cleans_up_socket() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("softwake-serve-stop-{}-{n}", std::process::id()));
        let soul = root.join("soul");
        let data = root.join("data");
        fs::create_dir_all(&soul).expect("mkdir soul");
        fs::create_dir_all(&data).expect("mkdir data");
        fs::write(soul.join("soul.md"), "Softwake.\n").expect("soul");
        fs::write(soul.join("user.md"), "User.\n").expect("user");
        fs::write(soul.join("rules.md"), "Rules.\n").expect("rules");
        fs::write(soul.join("glossary.md"), "# empty\n").expect("glossary");
        let socket_path = root.join("softwaked.sock");

        let listener = Listener::bind(&socket_path).expect("bind");
        let duplex = MockAudioDuplex::new();
        let playback_ctrl = duplex.playback_control();
        let sleep_gate = SleepGate::new(EnergyFallbackVad::default(), NullDetector);
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let engine = LocalEngineAdapter::new(
            MockStt::with_fixed("hi"),
            ShutdownSpyLlm {
                shutdowns: Arc::clone(&shutdowns),
            },
            MockTts::new(1, 160),
        );
        let daemon = ActorDaemon::spawn(
            SupervisorConfig {
                soul_dir: SoulDir::new(soul),
                data_dir: data,
                llm_endpoint: "http://127.0.0.1:8080".to_owned(),
                cooldowns: CooldownConfig::default(),
                backend: softwake_ipc::VoiceBackend::Local,
                xai_voice: softwake_voice::XAI_S2S_DEFAULT_VOICE.to_owned(),
                xai_speed: softwake_voice::XAI_S2S_DEFAULT_SPEED,
                xai_model: softwake_voice::XAI_S2S_MODEL_DEFAULT.to_owned(),
                barge_in: BargeInConfig::default(),
                phrases: softwake_wake::DefaultPhrases::default(),
                tools: crate::config::PersistedToolsConfig::default(),
                cascaded: crate::config::PersistedCascadedConfig::default(),
                key_store: crate::cascaded::ProviderKeyStoreConfig::default(),
                config_path: None,
            },
            duplex,
            playback_ctrl,
            sleep_gate,
            VadSilenceTurnDetector::default(),
            engine,
        );

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let server = thread::spawn(move || serve_until_stopped(listener, daemon, &stop_bg));

        let mut client = Client::connect(&socket_path).expect("connect");
        let status = client.call(Command::GetStatus).expect("status");
        assert_eq!(status.state, VoiceState::Sleep);
        drop(client);

        // Mirror Ctrl-C / SIGTERM handler: flip stop and wake blocking accept().
        stop.store(true, Ordering::SeqCst);
        let _ = connect_stream(&socket_path);

        server
            .join()
            .expect("serve thread join")
            .expect("clean serve exit");
        assert!(
            shutdowns.load(Ordering::Acquire) >= 1,
            "daemon.shutdown() must tear down conversation engine on stop"
        );
        assert!(
            !socket_path.exists(),
            "listener drop must remove socket / port file on exit"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_kws_tokens_uses_unigram_bpe_model_when_present_and_fails_on_corrupt() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("softwake-serve-kws-bpe-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(
            dir.join("tokens.txt"),
            "<blk> 0\n▁HE 1\nY 2\n▁S 3\nALLY 4\n",
        )
        .expect("tokens");

        let phrases = softwake_wake::DefaultPhrases::from_raw(
            ["hey sally"],
            Vec::<&str>::new(),
            Vec::<&str>::new(),
        )
        .expect("valid phrase");

        // Absent bpe.model -> falls back cleanly to greedy tokens.txt encoding.
        validate_kws_tokens_if_present(&dir, &phrases).expect("greedy fallback succeeds");

        // Corrupt bpe.model -> fails loudly instead of silently falling back.
        fs::write(dir.join("bpe.model"), [0x80_u8; 11]).expect("corrupt bpe");
        let err = validate_kws_tokens_if_present(&dir, &phrases)
            .expect_err("corrupt bpe.model must error");
        assert!(err.contains("bpe.model"));

        // Minimal valid bpe.model containing only ▁HE and Y (cannot encode SALLY) -> fails.
        let mut minimal_bpe = Vec::new();
        for piece in ["▁HE", "Y"] {
            let mut sub = Vec::new();
            sub.push(0x0a); // field 1, len-delimited
            sub.push(u8::try_from(piece.len()).expect("short piece"));
            sub.extend_from_slice(piece.as_bytes());
            sub.push(0x15); // field 2, fixed32
            sub.extend_from_slice(&(-5.0_f32).to_le_bytes());
            minimal_bpe.push(0x0a); // ModelProto field 1, len-delimited
            minimal_bpe.push(u8::try_from(sub.len()).expect("short sub"));
            minimal_bpe.extend_from_slice(&sub);
        }
        fs::write(dir.join("bpe.model"), &minimal_bpe).expect("write partial bpe");
        let encode_err = validate_kws_tokens_if_present(&dir, &phrases)
            .expect_err("missing SALLY pieces in bpe.model must fail");
        assert!(encode_err.contains("hey sally"));

        // Complete valid bpe.model -> succeeds.
        for piece in ["▁S", "ALLY"] {
            let mut sub = Vec::new();
            sub.push(0x0a);
            sub.push(u8::try_from(piece.len()).expect("short piece"));
            sub.extend_from_slice(piece.as_bytes());
            sub.push(0x15);
            sub.extend_from_slice(&(-5.0_f32).to_le_bytes());
            minimal_bpe.push(0x0a);
            minimal_bpe.push(u8::try_from(sub.len()).expect("short sub"));
            minimal_bpe.extend_from_slice(&sub);
        }
        fs::write(dir.join("bpe.model"), &minimal_bpe).expect("write full bpe");
        validate_kws_tokens_if_present(&dir, &phrases).expect("valid bpe.model succeeds");

        let _ = fs::remove_dir_all(&dir);
    }
}
