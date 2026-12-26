//! xAI `grok-voice-latest` realtime Speech-to-Speech (S2S) session bridge.
//!
//! Runs a dedicated `softwaked-xai-s2s` socket thread while `Awake` in
//! `VoiceBackend::XaiS2s` mode:
//! - Never connects while `Sleep` or `Hibernate`.
//! - Streams AEC-cleaned 16 kHz PCM16 mic batches over `input_audio_buffer.append`.
//! - Statefully resamples inbound 24 kHz PCM16 output audio to 16 kHz via
//!   [`softwake_audio::StreamingResampler`] and pushes straight into
//!   [`PlaybackAudioSink`] (automatically feeding WebRTC AEC3's far-end reference).
//! - Supports both local AEC3 barge-in (`response.cancel` + resampler reset) and
//!   server `SpeechStarted` barge-in (`flush_barge_in` + `response.cancel`).
//! - Tears down synchronously on `Sleep` / `Hibernate` (`response.cancel`, WS close,
//!   and thread join before returning control to the Supervisor).

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use softwake_audio::{SAMPLE_RATE_HZ, StreamingResampler};
use softwake_tools::parse_confirmation_utterance;
use softwake_voice::{
    AudioSink, CancelToken, RealtimeToolDef, S2sConnector, S2sSocket, UreqXaiTransport,
    VoiceAgentEvent, VoiceError, XAI_API_BASE, XAI_S2S_OUTPUT_RATE_HZ, XaiS2sClient, XaiS2sSession,
    env_xai_api_key, is_benign_cancel_error, now_unix_ms, pcm16_le_to_f32, resolve_valid_bearer,
    xai_auth_path, xai_auth_status,
};

use crate::audio_sink::PlaybackAudioSink;
use crate::supervisor::SupervisorMsg;
use crate::tools_runtime::ToolsRuntime;

const S2S_CONTROL_CAP: usize = 64;
const MAX_MIC_CHUNKS_PER_TICK: usize = 16;
const MAX_SEEN_CALL_IDS: usize = 256;

/// Fixed-capacity FIFO-evicting set for deduplicating xAI S2S `FunctionCall` IDs
/// without unbounded memory growth over long awake sessions.
struct BoundedIdSet {
    capacity: usize,
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl BoundedIdSet {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            set: HashSet::with_capacity(cap),
            order: VecDeque::with_capacity(cap),
        }
    }

    /// Insert `id`, returning `true` if newly seen or `false` if already present.
    /// Evicts the oldest tracked ID (FIFO) once capacity is reached.
    fn insert(&mut self, id: String) -> bool {
        if self.set.contains(&id) {
            return false;
        }
        if self.order.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.order.push_back(id.clone());
        self.set.insert(id);
        true
    }
}

/// Abstraction supplying xAI credentials and WebSocket connections.
///
/// Production uses [`LiveS2sProvider`] (`xai-auth.json` + auto-refresh /
/// `XAI_API_KEY` and [`XaiS2sClient`]). Tests inject an offline mock.
pub trait S2sProvider: Send + Sync + 'static {
    /// Local-only credential presence check (MUST perform zero network I/O).
    fn is_signed_in(&self) -> bool;

    /// Resolve a valid bearer token (may refresh an expiring OAuth token).
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::Auth`] if not signed in or token refresh fails.
    fn resolve_bearer(&self) -> Result<String, VoiceError>;

    /// Open a realtime S2S WebSocket authenticated with `bearer`.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] on connection or TLS failure.
    fn connect(&self, bearer: &str, model: &str) -> Result<Box<dyn S2sSocket>, VoiceError>;
}

/// Production [`S2sProvider`] backed by `xai-auth.json`, `XAI_API_KEY`, and `tungstenite`.
#[derive(Debug, Clone)]
pub struct LiveS2sProvider {
    /// Path to `xai-auth.json`.
    pub auth_path: PathBuf,
    /// xAI REST/WS API base URL (default `https://api.x.ai/v1`).
    pub api_base: String,
}

