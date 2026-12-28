//! Conversation Worker Actor Thread (`worker`).
//!
//! Runs STT -> streaming LLM -> streaming Kokoro TTS strictly off the
//! real-time audio and supervisor threads, pushing incremental [`TurnEvent`]s
//! back to the Supervisor and synthesized 16 kHz PCM directly into
//! [`PlaybackAudioSink`].

use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use softwake_ipc::VoiceBackend;
use softwake_voice::{
    AudioSink, CancelToken, ConversationEngine, ConversationEngineConfig, LlmBackend,
    LocalConversationEngine, SttEngine, ToolTurnDispatcher, TtsEngine, TurnEvent, TurnOutcome,
    VoiceError,
};

use crate::audio_sink::PlaybackAudioSink;
use crate::config::PersistedCascadedConfig;
use crate::s2s_bridge::{S2sBridgeHandle, S2sProvider, S2sSessionConfig};
use crate::supervisor::SupervisorMsg;
use crate::tools_runtime::{DaemonToolDispatcher, ToolsRuntime};

/// Side-channel STT callback used to transcribe short spoken confirmation utterances
/// (`"confirm"` / `"cancel"`) while the worker thread is blocked waiting on `ConfirmationHub`.
pub type ConfirmationTranscriber =
    Arc<dyn Fn(&[f32], &CancelToken) -> Result<String, VoiceError> + Send + Sync>;

/// Commands dispatched from Supervisor to the Conversation Worker thread.
pub enum WorkerCmd {
    /// Optional warm-up hook invoked on `Sleep -> Awake` (`Effect::OpenSession`).
    PrepareSession,
    /// Execute a voice turn from finalized 16 kHz mono PCM.
    RunAudioTurn {
        /// Monotonic turn sequence ID used to ignore stale events after barge-in/sleep.
        turn_id: u64,
        /// Finalized 16 kHz mono user speech PCM.
        pcm: Vec<f32>,
        /// Rendered four-file soul system prompt.
        system_prompt: String,
        /// Per-turn cancellation token triggered on barge-in or sleep.
        cancel: CancelToken,
    },
    /// Execute a typed text turn (HUD / `softwaked ctl say`).
    RunTextTurn {
        /// Monotonic turn sequence ID.
        turn_id: u64,
        /// User text message.
        text: String,
        /// Rendered four-file soul system prompt.
        system_prompt: String,
        /// Per-turn cancellation token.
        cancel: CancelToken,
    },
    /// Start an awake xAI realtime S2S session thread.
    StartS2sSession {
        /// Session parameters (`session_id`, model, voice, soul instructions, speed).
        config: S2sSessionConfig,
        /// Bounded mic stream receiver fed by `audio_loop`.
        mic_rx: Receiver<Vec<i16>>,
    },
    /// Forward local AEC3 barge-in to an active S2S session (`response.cancel`).
    S2sBargeIn {
        /// New playback generation counter after local flush.
        generation: u64,
    },
    /// Send a typed text turn over an active S2S session.
    S2sTextTurn {
        /// User message text.
        text: String,
    },
    /// Refresh instructions and tool definitions on an active S2S session after live policy/taint updates.
    S2sRefreshSession {
        /// Composed soul + live tool execution policy instructions.
        instructions: String,
    },
    /// Update `max_tool_steps` on the local conversation engine.
    UpdateMaxToolSteps(usize),
    /// Hot-swap the active conversation backend (`Local`, `Cascaded`, or `XaiS2s`)
    /// and cascaded stage configuration without restarting `softwaked`.
    ReconfigureBackend {
        /// Target awake voice backend.
        backend: VoiceBackend,
        /// Active cascaded pipeline settings.
        cascaded: PersistedCascadedConfig,
        /// Synchronous completion acknowledgement.
        ack: SyncSender<Result<(), String>>,
    },
    /// Synchronously clear history and tear down active stream / S2S thread / managed `llama-server`.
    Shutdown {
        /// Acknowledged only after [`DaemonConversationEngine::shutdown`] and any S2S thread join complete.
        ack: SyncSender<()>,
    },
    /// Terminate the worker thread on daemon exit.
    Stop,
}

/// Engine boundary driven by the Conversation Worker thread.
///
/// Wraps [`ConversationEngine`] with typed text-turn support (`SendTextTurn`)
/// and an optional warm-up hook (`prepare`).
pub trait DaemonConversationEngine: Send + 'static {
    /// Prepare backend resources upon entering `Awake` (default no-op).
    fn prepare(&mut self) {}

    /// Attach or replace a [`ToolTurnDispatcher`] and `max_tool_steps` cap (default no-op).
    fn set_tool_dispatcher(
        &mut self,
        _dispatcher: Option<Box<dyn ToolTurnDispatcher>>,
        _max_tool_steps: usize,
    ) {
    }

    /// Update the local multi-step tool loop cap (default no-op).
    fn set_max_tool_steps(&mut self, _max_tool_steps: usize) {}

    /// Hot-swap the active backend and cascaded stage configuration (default no-op).
    ///
    /// # Errors
    ///
    /// Returns a descriptive error string if the requested backend cannot be built.
    fn reconfigure_backend(
        &mut self,
        _backend: VoiceBackend,
        _cascaded: &PersistedCascadedConfig,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Optional shared STT callback for transcribing spoken Tier 2 confirmation utterances
    /// off the blocked worker thread.
    fn confirmation_transcriber(&self) -> Option<ConfirmationTranscriber> {
        None
    }

    /// Execute one audio turn through STT -> LLM -> TTS -> [`AudioSink`].
    ///
    /// # Errors
    ///
    /// Propagates [`VoiceError`] from the underlying engine.
    fn run_audio_turn(
        &mut self,
        pcm_16khz: &[f32],
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError>;

    /// Execute one typed text turn through LLM -> TTS -> [`AudioSink`].
    ///
    /// # Errors
    ///
    /// Propagates [`VoiceError`] from the underlying engine.
    fn run_text_turn(
        &mut self,
        text: &str,
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError>;

    /// Synchronously clear conversation history and tear down any managed server.
    fn shutdown(&mut self);
}

/// Wrapper around any [`SttEngine`] that injects a one-shot typed transcript
/// when executing [`WorkerCmd::RunTextTurn`].
#[derive(Debug)]
pub struct TextOverrideStt<S> {
    inner: S,
    override_text: Arc<Mutex<Option<String>>>,
}

impl<S> TextOverrideStt<S> {
    /// Wrap `inner` alongside a shared one-shot text override handle.
    #[must_use]
    pub fn new(inner: S) -> (Self, Arc<Mutex<Option<String>>>) {
        let slot = Arc::new(Mutex::new(None));
        (
            Self {
                inner,
                override_text: Arc::clone(&slot),
            },
            slot,
        )
    }

    /// Borrow the wrapped STT backend.
    #[must_use]
    pub const fn inner(&self) -> &S {
        &self.inner
    }
}

impl<S: SttEngine> SttEngine for TextOverrideStt<S> {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        let maybe_text = self
            .override_text
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(text) = maybe_text {
            cancel.check()?;
            return Ok(text);
        }
        self.inner.transcribe(pcm_16khz, cancel)
    }
}

/// Thread-safe shared [`SttEngine`] wrapper allowing spoken Tier 2 confirmation
/// utterances to be transcribed off the blocked worker thread without deadlock.
#[derive(Debug)]
pub struct SharedStt<S> {
    inner: Arc<Mutex<S>>,
}

impl<S> Clone for SharedStt<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S> SharedStt<S> {
    /// Wrap `inner` in an `Arc<Mutex<S>>`.
    #[must_use]
    pub fn new(inner: S) -> Self {
        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }
}

impl<S: SttEngine> SttEngine for SharedStt<S> {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.transcribe(pcm_16khz, cancel)
    }
}

/// [`DaemonConversationEngine`] built directly on [`LocalConversationEngine`].
///
/// Routes both spoken audio turns and typed [`WorkerCmd::RunTextTurn`] turns
/// through the same rolling history, streaming LLM, sentence chunker, TTS,
/// and [`AudioSink`] cancellation pipeline.
#[derive(Debug)]
pub struct LocalEngineAdapter<S, L, T>
where
    S: SttEngine + Send + 'static,
    L: LlmBackend + Send + 'static,
    T: TtsEngine + Send + 'static,
{
    engine: LocalConversationEngine<TextOverrideStt<SharedStt<S>>, L, T>,
    shared_stt: SharedStt<S>,
    override_text: Arc<Mutex<Option<String>>>,
}