impl Default for LiveS2sProvider {
    fn default() -> Self {
        Self {
            auth_path: xai_auth_path(),
            api_base: XAI_API_BASE.to_owned(),
        }
    }
}

impl S2sProvider for LiveS2sProvider {
    fn is_signed_in(&self) -> bool {
        let env_key = env_xai_api_key();
        xai_auth_status(&self.auth_path, env_key.as_deref(), now_unix_ms()).is_signed_in()
    }

    fn resolve_bearer(&self) -> Result<String, VoiceError> {
        let env_key = env_xai_api_key();
        let transport = UreqXaiTransport::new();
        resolve_valid_bearer(
            &transport,
            &self.auth_path,
            env_key.as_deref(),
            now_unix_ms(),
        )
    }

    fn connect(&self, bearer: &str, model: &str) -> Result<Box<dyn S2sSocket>, VoiceError> {
        XaiS2sClient::new().connect(&self.api_base, bearer, model)
    }
}

/// Session parameters passed when spawning an awake S2S bridge.
#[derive(Debug, Clone)]
pub struct S2sSessionConfig {
    /// Monotonic session sequence ID used by Supervisor to drop late events.
    pub session_id: u64,
    /// Realtime model ID (default `"grok-voice-latest"`).
    pub model: String,
    /// Voice ID (`"eve"`, `"ara"`, `"leo"`, `"rex"`, `"sal"`).
    pub voice: String,
    /// Four-file rendered soul instructions.
    pub instructions: String,
    /// Output speech speed (`0.7..=1.5`).
    pub speed: f64,
    /// Whether server-side `SpeechStarted` events may interrupt active playback (`--no-barge-in` sets `false`).
    /// Shared atomically with the Supervisor so live IPC barge-in toggles take effect immediately.
    pub allow_server_barge_in: Arc<AtomicBool>,
    /// Shared guarded tool runtime for advertising tools and executing `FunctionCall`s off-loop.
    pub tools_runtime: Option<Arc<ToolsRuntime>>,
}

/// Events emitted by the S2S bridge thread back to the Supervisor actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S2sBridgeEvent {
    /// Completed user speech transcript from server.
    Transcript(String),
    /// Incremental assistant transcript fragment.
    AssistantDelta(String),
    /// User finished speaking (`speech_stopped`); waiting for model output.
    ThinkingStarted,
    /// First resampled 16 kHz output audio chunk was pushed into playback.
    SpeakingStarted,
    /// Model response completed cleanly.
    TurnCompleted {
        /// Assembled assistant transcript.
        full_reply: String,
    },
    /// Server VAD detected user speech while assistant audio was playing.
    ServerBargeIn {
        /// New playback generation counter after atomic flush.
        generation: u64,
    },
    /// Non-benign S2S session or transport error.
    Error(String),
}

enum S2sControl {
    LocalBargeIn { generation: u64 },
    SendTextTurn { text: String },
    ToolResult { call_id: String, output: String },
    ToolCancelled { call_id: String, output: String },
    RefreshSession,
    Shutdown,
}

/// Active handle for an open awake S2S session thread, owned by the Worker actor.
pub struct S2sBridgeHandle {
    ctrl_tx: SyncSender<S2sControl>,
    shutdown_flag: Arc<AtomicBool>,
    pending_refresh: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl S2sBridgeHandle {
    /// Spawn the `softwaked-xai-s2s` session thread.
    ///
    /// # Panics
    ///
    /// Panics if the OS refuses to spawn the S2S session thread.
    #[must_use]
    pub fn spawn(
        provider: Arc<dyn S2sProvider>,
        cfg: S2sSessionConfig,
        mic_rx: Receiver<Vec<i16>>,
        audio_sink: PlaybackAudioSink,
        supervisor_tx: SyncSender<SupervisorMsg>,
    ) -> Self {
        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel(S2S_CONTROL_CAP);
        let tool_ctrl_tx = ctrl_tx.clone();
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown_flag);
        let pending_refresh = Arc::new(Mutex::new(None));
        let thread_refresh = Arc::clone(&pending_refresh);
        let thread = thread::Builder::new()
            .name("softwaked-xai-s2s".to_owned())
            .spawn(move || {
                run_s2s_thread(
                    &*provider,
                    &cfg,
                    &mic_rx,
                    &ctrl_rx,
                    &tool_ctrl_tx,
                    &thread_shutdown,
                    &thread_refresh,
                    audio_sink,
                    &supervisor_tx,
                );
            })
            .expect("spawn softwaked-xai-s2s thread");
        Self {
            ctrl_tx,
            shutdown_flag,
            pending_refresh,
            thread: Some(thread),
        }
    }