impl<S, L, T> LocalEngineAdapter<S, L, T>
where
    S: SttEngine + Send + 'static,
    L: LlmBackend + Send + 'static,
    T: TtsEngine + Send + 'static,
{
    /// Construct an adapter owning `stt`, `llm`, and `tts` with default configuration.
    #[must_use]
    pub fn new(stt: S, llm: L, tts: T) -> Self {
        Self::with_config(stt, llm, tts, ConversationEngineConfig::default())
    }

    /// Construct an adapter owning `stt`, `llm`, and `tts` with explicit [`ConversationEngineConfig`].
    #[must_use]
    pub fn with_config(stt: S, llm: L, tts: T, config: ConversationEngineConfig) -> Self {
        let shared_stt = SharedStt::new(stt);
        let (wrapped_stt, override_text) = TextOverrideStt::new(shared_stt.clone());
        Self {
            engine: LocalConversationEngine::with_config(wrapped_stt, llm, tts, config),
            shared_stt,
            override_text,
        }
    }

    /// Borrow the underlying [`LocalConversationEngine`].
    #[must_use]
    pub const fn engine(&self) -> &LocalConversationEngine<TextOverrideStt<SharedStt<S>>, L, T> {
        &self.engine
    }
}

impl<S, L, T> DaemonConversationEngine for LocalEngineAdapter<S, L, T>
where
    S: SttEngine + Send + 'static,
    L: LlmBackend + Send + 'static,
    T: TtsEngine + Send + 'static,
{
    fn set_tool_dispatcher(
        &mut self,
        dispatcher: Option<Box<dyn ToolTurnDispatcher>>,
        max_tool_steps: usize,
    ) {
        self.engine.set_tool_dispatcher(dispatcher);
        self.engine.set_max_tool_steps(max_tool_steps);
    }

    fn set_max_tool_steps(&mut self, max_tool_steps: usize) {
        self.engine.set_max_tool_steps(max_tool_steps);
    }

    fn confirmation_transcriber(&self) -> Option<ConfirmationTranscriber> {
        let stt = self.shared_stt.clone();
        Some(Arc::new(move |pcm, cancel| {
            let mut guard = stt.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.transcribe(pcm, cancel)
        }))
    }
    fn run_audio_turn(
        &mut self,
        pcm_16khz: &[f32],
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError> {
        // Ensure no stale text override is lingering before an audio turn.
        self.override_text
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.engine
            .run_turn(pcm_16khz, system_prompt, cancel, audio_out, on_event)
    }

    fn run_text_turn(
        &mut self,
        text: &str,
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError> {
        *self
            .override_text
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(text.to_owned());
        let res = self
            .engine
            .run_turn(&[], system_prompt, cancel, audio_out, on_event);
        // Clear in case the turn cancelled before invoking STT.
        self.override_text
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        res
    }

    fn shutdown(&mut self) {
        self.override_text
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.engine.shutdown();
    }
}

/// Fallback [`SttEngine`] returning [`VoiceError::ModelMissing`] when local STT
/// weights have not been installed yet.
#[derive(Debug, Default)]
pub struct MissingStt {
    /// Expected model directory shown in error messages.
    pub detail: String,
}

impl SttEngine for MissingStt {
    fn transcribe(
        &mut self,
        _pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        Err(VoiceError::Stt(format!(
            "local STT model not installed ({}); run `softwaked setup`",
            self.detail
        )))
    }
}

/// Fallback [`TtsEngine`] that yields no audio when Kokoro-82M weights are absent,
/// allowing text replies to stream cleanly without failing the turn.
#[derive(Debug, Default)]
pub struct SilentTts;

impl TtsEngine for SilentTts {
    fn synthesize_16khz(
        &mut self,
        _text: &str,
        cancel: &CancelToken,
        _on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        cancel.check()
    }
}

/// Dynamic boxed [`SttEngine`] wrapper for runtime backend selection in `serve`.
pub struct BoxStt(pub Box<dyn SttEngine + Send>);

impl SttEngine for BoxStt {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        self.0.transcribe(pcm_16khz, cancel)
    }
}

/// Dynamic boxed [`LlmBackend`] wrapper for runtime backend selection in `serve`.
pub struct BoxLlm(pub Box<dyn LlmBackend + Send>);

impl LlmBackend for BoxLlm {
    fn stream_chat(
        &mut self,
        messages: &[softwake_voice::ChatMessage],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<String, VoiceError> {
        self.0.stream_chat(messages, cancel, on_delta)
    }

    fn stream_chat_with_tools(
        &mut self,
        messages: &[softwake_voice::ChatMessage],
        tools: &[softwake_voice::ToolDefinition],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<softwake_voice::LlmStepOutput, VoiceError> {
        self.0
            .stream_chat_with_tools(messages, tools, cancel, on_delta)
    }

    fn stream_chat_with_tool_choice(
        &mut self,
        messages: &[softwake_voice::ChatMessage],
        tools: &[softwake_voice::ToolDefinition],
        tool_choice: softwake_voice::ToolChoice,
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<softwake_voice::LlmStepOutput, VoiceError> {
        self.0
            .stream_chat_with_tool_choice(messages, tools, tool_choice, cancel, on_delta)
    }

    fn shutdown(&mut self) {
        self.0.shutdown();
    }
}

/// Dynamic boxed [`TtsEngine`] wrapper for runtime backend selection in `serve`.
pub struct BoxTts(pub Box<dyn TtsEngine + Send>);

impl TtsEngine for BoxTts {
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        self.0.synthesize_16khz(text, cancel, on_chunk)
    }
}

/// Spawn the Conversation Worker thread.
///
/// # Panics
///
/// Panics if the OS refuses to spawn the worker thread.
#[allow(clippy::too_many_lines)]
pub fn spawn_worker<E: DaemonConversationEngine>(
    mut engine: E,
    s2s_provider: Arc<dyn S2sProvider>,
    tools_runtime: Arc<ToolsRuntime>,
    worker_rx: Receiver<WorkerCmd>,
    supervisor_tx: SyncSender<SupervisorMsg>,
    mut audio_sink: PlaybackAudioSink,
) -> JoinHandle<()> {
    engine.set_tool_dispatcher(
        Some(Box::new(DaemonToolDispatcher::new(Arc::clone(
            &tools_runtime,
        )))),
        tools_runtime.max_tool_steps(),
    );
    thread::Builder::new()
        .name("softwaked-conv-worker".to_owned())
        .spawn(move || {
            let mut active_s2s: Option<S2sBridgeHandle> = None;
            while let Ok(cmd) = worker_rx.recv() {
                match cmd {
                    WorkerCmd::PrepareSession => {
                        engine.prepare();
                        tools_runtime.ensure_mcp_connected();
                    }
                    WorkerCmd::RunAudioTurn {
                        turn_id,
                        pcm,
                        system_prompt,
                        cancel,
                    } => {
                        let tx = &supervisor_tx;
                        let mut metrics = TurnMetrics::start(turn_id);
                        let outcome = engine.run_audio_turn(
                            &pcm,
                            &system_prompt,
                            &cancel,
                            &mut audio_sink,
                            &mut |event| {
                                metrics.on_event(&event);
                                let _ = tx.send(SupervisorMsg::WorkerEvent { turn_id, event });
                            },
                        );
                        report_turn_outcome(tx, turn_id, &metrics, outcome);
                    }
                    WorkerCmd::RunTextTurn {
                        turn_id,
                        text,
                        system_prompt,
                        cancel,
                    } => {
                        let tx = &supervisor_tx;
                        let mut metrics = TurnMetrics::start(turn_id);
                        let outcome = engine.run_text_turn(
                            &text,
                            &system_prompt,
                            &cancel,
                            &mut audio_sink,
                            &mut |event| {
                                metrics.on_event(&event);
                                let _ = tx.send(SupervisorMsg::WorkerEvent { turn_id, event });
                            },
                        );
                        report_turn_outcome(tx, turn_id, &metrics, outcome);
                    }
                    WorkerCmd::StartS2sSession { config, mic_rx } => {
                        if let Some(prev) = active_s2s.take() {
                            prev.shutdown_sync();
                        }
                        active_s2s = Some(S2sBridgeHandle::spawn(
                            Arc::clone(&s2s_provider),
                            config,
                            mic_rx,
                            audio_sink.clone(),
                            supervisor_tx.clone(),
                        ));
                    }
                    WorkerCmd::S2sBargeIn { generation } => {
                        if let Some(handle) = &active_s2s {
                            handle.notify_local_barge_in(generation);
                        }
                    }
                    WorkerCmd::S2sTextTurn { text } => {
                        if let Some(handle) = &active_s2s {
                            handle.send_text_turn(text);
                        }
                    }
                    WorkerCmd::S2sRefreshSession { instructions } => {
                        if let Some(handle) = &active_s2s {
                            handle.refresh_session(instructions);
                        }
                    }
                    WorkerCmd::UpdateMaxToolSteps(steps) => {
                        engine.set_max_tool_steps(steps);
                    }
                    WorkerCmd::ReconfigureBackend {
                        backend,
                        cascaded,
                        ack,
                    } => {
                        let result = engine.reconfigure_backend(backend, &cascaded);
                        if result.is_ok() {
                            engine.set_tool_dispatcher(
                                Some(Box::new(DaemonToolDispatcher::new(Arc::clone(
                                    &tools_runtime,
                                )))),
                                tools_runtime.max_tool_steps(),
                            );
                        }
                        let _ = ack.send(result);
                    }
                    WorkerCmd::Shutdown { ack } => {
                        let start = Instant::now();
                        if let Some(handle) = active_s2s.take() {
                            handle.shutdown_sync();
                        }
                        engine.shutdown();
                        tracing::debug!(
                            elapsed_ms = elapsed_ms(start),
                            "conversation worker engine shutdown complete"
                        );
                        let _ = ack.send(());
                    }
                    WorkerCmd::Stop => {
                        if let Some(handle) = active_s2s.take() {
                            handle.shutdown_sync();
                        }
                        engine.shutdown();
                        break;
                    }
                }
            }
        })
        .expect("spawn softwaked-conv-worker thread")
}

struct TurnMetrics {
    turn_id: u64,
    started_at: Instant,
    stt_done_at: Option<Instant>,
    first_delta_logged: bool,
}

impl TurnMetrics {
    fn start(turn_id: u64) -> Self {
        Self {
            turn_id,
            started_at: Instant::now(),
            stt_done_at: None,
            first_delta_logged: false,
        }
    }

    fn on_event(&mut self, event: &TurnEvent) {
        match event {
            TurnEvent::Transcript(text) => {
                let stt_ms = elapsed_ms(self.started_at);
                self.stt_done_at = Some(Instant::now());
                tracing::info!(
                    turn_id = self.turn_id,
                    stt_ms,
                    chars = text.chars().count(),
                    "STT completed"
                );
                tracing::debug!(turn_id = self.turn_id, transcript = %text, "STT transcript");
            }
            TurnEvent::AssistantDelta(_) => {
                if !self.first_delta_logged {
                    self.first_delta_logged = true;
                    let ttft_ms = elapsed_ms(self.stt_done_at.unwrap_or(self.started_at));
                    tracing::info!(turn_id = self.turn_id, ttft_ms, "LLM first token");
                }
            }
            TurnEvent::ToolCallStarted { call_id, name } => {
                tracing::info!(
                    turn_id = self.turn_id,
                    %call_id,
                    %name,
                    "tool call started"
                );
            }
            TurnEvent::ToolCallFinished {
                call_id,
                name,
                ok,
                summary,
            } => {
                tracing::info!(
                    turn_id = self.turn_id,
                    %call_id,
                    %name,
                    ok,
                    %summary,
                    "tool call finished"
                );
            }
            TurnEvent::SpeakingStarted => {
                let since_stt_ms = elapsed_ms(self.stt_done_at.unwrap_or(self.started_at));
                let since_turn_ms = elapsed_ms(self.started_at);
                tracing::info!(
                    turn_id = self.turn_id,
                    since_stt_ms,
                    since_turn_ms,
                    "TTS speaking started"
                );
            }
            TurnEvent::TurnCompleted { full_reply } => {
                let llm_ms = elapsed_ms(self.stt_done_at.unwrap_or(self.started_at));
                let total_ms = elapsed_ms(self.started_at);
                tracing::info!(
                    turn_id = self.turn_id,
                    llm_ms,
                    total_ms,
                    reply_chars = full_reply.chars().count(),
                    "turn completed"
                );
            }
            TurnEvent::TurnCancelled => {
                tracing::info!(
                    turn_id = self.turn_id,
                    elapsed_ms = elapsed_ms(self.started_at),
                    "turn cancelled"
                );
            }
        }
    }
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn report_turn_outcome(
    supervisor_tx: &SyncSender<SupervisorMsg>,
    turn_id: u64,
    metrics: &TurnMetrics,
    outcome: Result<TurnOutcome, VoiceError>,
) {
    match outcome {
        Ok(TurnOutcome::Completed { .. } | TurnOutcome::Cancelled) => {}
        Ok(TurnOutcome::EmptyTranscript) => {
            tracing::debug!(
                turn_id,
                stt_ms = elapsed_ms(metrics.started_at),
                "STT returned empty transcript"
            );
            let _ = supervisor_tx.send(SupervisorMsg::WorkerEmptyTranscript { turn_id });
        }
        Err(VoiceError::Cancelled) => {
            tracing::info!(
                turn_id,
                elapsed_ms = elapsed_ms(metrics.started_at),
                "turn cancelled"
            );
            let _ = supervisor_tx.send(SupervisorMsg::WorkerEvent {
                turn_id,
                event: TurnEvent::TurnCancelled,
            });
        }
        Err(err) => {
            tracing::warn!(
                turn_id,
                elapsed_ms = elapsed_ms(metrics.started_at),
                error = %err,
                "conversation turn error"
            );
            let _ = supervisor_tx.send(SupervisorMsg::WorkerError {
                turn_id,
                message: err.to_string(),
            });
        }
    }
}