    /// Notify the S2S thread that local AEC3 barge-in flushed playback to `generation`.
    pub fn notify_local_barge_in(&self, generation: u64) {
        let _ = self
            .ctrl_tx
            .try_send(S2sControl::LocalBargeIn { generation });
    }

    /// Send a typed user text turn (`conversation.item.create` + `response.create`).
    pub fn send_text_turn(&self, text: String) {
        let _ = self.ctrl_tx.try_send(S2sControl::SendTextTurn { text });
    }

    /// Re-send `session.update` with refreshed instructions and tool definitions after live policy/taint changes.
    ///
    /// Stores the latest instructions in a coalescing slot before signalling the
    /// control channel so policy/taint updates are never dropped even if the bounded
    /// control channel is temporarily full.
    pub fn refresh_session(&self, instructions: String) {
        *self
            .pending_refresh
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(instructions);
        let _ = self.ctrl_tx.try_send(S2sControl::RefreshSession);
    }

    /// Synchronously send `response.cancel`, close the WebSocket, cancel and join
    /// any pending tool threads, and join the session thread.
    pub fn shutdown_sync(mut self) {
        self.shutdown_flag.store(true, Ordering::Release);
        let _ = self.ctrl_tx.try_send(S2sControl::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for S2sBridgeHandle {
    fn drop(&mut self) {
        self.shutdown_flag.store(true, Ordering::Release);
        let _ = self.ctrl_tx.try_send(S2sControl::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn collect_realtime_tools(tools_runtime: Option<&Arc<ToolsRuntime>>) -> Vec<RealtimeToolDef> {
    let Some(rt) = tools_runtime else {
        return Vec::new();
    };
    if !rt.is_enabled() || !rt.is_awake() {
        return Vec::new();
    }
    rt.ensure_mcp_connected();
    rt.tool_specs()
        .iter()
        .map(RealtimeToolDef::from_tool_spec)
        .collect()
}

fn cancel_active_tools(
    active_tool_cancels: &[CancelToken],
    tools_runtime: Option<&Arc<ToolsRuntime>>,
) {
    for token in active_tool_cancels {
        token.cancel();
    }
    if let Some(rt) = tools_runtime {
        rt.confirmation_hub().cancel_all();
    }
}

fn join_tool_threads(
    session_cancel: &CancelToken,
    active_tool_cancels: &mut Vec<CancelToken>,
    tools_runtime: Option<&Arc<ToolsRuntime>>,
    tool_threads: &mut Vec<JoinHandle<()>>,
) {
    session_cancel.cancel();
    for token in active_tool_cancels.drain(..) {
        token.cancel();
    }
    if let Some(rt) = tools_runtime {
        rt.confirmation_hub().cancel_all();
    }
    for handle in tool_threads.drain(..) {
        let _ = handle.join();
    }
}

fn take_pending_refresh(slot: &Mutex<Option<String>>) -> Option<String> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn run_s2s_thread(
    provider: &dyn S2sProvider,
    cfg: &S2sSessionConfig,
    mic_rx: &Receiver<Vec<i16>>,
    ctrl_rx: &Receiver<S2sControl>,
    tool_ctrl_tx: &SyncSender<S2sControl>,
    shutdown_flag: &Arc<AtomicBool>,
    pending_refresh: &Arc<Mutex<Option<String>>>,
    mut audio_sink: PlaybackAudioSink,
    supervisor_tx: &SyncSender<SupervisorMsg>,
) {
    let session_id = cfg.session_id;
    let emit = |event: S2sBridgeEvent| {
        let _ = supervisor_tx.send(SupervisorMsg::S2sEvent { session_id, event });
    };

    // Abort early if Shutdown was already queued before connect starts.
    if shutdown_flag.load(Ordering::Acquire) {
        return;
    }
    let mut current_instructions = cfg.instructions.clone();
    let mut queued_text_turns: Vec<String> = Vec::new();
    loop {
        match ctrl_rx.try_recv() {
            Ok(S2sControl::Shutdown) | Err(TryRecvError::Disconnected) => return,
            Ok(S2sControl::SendTextTurn { text }) => queued_text_turns.push(text),
            Ok(
                S2sControl::RefreshSession
                | S2sControl::LocalBargeIn { .. }
                | S2sControl::ToolResult { .. }
                | S2sControl::ToolCancelled { .. },
            ) => {}
            Err(TryRecvError::Empty) => break,
        }
    }
    if let Some(latest) = take_pending_refresh(pending_refresh) {
        current_instructions = latest;
    }

    let bearer = match provider.resolve_bearer() {
        Ok(token) => token,
        Err(err) => {
            tracing::warn!(error = %err, "xAI S2S auth resolution failed");
            emit(S2sBridgeEvent::Error(err.to_string()));
            return;
        }
    };

    // Abort before opening any WebSocket if Shutdown arrived during OAuth refresh.
    if shutdown_flag.load(Ordering::Acquire) {
        return;
    }
    loop {
        match ctrl_rx.try_recv() {
            Ok(S2sControl::Shutdown) | Err(TryRecvError::Disconnected) => return,
            Ok(S2sControl::SendTextTurn { text }) => queued_text_turns.push(text),
            Ok(
                S2sControl::RefreshSession
                | S2sControl::LocalBargeIn { .. }
                | S2sControl::ToolResult { .. }
                | S2sControl::ToolCancelled { .. },
            ) => {}
            Err(TryRecvError::Empty) => break,
        }
    }
    if let Some(latest) = take_pending_refresh(pending_refresh) {
        current_instructions = latest;
    }

    let socket = match provider.connect(&bearer, &cfg.model) {
        Ok(sock) => sock,
        Err(err) => {
            tracing::warn!(error = %err, model = %cfg.model, "xAI S2S WebSocket connect failed");
            emit(S2sBridgeEvent::Error(err.to_string()));
            return;
        }
    };

    if let Some(latest) = take_pending_refresh(pending_refresh) {
        current_instructions = latest;
    }

    let mut session = XaiS2sSession::new(socket);
    let realtime_tools = collect_realtime_tools(cfg.tools_runtime.as_ref());
    if let Err(err) = session.send_session_update_with_tools(
        &cfg.voice,
        &current_instructions,
        cfg.speed,
        &realtime_tools,
    ) {
        tracing::warn!(error = %err, "xAI S2S session.update failed");
        emit(S2sBridgeEvent::Error(err.to_string()));
        session.close();
        return;
    }
    tracing::info!(
        model = %cfg.model,
        voice = %cfg.voice,
        tool_count = realtime_tools.len(),
        "xAI S2S session connected and configured"
    );

    let mut resampler = match StreamingResampler::new(XAI_S2S_OUTPUT_RATE_HZ, SAMPLE_RATE_HZ) {
        Ok(r) => r,
        Err(err) => {
            emit(S2sBridgeEvent::Error(format!(
                "failed to initialize 24 kHz -> 16 kHz resampler: {err}"
            )));
            session.close();
            return;
        }
    };

    let mut playback_gen = audio_sink.current_generation();
    let mut speaking = false;
    let mut suppressing_cancelled = false;
    let mut reply_buf = String::new();
    let mut mic_disconnected = false;
    let mut seen_call_ids = BoundedIdSet::new(MAX_SEEN_CALL_IDS);
    let session_cancel = CancelToken::new();
    let mut tool_threads: Vec<JoinHandle<()>> = Vec::new();
    let mut active_tool_cancels: Vec<CancelToken> = Vec::new();

    for text in queued_text_turns {
        if let Err(err) = session.send_text_turn(&text) {
            emit(S2sBridgeEvent::Error(err.to_string()));
            session.close();
            return;
        }
    }

    'session: loop {
        // 1. Drain urgent control messages (Shutdown, ToolResult, LocalBargeIn, SendTextTurn, RefreshSession).
        if shutdown_flag.load(Ordering::Acquire) {
            session.cancel_response();
            session.close();
            join_tool_threads(
                &session_cancel,
                &mut active_tool_cancels,
                cfg.tools_runtime.as_ref(),
                &mut tool_threads,
            );
            tracing::info!(session_id, "xAI S2S session closed synchronously");
            return;
        }

        let mut needs_refresh = false;
        loop {
            match ctrl_rx.try_recv() {
                Ok(S2sControl::Shutdown) | Err(TryRecvError::Disconnected) => {
                    session.cancel_response();
                    session.close();
                    join_tool_threads(
                        &session_cancel,
                        &mut active_tool_cancels,
                        cfg.tools_runtime.as_ref(),
                        &mut tool_threads,
                    );
                    tracing::info!(session_id, "xAI S2S session closed synchronously");
                    return;
                }
                Ok(S2sControl::LocalBargeIn { generation }) => {
                    tracing::debug!(generation, "xAI S2S handling local AEC3 barge-in");
                    cancel_active_tools(&active_tool_cancels, cfg.tools_runtime.as_ref());
                    session.cancel_response();
                    resampler.reset();
                    if speaking {
                        suppressing_cancelled = true;
                    }
                    speaking = false;
                    reply_buf.clear();
                    playback_gen = generation.max(audio_sink.current_generation());
                }
                Ok(S2sControl::SendTextTurn { text }) => {
                    cancel_active_tools(&active_tool_cancels, cfg.tools_runtime.as_ref());
                    if speaking || audio_sink.playback_control().is_playing() {
                        session.cancel_response();
                        playback_gen = audio_sink.flush_barge_in();
                    } else {
                        playback_gen = audio_sink.current_generation();
                    }
                    suppressing_cancelled = false;
                    resampler.reset();
                    speaking = false;
                    reply_buf.clear();
                    if let Err(err) = session.send_text_turn(&text) {
                        emit(S2sBridgeEvent::Error(err.to_string()));
                        break 'session;
                    }
                }
                Ok(S2sControl::ToolResult { call_id, output }) => {
                    suppressing_cancelled = false;
                    if let Err(err) = session.send_function_call_output(&call_id, &output) {
                        emit(S2sBridgeEvent::Error(err.to_string()));
                        break 'session;
                    }
                }
                Ok(S2sControl::ToolCancelled { call_id, output }) => {
                    if let Err(err) = session.send_function_call_output_item(&call_id, &output) {
                        emit(S2sBridgeEvent::Error(err.to_string()));
                        break 'session;
                    }
                }
                Ok(S2sControl::RefreshSession) => {
                    needs_refresh = true;
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        // Always drain the coalescing refresh slot so policy/taint updates are
        // never dropped even when `ctrl_tx` was temporarily saturated.
        if let Some(latest) = take_pending_refresh(pending_refresh) {
            current_instructions = latest;
            needs_refresh = true;
        }
        if needs_refresh {
            let refreshed = collect_realtime_tools(cfg.tools_runtime.as_ref());
            if let Err(err) = session.send_session_update_with_tools(
                &cfg.voice,
                &current_instructions,
                cfg.speed,
                &refreshed,
            ) {
                emit(S2sBridgeEvent::Error(err.to_string()));
                break 'session;
            }
        }

        // 2. Forward pending AEC-cleaned 16 kHz mic chunks without starving reads.
        if !mic_disconnected {
            for _ in 0..MAX_MIC_CHUNKS_PER_TICK {
                match mic_rx.try_recv() {
                    Ok(samples) => {
                        if let Err(err) = session.append_pcm16(&samples) {
                            emit(S2sBridgeEvent::Error(err.to_string()));
                            break 'session;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        mic_disconnected = true;
                        break;
                    }
                }
            }
        }

        // 3. Poll inbound WebSocket event (<=15 ms TCP read timeout).
        match session.try_read_event() {
            Ok(Some(event)) => match event {
                VoiceAgentEvent::SessionUpdated => {
                    tracing::debug!(session_id, "xAI S2S session.updated acknowledged");
                }
                VoiceAgentEvent::InputTranscript(text) => {
                    if let Some(rt) = &cfg.tools_runtime
                        && rt.confirmation_hub().has_pending()
                        && let Some(approved) = parse_confirmation_utterance(&text)
                    {
                        tracing::info!(
                            session_id,
                            approved,
                            transcript = %text,
                            "resolved pending Tier 2 confirmation via spoken S2S utterance"
                        );
                        rt.confirmation_hub().resolve_current(approved);
                        session.cancel_response();
                        suppressing_cancelled = true;
                        speaking = false;
                        reply_buf.clear();
                        emit(S2sBridgeEvent::Transcript(text));
                        continue;
                    }
                    suppressing_cancelled = false;
                    emit(S2sBridgeEvent::Transcript(text));
                }
                VoiceAgentEvent::SpeechStarted => {
                    if speaking || audio_sink.playback_control().is_playing() {
                        if !cfg.allow_server_barge_in.load(Ordering::Acquire) {
                            tracing::debug!(
                                session_id,
                                "ignoring xAI S2S SpeechStarted during active playback (barge-in disabled)"
                            );
                            continue;
                        }
                        let has_pending_confirm = cfg
                            .tools_runtime
                            .as_ref()
                            .is_some_and(|rt| rt.confirmation_hub().has_pending());
                        if !has_pending_confirm {
                            cancel_active_tools(&active_tool_cancels, cfg.tools_runtime.as_ref());
                        }
                        resampler.reset();
                        let new_gen = audio_sink.flush_barge_in();
                        session.cancel_response();
                        speaking = false;
                        suppressing_cancelled = true;
                        reply_buf.clear();
                        playback_gen = new_gen;
                        emit(S2sBridgeEvent::ServerBargeIn {
                            generation: new_gen,
                        });
                    } else {
                        resampler.reset();
                    }
                }
                VoiceAgentEvent::SpeechStopped => {
                    suppressing_cancelled = false;
                    if !speaking {
                        emit(S2sBridgeEvent::ThinkingStarted);
                    }
                }
                VoiceAgentEvent::OutputAudioDelta(bytes) => {
                    if suppressing_cancelled {
                        continue;
                    }
                    let pcm_24k = pcm16_le_to_f32(&bytes);
                    let pcm_16k = resampler.process_vec(&pcm_24k);
                    if !pcm_16k.is_empty() {
                        if !speaking {
                            speaking = true;
                            playback_gen = audio_sink.current_generation();
                            emit(S2sBridgeEvent::SpeakingStarted);
                        }
                        if let Err(err) = audio_sink.push_pcm_16khz(&pcm_16k, playback_gen) {
                            tracing::warn!(error = %err, "S2S playback push failed");
                            break 'session;
                        }
                    }
                }
                VoiceAgentEvent::TranscriptDelta(delta) => {
                    if suppressing_cancelled {
                        continue;
                    }
                    reply_buf.push_str(&delta);
                    emit(S2sBridgeEvent::AssistantDelta(delta));
                }
                VoiceAgentEvent::TranscriptDone(text) => {
                    if suppressing_cancelled {
                        continue;
                    }
                    if !text.is_empty() {
                        reply_buf = text;
                    }
                }
                VoiceAgentEvent::ResponseDone => {
                    resampler.reset();
                    if suppressing_cancelled {
                        suppressing_cancelled = false;
                        speaking = false;
                        reply_buf.clear();
                    } else {
                        let full_reply = std::mem::take(&mut reply_buf);
                        let was_speaking = speaking;
                        speaking = false;
                        if !full_reply.is_empty() || was_speaking {
                            emit(S2sBridgeEvent::TurnCompleted { full_reply });
                        }
                    }
                }
                VoiceAgentEvent::Error(message) => {
                    if is_benign_cancel_error(&message) {
                        tracing::debug!(%message, "ignoring benign xAI S2S cancel error");
                        suppressing_cancelled = false;
                    } else {
                        tracing::warn!(%message, "xAI S2S server error");
                        emit(S2sBridgeEvent::Error(message));
                    }
                }
                VoiceAgentEvent::FunctionCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    if !seen_call_ids.insert(call_id.clone()) {
                        tracing::debug!(
                            session_id,
                            %call_id,
                            %name,
                            "ignoring duplicate xAI S2S FunctionCall"
                        );
                        continue;
                    }
                    // Prune completed tool worker threads before spawning another.
                    let mut still_running_threads = Vec::with_capacity(tool_threads.len());
                    let mut still_running_cancels = Vec::with_capacity(active_tool_cancels.len());
                    for (handle, token) in tool_threads.drain(..).zip(active_tool_cancels.drain(..))
                    {
                        if handle.is_finished() {
                            let _ = handle.join();
                        } else {
                            still_running_threads.push(handle);
                            still_running_cancels.push(token);
                        }
                    }
                    tool_threads = still_running_threads;
                    active_tool_cancels = still_running_cancels;

                    let Some(rt) = cfg.tools_runtime.as_ref().map(Arc::clone) else {
                        if let Err(err) =
                            session.send_function_call_output(&call_id, "tools are disabled")
                        {
                            emit(S2sBridgeEvent::Error(err.to_string()));
                            break 'session;
                        }
                        continue;
                    };

                    // Never block run_s2s_thread: execute tool (and any Tier 2 confirmation wait)
                    // on a short-lived worker thread so mic_rx, InputTranscript, and Shutdown stay live.
                    let call_cancel = CancelToken::new();
                    let worker_cancel = call_cancel.clone();
                    let sess_cancel = session_cancel.clone();
                    let tx = tool_ctrl_tx.clone();
                    let stop = Arc::clone(shutdown_flag);
                    let worker_call_id = call_id.clone();
                    let spawned = thread::Builder::new()
                        .name("softwaked-s2s-tool".to_owned())
                        .spawn(move || {
                            let session_taint = rt.session_taint();
                            let out = rt.execute_for_model(
                                &worker_call_id,
                                &name,
                                &arguments,
                                &worker_cancel,
                                Some(session_taint),
                            );
                            if !stop.load(Ordering::Acquire) && !sess_cancel.is_cancelled() {
                                if worker_cancel.is_cancelled() {
                                    let _ = tx.try_send(S2sControl::ToolCancelled {
                                        call_id: worker_call_id,
                                        output: "{\"ok\":false,\"error\":\"cancelled by user\"}"
                                            .to_owned(),
                                    });
                                } else {
                                    let _ = tx.try_send(S2sControl::ToolResult {
                                        call_id: worker_call_id,
                                        output: out.content,
                                    });
                                }
                            }
                        });
                    match spawned {
                        Ok(handle) => {
                            tool_threads.push(handle);
                            active_tool_cancels.push(call_cancel);
                        }
                        Err(err) => {
                            let msg = format!("failed to spawn tool worker thread: {err}");
                            let _ = session.send_function_call_output(&call_id, &msg);
                        }
                    }
                }
                VoiceAgentEvent::OutputAudioDone | VoiceAgentEvent::Ignored => {}
            },
            Ok(None) => {}
            Err(err) => {
                // If Shutdown raced with socket close, exit cleanly without an error event.
                if shutdown_flag.load(Ordering::Acquire)
                    || matches!(
                        ctrl_rx.try_recv(),
                        Ok(S2sControl::Shutdown) | Err(TryRecvError::Disconnected)
                    )
                {
                    session.close();
                    join_tool_threads(
                        &session_cancel,
                        &mut active_tool_cancels,
                        cfg.tools_runtime.as_ref(),
                        &mut tool_threads,
                    );
                    return;
                }
                tracing::warn!(error = %err, "xAI S2S socket read terminated");
                emit(S2sBridgeEvent::Error(err.to_string()));
                break 'session;
            }
        }
    }

    session.close();
    join_tool_threads(
        &session_cancel,
        &mut active_tool_cancels,
        cfg.tools_runtime.as_ref(),
        &mut tool_threads,
    );
}

#[cfg(test)]
mod tests {
    use super::{BoundedIdSet, MAX_SEEN_CALL_IDS};

    #[test]
    fn bounded_id_set_deduplicates_and_evicts_fifo_at_capacity() {
        let mut ids = BoundedIdSet::new(3);
        assert!(ids.insert("c1".to_owned()));
        assert!(ids.insert("c2".to_owned()));
        assert!(ids.insert("c3".to_owned()));

        // Duplicates are rejected without evicting existing entries.
        assert!(!ids.insert("c1".to_owned()));
        assert!(!ids.insert("c2".to_owned()));
        assert!(!ids.insert("c3".to_owned()));
        assert_eq!(ids.set.len(), 3);
        assert_eq!(ids.order.len(), 3);

        // Inserting a 4th distinct ID evicts the oldest ("c1") FIFO.
        assert!(ids.insert("c4".to_owned()));
        assert_eq!(ids.set.len(), 3);
        assert_eq!(ids.order.len(), 3);
        assert!(!ids.insert("c2".to_owned()));
        assert!(!ids.insert("c3".to_owned()));
        assert!(!ids.insert("c4".to_owned()));
        // "c1" was evicted, so re-inserting it succeeds and evicts "c2".
        assert!(ids.insert("c1".to_owned()));
        assert!(ids.insert("c2".to_owned()));

        // Verify configured MAX_SEEN_CALL_IDS cap stays strictly bounded.
        let mut full = BoundedIdSet::new(MAX_SEEN_CALL_IDS);
        for i in 0..(MAX_SEEN_CALL_IDS + 32) {
            assert!(full.insert(format!("call-{i}")));
        }
        assert_eq!(full.set.len(), MAX_SEEN_CALL_IDS);
        assert_eq!(full.order.len(), MAX_SEEN_CALL_IDS);
        // Oldest 32 were evicted; newest MAX_SEEN_CALL_IDS remain deduplicated.
        assert!(!full.insert(format!("call-{}", MAX_SEEN_CALL_IDS + 31)));
        assert!(full.insert("call-0".to_owned()));
    }

    #[test]
    fn coalescing_refresh_slot_retains_latest_instructions_when_control_channel_is_full() {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex, mpsc};

        use super::{S2sBridgeHandle, S2sControl, take_pending_refresh};

        // Tiny capacity-1 channel intentionally filled before calling refresh_session.
        let (ctrl_tx, _ctrl_rx) = mpsc::sync_channel::<S2sControl>(1);
        ctrl_tx
            .try_send(S2sControl::LocalBargeIn { generation: 1 })
            .expect("fill channel");

        let pending_refresh = Arc::new(Mutex::new(None));
        let handle = S2sBridgeHandle {
            ctrl_tx,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            pending_refresh: Arc::clone(&pending_refresh),
            thread: None,
        };

        // Even though ctrl_tx.try_send fails with Full, refresh_session coalesces and retains the latest instructions.
        handle.refresh_session("policy v1".to_owned());
        handle.refresh_session("policy v2".to_owned());
        handle.refresh_session("policy v3 (final)".to_owned());

        assert_eq!(
            take_pending_refresh(&pending_refresh).as_deref(),
            Some("policy v3 (final)")
        );
        assert_eq!(take_pending_refresh(&pending_refresh), None);
    }
}
