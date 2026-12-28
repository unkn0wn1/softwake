//! Modular [`LocalConversationEngine`] wiring `SttEngine -> LlmBackend ->
//! SentenceChunker -> (bounded queue) -> TtsEngine -> AudioSink`, plus CI-safe
//! [`MockConversationEngine`].
//!
//! LLM token streaming and TTS synthesis execute concurrently in a pipelined
//! 2-stage architecture so LLM token reads overlap TTS synthesis / HTTP RTT
//! cleanly without stalling, while preserving instant cancellation, bounded
//! backpressure, and strictly balanced tool-call history invariants.

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::llm::{ChatMessage, ChatRole, LlmBackend, LlmStepOutput, ToolChoice, ToolDefinition};
use crate::sentence::{SentenceChunker, SentenceChunkerConfig};
use crate::stt::SttEngine;
pub use crate::traits::ToolTurnDispatcher;
use crate::traits::{
    AudioSink, CancelToken, ConversationEngine, TurnEvent, TurnOutcome, VoiceError,
};
use crate::tts::TtsEngine;

/// Default maximum number of tool-calling steps per turn in [`LocalConversationEngine`].
pub const DEFAULT_MAX_TOOL_STEPS: usize = 4;

/// Minimum allowed `max_tool_steps` value.
pub const MIN_TOOL_STEPS: usize = 1;

/// Maximum allowed `max_tool_steps` value.
pub const MAX_TOOL_STEPS: usize = 8;

/// Default bounded sentence queue capacity decoupling LLM streaming from TTS synthesis.
pub const DEFAULT_TTS_QUEUE_CAPACITY: usize = 6;

/// Poll timeout for condition-variable waits so external [`CancelToken`] or
/// playback-generation changes take effect promptly.
const PIPELINE_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Ephemeral prompt appended when a turn exhausts `max_tool_steps` so the model
/// produces a concise spoken wrap-up instead of calling more tools or returning empty.
const MAX_TOOL_STEPS_SYNTHESIS_PROMPT: &str = "[Tool limit reached for this turn. Do not call any more tools. Briefly tell the user in plain spoken language what you checked, what you found so far, and any next step.]";

/// Spoken fallback when an LLM step finishes with empty text and no tools ran.
const EMPTY_REPLY_FALLBACK_NO_TOOLS: &str =
    "Sorry, I didn't get a response. Could you try that again?";

/// Spoken fallback when an LLM step or final synthesis after tool execution returns
/// empty text or fails without being cancelled.
const EMPTY_REPLY_FALLBACK_AFTER_TOOLS: &str = "I finished running the tools, but couldn't generate a spoken summary. You can check the tool details in the HUD or ask me to continue.";

/// Configuration for [`LocalConversationEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationEngineConfig {
    /// Maximum rolling user/assistant turn pairs retained in memory (default `12`).
    pub max_history_turns: usize,
    /// Streaming sentence chunking thresholds for TTS dispatch.
    pub chunker: SentenceChunkerConfig,
    /// Bounded sentence queue capacity between LLM streaming and TTS synthesis
    /// (default `6`, clamped to `>= 1`).
    pub tts_queue_capacity: usize,
    /// Record interrupted turns (user + completed balanced tool steps + spoken
    /// assistant prefix suffixed with `" [interrupted]"`) when cancelled after
    /// speech output has started (default `false`).
    pub record_interrupted_turns: bool,
}

impl Default for ConversationEngineConfig {
    fn default() -> Self {
        Self {
            max_history_turns: 12,
            chunker: SentenceChunkerConfig::default(),
            tts_queue_capacity: DEFAULT_TTS_QUEUE_CAPACITY,
            record_interrupted_turns: false,
        }
    }
}

/// Modular local awake conversation engine combining swappable STT, LLM, and TTS backends.
///
/// Streams LLM deltas through [`SentenceChunker`] directly into [`TtsEngine`]
/// and tags every synthesized 16 kHz PCM slice with the active [`AudioSink`]
/// playback generation so barge-in or `Sleep` drops in-flight audio immediately.
pub struct LocalConversationEngine<S, L, T> {
    stt: S,
    llm: L,
    tts: T,
    history: Vec<ChatMessage>,
    config: ConversationEngineConfig,
    tool_dispatcher: Option<Box<dyn ToolTurnDispatcher>>,
    max_tool_steps: usize,
}

impl<S, L, T> fmt::Debug for LocalConversationEngine<S, L, T>
where
    S: fmt::Debug,
    L: fmt::Debug,
    T: fmt::Debug,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalConversationEngine")
            .field("stt", &self.stt)
            .field("llm", &self.llm)
            .field("tts", &self.tts)
            .field("history", &self.history)
            .field("config", &self.config)
            .field("has_tool_dispatcher", &self.tool_dispatcher.is_some())
            .field("max_tool_steps", &self.max_tool_steps)
            .finish()
    }
}

impl<S, L, T> LocalConversationEngine<S, L, T>
where
    S: SttEngine,
    L: LlmBackend,
    T: TtsEngine,
{
    /// Construct a conversation engine with default configuration (`12` rolling turns).
    #[must_use]
    pub fn new(stt: S, llm: L, tts: T) -> Self {
        Self::with_config(stt, llm, tts, ConversationEngineConfig::default())
    }

    /// Construct a conversation engine with explicit [`ConversationEngineConfig`].
    #[must_use]
    pub fn with_config(stt: S, llm: L, tts: T, config: ConversationEngineConfig) -> Self {
        Self {
            stt,
            llm,
            tts,
            history: Vec::new(),
            config,
            tool_dispatcher: None,
            max_tool_steps: DEFAULT_MAX_TOOL_STEPS,
        }
    }

    /// Attach a [`ToolTurnDispatcher`] enabling multi-step local tool calling.
    #[must_use]
    pub fn with_tool_dispatcher(mut self, dispatcher: Box<dyn ToolTurnDispatcher>) -> Self {
        self.tool_dispatcher = Some(dispatcher);
        self
    }

    /// Replace or clear the active [`ToolTurnDispatcher`].
    pub fn set_tool_dispatcher(&mut self, dispatcher: Option<Box<dyn ToolTurnDispatcher>>) {
        self.tool_dispatcher = dispatcher;
    }

    /// Override the maximum number of tool-calling steps per turn (clamped to `1..=8`, default `4`).
    #[must_use]
    pub fn with_max_tool_steps(mut self, max_tool_steps: usize) -> Self {
        self.max_tool_steps = max_tool_steps.clamp(MIN_TOOL_STEPS, MAX_TOOL_STEPS);
        self
    }

    /// Update the maximum number of tool-calling steps per turn (clamped to `1..=8`).
    pub fn set_max_tool_steps(&mut self, max_tool_steps: usize) {
        self.max_tool_steps = max_tool_steps.clamp(MIN_TOOL_STEPS, MAX_TOOL_STEPS);
    }

    /// Configured maximum number of tool-calling steps per turn (`1..=8`).
    #[must_use]
    pub const fn max_tool_steps(&self) -> usize {
        self.max_tool_steps
    }

    /// Rolling conversation history (excluding the dynamic system prompt).
    #[must_use]
    pub fn history(&self) -> &[ChatMessage] {
        &self.history
    }

    /// Borrow the STT backend.
    #[must_use]
    pub const fn stt(&self) -> &S {
        &self.stt
    }

    /// Borrow the LLM backend.
    #[must_use]
    pub const fn llm(&self) -> &L {
        &self.llm
    }

    /// Borrow the TTS backend.
    #[must_use]
    pub const fn tts(&self) -> &T {
        &self.tts
    }

    fn build_messages(&self, system_prompt: &str, user_transcript: &str) -> Vec<ChatMessage> {
        let mut messages = Vec::with_capacity(self.history.len() + 2);
        if !system_prompt.trim().is_empty() {
            messages.push(ChatMessage::system(system_prompt));
        }
        messages.extend(self.history.iter().cloned());
        messages.push(ChatMessage::user(user_transcript));
        messages
    }

    fn trim_history_to_max_turns(&mut self) {
        if self.config.max_history_turns == 0 {
            self.history.clear();
            return;
        }
        loop {
            let mut user_positions = self
                .history
                .iter()
                .enumerate()
                .filter_map(|(idx, msg)| (msg.role == ChatRole::User).then_some(idx));
            let user_turn_count = user_positions.clone().count();
            if user_turn_count <= self.config.max_history_turns {
                break;
            }
            let _first = user_positions.next();
            if let Some(second_user_idx) = user_positions.next() {
                self.history.drain(..second_user_idx);
            } else {
                self.history.clear();
                break;
            }
        }
    }

    fn record_turn(&mut self, user_transcript: String, assistant_reply: String) {
        if self.config.max_history_turns == 0 {
            self.history.clear();
            return;
        }
        self.history.push(ChatMessage::user(user_transcript));
        self.history.push(ChatMessage::assistant(assistant_reply));
        self.trim_history_to_max_turns();
    }

    fn record_interrupted_turn(
        &mut self,
        user_transcript: String,
        completed_tool_steps: Vec<ChatMessage>,
        spoken_prefix: &str,
    ) {
        if !self.config.record_interrupted_turns || self.config.max_history_turns == 0 {
            return;
        }
        let trimmed = spoken_prefix.trim();
        if trimmed.is_empty() && completed_tool_steps.is_empty() {
            return;
        }
        self.history.push(ChatMessage::user(user_transcript));
        self.history.extend(completed_tool_steps);
        let interrupted_reply = if trimmed.is_empty() {
            "[interrupted]".to_owned()
        } else {
            format!("{trimmed} [interrupted]")
        };
        self.history.push(ChatMessage::assistant(interrupted_reply));
        self.trim_history_to_max_turns();
    }
}

struct PipelineQueueState {
    deltas: VecDeque<String>,
    sentences: VecDeque<String>,
    closed: bool,
    aborted: bool,
}

struct SentencePipeline {
    capacity: usize,
    state: Mutex<PipelineQueueState>,
    not_empty: Condvar,
    not_full: Condvar,
}

enum PopOutcome {
    Work {
        deltas: Vec<String>,
        sentence: Option<String>,
    },
    Done,
    Cancelled,
}

impl SentencePipeline {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            state: Mutex::new(PipelineQueueState {
                deltas: VecDeque::new(),
                sentences: VecDeque::new(),
                closed: false,
                aborted: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
        }
    }

    fn push_delta(&self, delta: String) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.aborted {
            return false;
        }
        guard.deltas.push_back(delta);
        self.not_empty.notify_one();
        true
    }

    fn push_sentence(&self, sentence: String, cancel: &CancelToken) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while guard.sentences.len() >= self.capacity && !guard.aborted && !cancel.is_cancelled() {
            let (next_guard, _) = self
                .not_full
                .wait_timeout(guard, PIPELINE_POLL_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
        }
        if guard.aborted || cancel.is_cancelled() {
            return false;
        }
        guard.sentences.push_back(sentence);
        self.not_empty.notify_one();
        true
    }

    fn close_producer(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed = true;
        self.not_empty.notify_all();
    }

    fn abort_queue(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.aborted = true;
        guard.closed = true;
        guard.sentences.clear();
        guard.deltas.clear();
        self.not_full.notify_all();
        self.not_empty.notify_all();
    }

    fn is_aborted(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .aborted
    }

    fn abort(&self, cancel: &CancelToken) {
        cancel.cancel();
        self.abort_queue();
    }

    fn drain_deltas(&self) -> Vec<String> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.deltas.drain(..).collect()
    }

    fn pop_work<F>(&self, cancel: &CancelToken, generation_matches: F) -> PopOutcome
    where
        F: Fn() -> bool,
    {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if cancel.is_cancelled() || !generation_matches() {
                return PopOutcome::Cancelled;
            }
            let deltas: Vec<String> = guard.deltas.drain(..).collect();
            let sentence = guard.sentences.pop_front();
            if sentence.is_some() {
                self.not_full.notify_one();
            }
            if !deltas.is_empty() || sentence.is_some() {
                return PopOutcome::Work { deltas, sentence };
            }
            if guard.closed || guard.aborted {
                return PopOutcome::Done;
            }
            let (next_guard, _) = self
                .not_empty
                .wait_timeout(guard, PIPELINE_POLL_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
        }
    }
}

/// RAII unwind guard ensuring any panic on either producer or consumer side
/// immediately aborts the pipeline and unblocks the opposite side instead of
/// deadlocking in `push_sentence`, `pop_work`, or `thread::scope` join.
struct PipelineAbortGuard<'a> {
    pipeline: &'a SentencePipeline,
    cancel: &'a CancelToken,
    armed: bool,
}

impl<'a> PipelineAbortGuard<'a> {
    const fn new(pipeline: &'a SentencePipeline, cancel: &'a CancelToken) -> Self {
        Self {
            pipeline,
            cancel,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PipelineAbortGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.pipeline.abort(self.cancel);
        }
    }
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn interrupted_spoken_prefix(
    step_spoken_sentences: &[String],
    turn_spoken_sentences: &[String],
) -> String {
    let step_prefix = step_spoken_sentences.join(" ");
    if step_prefix.trim().is_empty() {
        turn_spoken_sentences.join(" ")
    } else {
        step_prefix
    }
}

enum StepRunOutcome {
    Completed { output: LlmStepOutput },
    Cancelled,
}

/// Emit `fallback` as an `AssistantDelta` and speak it through `tts`, strictly
/// respecting `cancel` and `generation`. Returns `Ok(true)` if spoken cleanly,
/// or `Ok(false)` if cancelled / superseded before or during playback.
#[allow(clippy::too_many_arguments)]
fn speak_fallback_reply<T: TtsEngine>(
    tts: &mut T,
    fallback: &str,
    generation: u64,
    speaking_started: &mut bool,
    step_spoken_sentences: &mut Vec<String>,
    cancel: &CancelToken,
    audio_out: &mut dyn AudioSink,
    on_event: &mut dyn FnMut(TurnEvent),
) -> Result<bool, VoiceError> {
    if cancel.is_cancelled() || audio_out.current_generation() != generation {
        return Ok(false);
    }
    on_event(TurnEvent::AssistantDelta(fallback.to_owned()));
    if cancel.is_cancelled() || audio_out.current_generation() != generation {
        return Ok(false);
    }

    let mut sentence_started_audio = false;
    let synth_outcome = catch_unwind(AssertUnwindSafe(|| {
        tts.synthesize_16khz(fallback, cancel, &mut |pcm_chunk| {
            cancel.check()?;
            if audio_out.current_generation() != generation {
                return Err(VoiceError::Cancelled);
            }
            if !pcm_chunk.is_empty() {
                if !*speaking_started {
                    *speaking_started = true;
                    on_event(TurnEvent::SpeakingStarted);
                }
                audio_out.push_pcm_16khz(pcm_chunk, generation)?;
                if !sentence_started_audio {
                    sentence_started_audio = true;
                    step_spoken_sentences.push(fallback.to_owned());
                }
            }
            Ok(())
        })
    }));

    match synth_outcome {
        Ok(Ok(())) => {
            if cancel.is_cancelled() || audio_out.current_generation() != generation {
                Ok(false)
            } else {
                Ok(true)
            }
        }
        Ok(Err(VoiceError::Cancelled)) => Ok(false),
        Ok(Err(err)) => Err(err),
        Err(payload) => {
            let msg = panic_payload_message(payload.as_ref());
            Err(VoiceError::Tts(format!("TTS synthesis panicked: {msg}")))
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_streaming_step<L: LlmBackend + Send, T: TtsEngine>(
    llm: &mut L,
    tts: &mut T,
    chunker_cfg: SentenceChunkerConfig,
    tts_queue_capacity: usize,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    tool_choice: Option<ToolChoice>,
    generation: u64,
    speaking_started: &mut bool,
    step_spoken_sentences: &mut Vec<String>,
    cancel: &CancelToken,
    audio_out: &mut dyn AudioSink,
    on_event: &mut dyn FnMut(TurnEvent),
) -> Result<StepRunOutcome, VoiceError> {
    if cancel.is_cancelled() || audio_out.current_generation() != generation {
        return Ok(StepRunOutcome::Cancelled);
    }

    let pipeline = SentencePipeline::new(tts_queue_capacity);
    let mut tts_error: Option<VoiceError> = None;
    let mut consumer_cancelled = false;

    let llm_result = thread::scope(|scope| {
        let llm_handle = scope.spawn(|| -> Result<LlmStepOutput, VoiceError> {
            let mut producer_guard = PipelineAbortGuard::new(&pipeline, cancel);
            let mut chunker = SentenceChunker::new(chunker_cfg);
            let mut producer_aborted = false;

            let step_outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut handle_delta = |delta: &str| {
                    if producer_aborted || cancel.is_cancelled() {
                        producer_aborted = true;
                        return;
                    }
                    if !pipeline.push_delta(delta.to_owned()) {
                        producer_aborted = true;
                        cancel.cancel();
                        return;
                    }
                    for sentence in chunker.push_delta(delta) {
                        if !pipeline.push_sentence(sentence, cancel) {
                            producer_aborted = true;
                            cancel.cancel();
                            return;
                        }
                    }
                };

                if let Some(choice) = tool_choice {
                    llm.stream_chat_with_tool_choice(
                        messages,
                        tools,
                        choice,
                        cancel,
                        &mut handle_delta,
                    )
                } else {
                    llm.stream_chat(messages, cancel, &mut handle_delta)
                        .map(|content| LlmStepOutput {
                            content,
                            tool_calls: Vec::new(),
                        })
                }
            }));

            let step_res = match step_outcome {
                Ok(res) => res,
                Err(payload) => {
                    let msg = panic_payload_message(payload.as_ref());
                    pipeline.abort(cancel);
                    producer_guard.disarm();
                    return Err(VoiceError::Llm(format!(
                        "pipelined LLM streaming worker panicked: {msg}"
                    )));
                }
            };

            match step_res {
                Ok(output) => {
                    if !producer_aborted && !cancel.is_cancelled() {
                        if let Some(remainder) = chunker.flush_remainder() {
                            let _ = pipeline.push_sentence(remainder, cancel);
                        }
                    }
                    pipeline.close_producer();
                    producer_guard.disarm();
                    Ok(output)
                }
                Err(err) => {
                    if matches!(err, VoiceError::Cancelled) {
                        pipeline.close_producer();
                    } else {
                        // Abort only this step's queue without cancelling the caller's
                        // turn-level CancelToken so non-cancelled fallback synthesis can speak.
                        pipeline.abort_queue();
                    }
                    producer_guard.disarm();
                    Err(err)
                }
            }
        });

        let mut consumer_guard = PipelineAbortGuard::new(&pipeline, cancel);
        loop {
            match pipeline.pop_work(cancel, || audio_out.current_generation() == generation) {
                PopOutcome::Cancelled => {
                    consumer_cancelled = true;
                    pipeline.abort(cancel);
                    break;
                }
                PopOutcome::Done => break,
                PopOutcome::Work { deltas, sentence } => {
                    for delta in deltas {
                        if cancel.is_cancelled() || audio_out.current_generation() != generation {
                            consumer_cancelled = true;
                            pipeline.abort(cancel);
                            break;
                        }
                        on_event(TurnEvent::AssistantDelta(delta));
                        if cancel.is_cancelled() || audio_out.current_generation() != generation {
                            consumer_cancelled = true;
                            pipeline.abort(cancel);
                            break;
                        }
                    }
                    if consumer_cancelled {
                        break;
                    }

                    if let Some(sentence) = sentence {
                        let mut sentence_started_audio = false;
                        let synth_outcome = catch_unwind(AssertUnwindSafe(|| {
                            tts.synthesize_16khz(&sentence, cancel, &mut |pcm_chunk| {
                                if pipeline.is_aborted() {
                                    return Err(VoiceError::Cancelled);
                                }
                                // Surface any freshly streamed LLM deltas promptly between TTS chunks.
                                for live_delta in pipeline.drain_deltas() {
                                    cancel.check()?;
                                    if audio_out.current_generation() != generation {
                                        return Err(VoiceError::Cancelled);
                                    }
                                    on_event(TurnEvent::AssistantDelta(live_delta));
                                }
                                cancel.check()?;
                                if audio_out.current_generation() != generation {
                                    return Err(VoiceError::Cancelled);
                                }
                                if !pcm_chunk.is_empty() {
                                    if !*speaking_started {
                                        *speaking_started = true;
                                        on_event(TurnEvent::SpeakingStarted);
                                    }
                                    audio_out.push_pcm_16khz(pcm_chunk, generation)?;
                                    if !sentence_started_audio {
                                        sentence_started_audio = true;
                                        step_spoken_sentences.push(sentence.clone());
                                    }
                                }
                                Ok(())
                            })
                        }));

                        match synth_outcome {
                            Ok(Ok(())) => {}
                            Ok(Err(VoiceError::Cancelled)) => {
                                if !pipeline.is_aborted() {
                                    consumer_cancelled = true;
                                    pipeline.abort(cancel);
                                }
                                break;
                            }
                            Ok(Err(err)) => {
                                tts_error = Some(err);
                                pipeline.abort(cancel);
                                break;
                            }
                            Err(payload) => {
                                let msg = panic_payload_message(payload.as_ref());
                                tts_error =
                                    Some(VoiceError::Tts(format!("TTS synthesis panicked: {msg}")));
                                pipeline.abort(cancel);
                                break;
                            }
                        }
                    }
                }
            }
        }
        consumer_guard.disarm();

        llm_handle.join().map_err(|_| {
            VoiceError::Llm("pipelined LLM streaming worker thread panicked".to_owned())
        })?
    });

    if let Some(err) = tts_error {
        return Err(err);
    }

    let output = match llm_result {
        Ok(out) => out,
        Err(VoiceError::Cancelled) => return Ok(StepRunOutcome::Cancelled),
        Err(err) => return Err(err),
    };

    if consumer_cancelled || cancel.is_cancelled() || audio_out.current_generation() != generation {
        return Ok(StepRunOutcome::Cancelled);
    }

    Ok(StepRunOutcome::Completed { output })
}

#[allow(clippy::too_many_lines)]
impl<S, L, T> ConversationEngine for LocalConversationEngine<S, L, T>
where
    S: SttEngine,
    L: LlmBackend + Send,
    T: TtsEngine,
{
    fn run_turn(
        &mut self,
        pcm_16khz: &[f32],
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError> {
        if cancel.is_cancelled() {
            on_event(TurnEvent::TurnCancelled);
            return Ok(TurnOutcome::Cancelled);
        }

        // Stage 1: Local STT.
        let transcript = match self.stt.transcribe(pcm_16khz, cancel) {
            Ok(text) => text.trim().to_owned(),
            Err(VoiceError::Cancelled) => {
                on_event(TurnEvent::TurnCancelled);
                return Ok(TurnOutcome::Cancelled);
            }
            Err(err) => return Err(err),
        };

        if cancel.is_cancelled() {
            on_event(TurnEvent::TurnCancelled);
            return Ok(TurnOutcome::Cancelled);
        }

        if transcript.is_empty() {
            return Ok(TurnOutcome::EmptyTranscript);
        }

        on_event(TurnEvent::Transcript(transcript.clone()));

        // Stage 2 + 3: Pipelined Streaming LLM (with optional multi-step tool loop)
        // -> SentenceChunker -> bounded queue -> TTS -> AudioSink.
        let mut working_messages = self.build_messages(system_prompt, &transcript);
        let generation = audio_out.current_generation();
        let mut speaking_started = false;
        let mut step_spoken_sentences: Vec<String> = Vec::new();
        let mut turn_spoken_sentences: Vec<String> = Vec::new();
        let mut completed_tool_steps: Vec<ChatMessage> = Vec::new();
        let tool_defs: Vec<ToolDefinition> = self
            .tool_dispatcher
            .as_ref()
            .map(|d| d.tool_definitions())
            .unwrap_or_default();

        // Fast path: single-pass stream_chat when no tools are configured.
        if self.tool_dispatcher.is_none() || tool_defs.is_empty() {
            let StepRunOutcome::Completed { output } = run_streaming_step(
                &mut self.llm,
                &mut self.tts,
                self.config.chunker,
                self.config.tts_queue_capacity,
                &working_messages,
                &[],
                None,
                generation,
                &mut speaking_started,
                &mut step_spoken_sentences,
                cancel,
                audio_out,
                on_event,
            )?
            else {
                if speaking_started {
                    let prefix =
                        interrupted_spoken_prefix(&step_spoken_sentences, &turn_spoken_sentences);
                    self.record_interrupted_turn(transcript, completed_tool_steps, &prefix);
                }
                on_event(TurnEvent::TurnCancelled);
                return Ok(TurnOutcome::Cancelled);
            };

            let full_reply = if output.content.trim().is_empty() {
                let fallback = EMPTY_REPLY_FALLBACK_NO_TOOLS.to_owned();
                if !speak_fallback_reply(
                    &mut self.tts,
                    &fallback,
                    generation,
                    &mut speaking_started,
                    &mut step_spoken_sentences,
                    cancel,
                    audio_out,
                    on_event,
                )? {
                    if speaking_started {
                        let prefix = interrupted_spoken_prefix(
                            &step_spoken_sentences,
                            &turn_spoken_sentences,
                        );
                        self.record_interrupted_turn(transcript, completed_tool_steps, &prefix);
                    }
                    on_event(TurnEvent::TurnCancelled);
                    return Ok(TurnOutcome::Cancelled);
                }
                fallback
            } else {
                output.content
            };
            self.record_turn(transcript.clone(), full_reply.clone());
            on_event(TurnEvent::TurnCompleted {
                full_reply: full_reply.clone(),
            });
            return Ok(TurnOutcome::Completed {
                transcript,
                reply: full_reply,
            });
        }

        // Tool-enabled multi-step loop.
        let max_steps = self.max_tool_steps.clamp(MIN_TOOL_STEPS, MAX_TOOL_STEPS);
        for step in 0..max_steps {
            let StepRunOutcome::Completed { output } = run_streaming_step(
                &mut self.llm,
                &mut self.tts,
                self.config.chunker,
                self.config.tts_queue_capacity,
                &working_messages,
                &tool_defs,
                Some(ToolChoice::Auto),
                generation,
                &mut speaking_started,
                &mut step_spoken_sentences,
                cancel,
                audio_out,
                on_event,
            )?
            else {
                if speaking_started {
                    let prefix =
                        interrupted_spoken_prefix(&step_spoken_sentences, &turn_spoken_sentences);
                    self.record_interrupted_turn(transcript, completed_tool_steps, &prefix);
                }
                on_event(TurnEvent::TurnCancelled);
                return Ok(TurnOutcome::Cancelled);
            };

            if output.tool_calls.is_empty() {
                let full_reply = if output.content.trim().is_empty() {
                    let fallback = if completed_tool_steps.is_empty() {
                        EMPTY_REPLY_FALLBACK_NO_TOOLS
                    } else {
                        EMPTY_REPLY_FALLBACK_AFTER_TOOLS
                    }
                    .to_owned();
                    if !speak_fallback_reply(
                        &mut self.tts,
                        &fallback,
                        generation,
                        &mut speaking_started,
                        &mut step_spoken_sentences,
                        cancel,
                        audio_out,
                        on_event,
                    )? {
                        if speaking_started {
                            let prefix = interrupted_spoken_prefix(
                                &step_spoken_sentences,
                                &turn_spoken_sentences,
                            );
                            self.record_interrupted_turn(transcript, completed_tool_steps, &prefix);
                        }
                        on_event(TurnEvent::TurnCancelled);
                        return Ok(TurnOutcome::Cancelled);
                    }
                    fallback
                } else {
                    output.content
                };
                self.record_turn(transcript.clone(), full_reply.clone());
                on_event(TurnEvent::TurnCompleted {
                    full_reply: full_reply.clone(),
                });
                return Ok(TurnOutcome::Completed {
                    transcript,
                    reply: full_reply,
                });
            }

            // Stage the assistant tool_calls + matching tool_results in a local batch
            // so incomplete/cancelled tool steps NEVER leave unbalanced tool calls in history.
            let assistant_tc_msg =
                ChatMessage::assistant_tool_calls(output.content, &output.tool_calls);
            let mut pending_step_messages = Vec::with_capacity(output.tool_calls.len() + 1);
            pending_step_messages.push(assistant_tc_msg.clone());
            working_messages.push(assistant_tc_msg);

            for call in output.tool_calls {
                if cancel.is_cancelled() || audio_out.current_generation() != generation {
                    if speaking_started {
                        let prefix = interrupted_spoken_prefix(
                            &step_spoken_sentences,
                            &turn_spoken_sentences,
                        );
                        self.record_interrupted_turn(transcript, completed_tool_steps, &prefix);
                    }
                    on_event(TurnEvent::TurnCancelled);
                    return Ok(TurnOutcome::Cancelled);
                }

                on_event(TurnEvent::ToolCallStarted {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                });

                let tool_output = match self.tool_dispatcher.as_deref() {
                    Some(dispatcher) => {
                        dispatcher.execute_tool(&call.id, &call.name, &call.arguments, cancel)
                    }
                    None => softwake_tools::ToolOutput::failure(
                        "tool dispatcher unavailable",
                        "Tool dispatcher unavailable",
                    ),
                };

                if cancel.is_cancelled() || audio_out.current_generation() != generation {
                    if speaking_started {
                        let prefix = interrupted_spoken_prefix(
                            &step_spoken_sentences,
                            &turn_spoken_sentences,
                        );
                        self.record_interrupted_turn(transcript, completed_tool_steps, &prefix);
                    }
                    on_event(TurnEvent::TurnCancelled);
                    return Ok(TurnOutcome::Cancelled);
                }

                on_event(TurnEvent::ToolCallFinished {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    ok: tool_output.ok,
                    summary: tool_output.summary.clone(),
                });

                let result_msg = ChatMessage::tool_result(call.id, call.name, tool_output.content);
                pending_step_messages.push(result_msg.clone());
                working_messages.push(result_msg);
            }

            // Every tool call in this step received a matching tool_result -> strictly balanced!
            completed_tool_steps.extend(pending_step_messages);
            turn_spoken_sentences.append(&mut step_spoken_sentences);

            if step + 1 == max_steps {
                working_messages.push(ChatMessage::user(MAX_TOOL_STEPS_SYNTHESIS_PROMPT));
                let synth_res = run_streaming_step(
                    &mut self.llm,
                    &mut self.tts,
                    self.config.chunker,
                    self.config.tts_queue_capacity,
                    &working_messages,
                    &tool_defs,
                    Some(ToolChoice::None),
                    generation,
                    &mut speaking_started,
                    &mut step_spoken_sentences,
                    cancel,
                    audio_out,
                    on_event,
                );

                let full_reply = match synth_res {
                    Ok(StepRunOutcome::Completed { output }) => {
                        if output.content.trim().is_empty() {
                            let fallback = EMPTY_REPLY_FALLBACK_AFTER_TOOLS.to_owned();
                            if !speak_fallback_reply(
                                &mut self.tts,
                                &fallback,
                                generation,
                                &mut speaking_started,
                                &mut step_spoken_sentences,
                                cancel,
                                audio_out,
                                on_event,
                            )? {
                                if speaking_started {
                                    let prefix = interrupted_spoken_prefix(
                                        &step_spoken_sentences,
                                        &turn_spoken_sentences,
                                    );
                                    self.record_interrupted_turn(
                                        transcript,
                                        completed_tool_steps,
                                        &prefix,
                                    );
                                }
                                on_event(TurnEvent::TurnCancelled);
                                return Ok(TurnOutcome::Cancelled);
                            }
                            fallback
                        } else {
                            output.content
                        }
                    }
                    Ok(StepRunOutcome::Cancelled) | Err(VoiceError::Cancelled) => {
                        if speaking_started {
                            let prefix = interrupted_spoken_prefix(
                                &step_spoken_sentences,
                                &turn_spoken_sentences,
                            );
                            self.record_interrupted_turn(transcript, completed_tool_steps, &prefix);
                        }
                        on_event(TurnEvent::TurnCancelled);
                        return Ok(TurnOutcome::Cancelled);
                    }
                    Err(err) => {
                        let is_worker_panic = matches!(
                            &err,
                            VoiceError::Llm(msg) if msg.starts_with("pipelined LLM streaming worker")
                        );
                        if !matches!(err, VoiceError::Llm(_)) || is_worker_panic {
                            return Err(err);
                        }
                        if cancel.is_cancelled() || audio_out.current_generation() != generation {
                            if speaking_started {
                                let prefix = interrupted_spoken_prefix(
                                    &step_spoken_sentences,
                                    &turn_spoken_sentences,
                                );
                                self.record_interrupted_turn(
                                    transcript,
                                    completed_tool_steps,
                                    &prefix,
                                );
                            }
                            on_event(TurnEvent::TurnCancelled);
                            return Ok(TurnOutcome::Cancelled);
                        }
                        let fallback = EMPTY_REPLY_FALLBACK_AFTER_TOOLS.to_owned();
                        if !speak_fallback_reply(
                            &mut self.tts,
                            &fallback,
                            generation,
                            &mut speaking_started,
                            &mut step_spoken_sentences,
                            cancel,
                            audio_out,
                            on_event,
                        )? {
                            if speaking_started {
                                let prefix = interrupted_spoken_prefix(
                                    &step_spoken_sentences,
                                    &turn_spoken_sentences,
                                );
                                self.record_interrupted_turn(
                                    transcript,
                                    completed_tool_steps,
                                    &prefix,
                                );
                            }
                            on_event(TurnEvent::TurnCancelled);
                            return Ok(TurnOutcome::Cancelled);
                        }
                        fallback
                    }
                };

                self.record_turn(transcript.clone(), full_reply.clone());
                on_event(TurnEvent::TurnCompleted {
                    full_reply: full_reply.clone(),
                });
                return Ok(TurnOutcome::Completed {
                    transcript,
                    reply: full_reply,
                });
            }
        }

        if speaking_started {
            let prefix = interrupted_spoken_prefix(&step_spoken_sentences, &turn_spoken_sentences);
            self.record_interrupted_turn(transcript, completed_tool_steps, &prefix);
        }
        on_event(TurnEvent::TurnCancelled);
        Ok(TurnOutcome::Cancelled)
    }

    fn reset_history(&mut self) {
        self.history.clear();
    }

    fn shutdown(&mut self) {
        self.history.clear();
        self.llm.shutdown();
    }
}

/// CI-safe mock [`ConversationEngine`] returning a fixed reply and recording turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockConversationEngine {
    reply: String,
    turns: Vec<(String, usize)>,
    shutdown_count: usize,
}

impl Default for MockConversationEngine {
    fn default() -> Self {
        Self::new("ok")
    }
}

impl MockConversationEngine {
    /// Create a mock engine answering every awake turn with `reply`.
    #[must_use]
    pub fn new(reply: impl Into<String>) -> Self {
        Self {
            reply: reply.into(),
            turns: Vec::new(),
            shutdown_count: 0,
        }
    }

    /// Recorded `(system_prompt, pcm_sample_count)` pairs since the last reset.
    #[must_use]
    pub fn turns(&self) -> &[(String, usize)] {
        &self.turns
    }

    /// Number of times [`ConversationEngine::shutdown`] was called.
    #[must_use]
    pub const fn shutdown_count(&self) -> usize {
        self.shutdown_count
    }
}

impl ConversationEngine for MockConversationEngine {
    fn run_turn(
        &mut self,
        pcm_16khz: &[f32],
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError> {
        if cancel.is_cancelled() {
            on_event(TurnEvent::TurnCancelled);
            return Ok(TurnOutcome::Cancelled);
        }

        self.turns.push((system_prompt.to_owned(), pcm_16khz.len()));
        let transcript = "mock transcript".to_owned();
        on_event(TurnEvent::Transcript(transcript.clone()));
        on_event(TurnEvent::AssistantDelta(self.reply.clone()));

        let generation = audio_out.current_generation();
        on_event(TurnEvent::SpeakingStarted);
        audio_out.push_pcm_16khz(&[0.0; 160], generation)?;

        on_event(TurnEvent::TurnCompleted {
            full_reply: self.reply.clone(),
        });
        Ok(TurnOutcome::Completed {
            transcript,
            reply: self.reply.clone(),
        })
    }

    fn reset_history(&mut self) {
        self.turns.clear();
    }

    fn shutdown(&mut self) {
        self.turns.clear();
        self.shutdown_count += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use softwake_tools::ToolOutput;

    use super::{
        ConversationEngineConfig, LocalConversationEngine, MockConversationEngine,
        ToolTurnDispatcher,
    };
    use crate::llm::{ChatRole, MockLlm, MockLlmStep, ToolCall, ToolDefinition};
    use crate::stt::MockStt;
    use crate::traits::{
        AudioSink, CancelToken, ConversationEngine, MockAudioSink, TurnEvent, TurnOutcome,
    };
    use crate::tts::MockTts;

    #[test]
    fn full_turn_emits_events_streams_pcm_and_preserves_rolling_history() {
        let stt = MockStt::from_transcripts(["Hello Softwake", "What did I just say?"]);
        let llm = MockLlm::from_turns(vec![
            vec![
                "Hi ".to_owned(),
                "**there**! ".to_owned(),
                "How can I help?".to_owned(),
            ],
            vec!["You said hello.".to_owned()],
        ]);
        let tts = MockTts::new(2, 160);
        let mut engine = LocalConversationEngine::new(stt, llm, tts);

        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();
        let mut events = Vec::new();

        let outcome1 = engine
            .run_turn(
                &[0.1; 1_600],
                "You are Softwake.",
                &cancel,
                &mut sink,
                &mut |e| {
                    events.push(e);
                },
            )
            .expect("turn 1");

        assert_eq!(
            outcome1,
            TurnOutcome::Completed {
                transcript: "Hello Softwake".to_owned(),
                reply: "Hi **there**! How can I help?".to_owned(),
            }
        );
        assert_eq!(
            events.first(),
            Some(&TurnEvent::Transcript("Hello Softwake".to_owned()))
        );
        assert!(events.contains(&TurnEvent::AssistantDelta("Hi ".to_owned())));
        assert!(events.contains(&TurnEvent::SpeakingStarted));
        assert_eq!(
            events.last(),
            Some(&TurnEvent::TurnCompleted {
                full_reply: "Hi **there**! How can I help?".to_owned(),
            })
        );
        // Markdown stripped before TTS synthesis.
        assert_eq!(
            engine.tts().spoken(),
            &["Hi there!".to_owned(), "How can I help?".to_owned()]
        );
        assert_eq!(sink.total_samples(), 4 * 160);
        assert_eq!(engine.history().len(), 2);

        // Turn 2 must receive system prompt + prior turn history + new user message.
        let outcome2 = engine
            .run_turn(
                &[0.2; 1_600],
                "You are Softwake.",
                &cancel,
                &mut sink,
                &mut |_| {},
            )
            .expect("turn 2");
        assert!(matches!(outcome2, TurnOutcome::Completed { .. }));

        let req2 = &engine.llm().recorded_requests()[1];
        assert_eq!(req2.len(), 4);
        assert_eq!(req2[0].role, ChatRole::System);
        assert_eq!(req2[1].role, ChatRole::User);
        assert_eq!(req2[1].content, "Hello Softwake");
        assert_eq!(req2[2].role, ChatRole::Assistant);
        assert_eq!(req2[2].content, "Hi **there**! How can I help?");
        assert_eq!(req2[3].role, ChatRole::User);
        assert_eq!(req2[3].content, "What did I just say?");

        // Synchronous shutdown clears history and shuts down LLM backend.
        engine.shutdown();
        assert_eq!(engine.history(), []);
        assert_eq!(engine.llm().shutdown_calls(), 1);
    }

    #[test]
    fn rolling_history_respects_max_history_turns_cap() {
        let stt = MockStt::from_transcripts(["one", "two", "three"]);
        let llm = MockLlm::with_fixed_deltas(["ack."]);
        let tts = MockTts::new(1, 160);
        let cfg = ConversationEngineConfig {
            max_history_turns: 2,
            ..ConversationEngineConfig::default()
        };
        let mut engine = LocalConversationEngine::with_config(stt, llm, tts, cfg);
        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();

        for _ in 0..3 {
            engine
                .run_turn(&[0.0; 160], "sys", &cancel, &mut sink, &mut |_| {})
                .expect("turn");
        }

        // Only the last 2 turns ("two" and "three") remain in rolling history.
        assert_eq!(engine.history().len(), 4);
        assert_eq!(engine.history()[0].content, "two");
        assert_eq!(engine.history()[2].content, "three");
    }

    #[test]
    fn mid_llm_cancellation_aborts_immediately_and_emits_turn_cancelled() {
        let stt = MockStt::with_fixed("Tell me a long story");
        let llm = MockLlm::with_fixed_deltas([
            "Once upon a time ",
            "there was a quiet forest. ",
            "It went on forever.",
        ]);
        let tts = MockTts::new(2, 160);
        let mut engine = LocalConversationEngine::new(stt, llm, tts);

        let cancel = CancelToken::new();
        let cancel_on_delta = cancel.clone();
        let mut sink = MockAudioSink::new();
        let mut events = Vec::new();

        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |event| {
                if matches!(event, TurnEvent::AssistantDelta(_)) {
                    cancel_on_delta.cancel();
                }
                events.push(event);
            })
            .expect("cancelled turn returns Ok(Cancelled)");

        assert_eq!(outcome, TurnOutcome::Cancelled);
        assert_eq!(events.last(), Some(&TurnEvent::TurnCancelled));
        assert_eq!(sink.total_samples(), 0);
        assert_eq!(engine.history(), []);
    }

    #[test]
    fn mid_tts_cancellation_stops_pushing_pcm_and_emits_turn_cancelled() {
        let stt = MockStt::with_fixed("Speak two sentences");
        let llm = MockLlm::with_fixed_deltas([
            "First sentence is here. ",
            "Second sentence should never play.",
        ]);
        let tts = MockTts::new(4, 160);
        let mut engine = LocalConversationEngine::new(stt, llm, tts);

        let cancel = CancelToken::new();
        let cancel_on_speak = cancel.clone();
        let mut sink = MockAudioSink::new();
        let mut events = Vec::new();

        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |event| {
                if matches!(event, TurnEvent::SpeakingStarted) {
                    // Simulate instant barge-in right as speaking begins.
                    cancel_on_speak.cancel();
                }
                events.push(event);
            })
            .expect("cancelled mid-TTS returns Ok(Cancelled)");

        assert_eq!(outcome, TurnOutcome::Cancelled);
        assert!(events.contains(&TurnEvent::SpeakingStarted));
        assert_eq!(events.last(), Some(&TurnEvent::TurnCancelled));
        // Only the very first 160-sample chunk pushed before cancellation took effect;
        // remaining 3 chunks of sentence 1 and all of sentence 2 were aborted.
        assert_eq!(sink.total_samples(), 160);
        assert_eq!(
            engine.tts().spoken(),
            &["First sentence is here.".to_owned()]
        );
        assert_eq!(engine.history(), []);
    }

    #[test]
    fn mock_conversation_engine_supports_reset_alias_and_shutdown() {
        let mut engine = MockConversationEngine::new("acknowledged");
        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();
        let outcome = engine
            .run_turn(&[0.0; 160], "sys", &cancel, &mut sink, &mut |_| {})
            .expect("mock turn");
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        assert_eq!(engine.turns().len(), 1);

        engine.reset();
        assert_eq!(engine.turns(), []);

        engine.shutdown();
        assert_eq!(engine.shutdown_count(), 1);
        assert_eq!(sink.current_generation(), 0);
    }

    struct MockToolDispatcher {
        defs: Vec<ToolDefinition>,
        calls: Arc<Mutex<Vec<(String, String, String)>>>,
        cancel_after_first: bool,
    }

    impl ToolTurnDispatcher for MockToolDispatcher {
        fn tool_definitions(&self) -> Vec<ToolDefinition> {
            self.defs.clone()
        }

        fn execute_tool(
            &self,
            call_id: &str,
            name: &str,
            arguments: &str,
            cancel: &CancelToken,
        ) -> ToolOutput {
            let mut calls = self.calls.lock().expect("lock");
            calls.push((call_id.to_owned(), name.to_owned(), arguments.to_owned()));
            if self.cancel_after_first {
                cancel.cancel();
            }
            ToolOutput::success(
                format!(r#"{{"tool":"{name}","status":"ok"}}"#),
                format!("{name} succeeded"),
            )
        }
    }

    fn sample_tool_defs() -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            name: "orca_status".to_owned(),
            description: "Inspect Orca status".to_owned(),
            parameters: json!({"type": "object", "properties": {}}),
        }]
    }

    #[test]
    fn tool_loop_executes_tool_speaks_final_answer_and_keeps_history_compact() {
        let stt = MockStt::with_fixed("Check Orca status");
        let llm = MockLlm::from_steps(vec![
            MockLlmStep::tool_calls(
                Vec::<String>::new(),
                vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            ),
            MockLlmStep::text(["Orca is healthy and all workers are green."]),
        ]);
        let tts = MockTts::new(2, 160);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::clone(&calls),
            cancel_after_first: false,
        };
        let mut engine =
            LocalConversationEngine::new(stt, llm, tts).with_tool_dispatcher(Box::new(dispatcher));

        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();
        let mut events = Vec::new();

        let outcome = engine
            .run_turn(
                &[0.1; 800],
                "You are Softwake.",
                &cancel,
                &mut sink,
                &mut |e| {
                    events.push(e);
                },
            )
            .expect("tool turn succeeds");

        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                transcript: "Check Orca status".to_owned(),
                reply: "Orca is healthy and all workers are green.".to_owned(),
            }
        );

        let executed = calls.lock().expect("lock");
        assert_eq!(
            *executed,
            vec![(
                "call_1".to_owned(),
                "orca_status".to_owned(),
                "{}".to_owned()
            )]
        );
        drop(executed);

        assert!(events.contains(&TurnEvent::ToolCallStarted {
            call_id: "call_1".to_owned(),
            name: "orca_status".to_owned(),
        }));
        assert!(events.contains(&TurnEvent::ToolCallFinished {
            call_id: "call_1".to_owned(),
            name: "orca_status".to_owned(),
            ok: true,
            summary: "orca_status succeeded".to_owned(),
        }));
        assert_eq!(
            engine.tts().spoken(),
            &["Orca is healthy and all workers are green.".to_owned()]
        );
        assert_eq!(sink.total_samples(), 2 * 160);

        // Rolling history must contain ONLY (user, assistant), never tool JSON payloads.
        assert_eq!(engine.history().len(), 2);
        assert_eq!(engine.history()[0].role, ChatRole::User);
        assert_eq!(engine.history()[0].content, "Check Orca status");
        assert_eq!(engine.history()[1].role, ChatRole::Assistant);
        assert_eq!(
            engine.history()[1].content,
            "Orca is healthy and all workers are green."
        );
        assert!(engine.history()[1].tool_calls.is_none());

        // Step 2 received the assistant tool_calls message + tool result message.
        let step2_msgs = &engine.llm().recorded_requests()[1];
        assert_eq!(step2_msgs.len(), 4);
        assert_eq!(step2_msgs[2].role, ChatRole::Assistant);
        assert!(step2_msgs[2].tool_calls.is_some());
        assert_eq!(step2_msgs[3].role, ChatRole::Tool);
        assert_eq!(step2_msgs[3].tool_call_id.as_deref(), Some("call_1"));
    }

    #[test]
    fn tool_loop_cancellation_stops_before_subsequent_tools() {
        let stt = MockStt::with_fixed("Run two tools");
        let llm = MockLlm::from_steps(vec![MockLlmStep::tool_calls(
            Vec::<String>::new(),
            vec![
                ToolCall {
                    id: "call_a".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                },
                ToolCall {
                    id: "call_b".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                },
            ],
        )]);
        let tts = MockTts::new(1, 160);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::clone(&calls),
            cancel_after_first: true,
        };
        let mut engine =
            LocalConversationEngine::new(stt, llm, tts).with_tool_dispatcher(Box::new(dispatcher));

        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();
        let mut events = Vec::new();

        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |e| {
                events.push(e);
            })
            .expect("cancelled tool loop returns Ok(Cancelled)");

        assert_eq!(outcome, TurnOutcome::Cancelled);
        assert_eq!(events.last(), Some(&TurnEvent::TurnCancelled));
        // Second tool must NEVER run after cancellation.
        assert_eq!(calls.lock().expect("lock").len(), 1);
        assert_eq!(calls.lock().expect("lock")[0].0, "call_a");
        assert_eq!(engine.history(), []);
        assert_eq!(sink.total_samples(), 0);
    }

    #[test]
    fn tool_loop_max_steps_triggers_final_synthesis_pass_without_tools() {
        let stt = MockStt::with_fixed("Keep checking");
        let llm = MockLlm::from_steps(vec![
            MockLlmStep::tool_calls(
                Vec::<String>::new(),
                vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            ),
            MockLlmStep::tool_calls(
                Vec::<String>::new(),
                vec![ToolCall {
                    id: "call_2".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            ),
            MockLlmStep::text(["Synthesized concise answer after tool limit."]),
        ]);
        let tts = MockTts::new(1, 160);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::clone(&calls),
            cancel_after_first: false,
        };
        let mut engine = LocalConversationEngine::new(stt, llm, tts)
            .with_tool_dispatcher(Box::new(dispatcher))
            .with_max_tool_steps(2);

        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();

        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect("synthesis pass succeeds");

        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                transcript: "Keep checking".to_owned(),
                reply: "Synthesized concise answer after tool limit.".to_owned(),
            }
        );
        assert_eq!(calls.lock().expect("lock").len(), 2);
        // 2 tool-calling steps (with tools) + 1 final synthesis step (tools = &[]).
        assert_eq!(engine.llm().recorded_tools().len(), 3);
        assert_eq!(engine.llm().recorded_tools()[0].len(), 1);
        assert_eq!(engine.llm().recorded_tools()[1].len(), 1);
        assert_eq!(engine.llm().recorded_tools()[2], []);
        assert_eq!(
            engine.tts().spoken(),
            &["Synthesized concise answer after tool limit.".to_owned()]
        );
        assert_eq!(engine.history().len(), 2);
    }

    #[test]
    fn pipelined_llm_streams_next_sentence_while_tts_synthesizes_first() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        use crate::llm::{ChatMessage, LlmBackend};
        use crate::traits::VoiceError;
        use crate::tts::TtsEngine;

        struct OverlapLlm {
            tts_entered_first: Arc<AtomicBool>,
            llm_emitted_second_during_first_tts: Arc<AtomicBool>,
        }

        impl LlmBackend for OverlapLlm {
            fn stream_chat(
                &mut self,
                _messages: &[ChatMessage],
                cancel: &CancelToken,
                on_delta: &mut dyn FnMut(&str),
            ) -> Result<String, VoiceError> {
                cancel.check()?;
                on_delta("First sentence ready. ");
                // Wait briefly until TTS enters synthesis for sentence 1, proving overlap.
                let deadline = Instant::now() + Duration::from_secs(2);
                while !self.tts_entered_first.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    self.tts_entered_first.load(Ordering::Acquire),
                    "TTS should have started sentence 1 while LLM is still running"
                );
                on_delta("Second sentence streamed concurrently.");
                self.llm_emitted_second_during_first_tts
                    .store(true, Ordering::Release);
                Ok("First sentence ready. Second sentence streamed concurrently.".to_owned())
            }
        }

        struct OverlapTts {
            tts_entered_first: Arc<AtomicBool>,
            llm_emitted_second_during_first_tts: Arc<AtomicBool>,
            spoken: Vec<String>,
        }

        impl TtsEngine for OverlapTts {
            fn synthesize_16khz(
                &mut self,
                text: &str,
                cancel: &CancelToken,
                on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
            ) -> Result<(), VoiceError> {
                cancel.check()?;
                self.spoken.push(text.to_owned());
                if self.spoken.len() == 1 {
                    self.tts_entered_first.store(true, Ordering::Release);
                    // Wait for LLM to finish streaming sentence 2 WHILE we are still inside TTS sentence 1!
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !self
                        .llm_emitted_second_during_first_tts
                        .load(Ordering::Acquire)
                        && Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(
                        self.llm_emitted_second_during_first_tts
                            .load(Ordering::Acquire),
                        "LLM must overlap and emit sentence 2 while TTS is synthesizing sentence 1"
                    );
                }
                on_chunk(&[0.1; 160])
            }
        }

        let tts_entered = Arc::new(AtomicBool::new(false));
        let llm_second = Arc::new(AtomicBool::new(false));
        let stt = MockStt::with_fixed("Overlap test");
        let llm = OverlapLlm {
            tts_entered_first: Arc::clone(&tts_entered),
            llm_emitted_second_during_first_tts: Arc::clone(&llm_second),
        };
        let tts = OverlapTts {
            tts_entered_first: Arc::clone(&tts_entered),
            llm_emitted_second_during_first_tts: Arc::clone(&llm_second),
            spoken: Vec::new(),
        };
        let mut engine = LocalConversationEngine::new(stt, llm, tts);
        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();

        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect("overlapped turn succeeds");
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        assert_eq!(
            engine.tts().spoken,
            vec![
                "First sentence ready.".to_owned(),
                "Second sentence streamed concurrently.".to_owned(),
            ]
        );
        assert_eq!(sink.total_samples(), 320);
    }

    #[test]
    fn cancel_while_bounded_tts_queue_is_full_does_not_deadlock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use crate::llm::{ChatMessage, LlmBackend};
        use crate::traits::VoiceError;
        use crate::tts::TtsEngine;

        struct BurstLlm {
            sent: Arc<AtomicUsize>,
        }

        impl LlmBackend for BurstLlm {
            fn stream_chat(
                &mut self,
                _messages: &[ChatMessage],
                cancel: &CancelToken,
                on_delta: &mut dyn FnMut(&str),
            ) -> Result<String, VoiceError> {
                let mut full = String::new();
                for i in 0..12 {
                    cancel.check()?;
                    let s = format!("Sentence number {i} is ready. ");
                    full.push_str(&s);
                    on_delta(&s);
                    self.sent.fetch_add(1, Ordering::SeqCst);
                }
                Ok(full)
            }
        }

        struct SlowCancelTts {
            sent: Arc<AtomicUsize>,
            spoken: Vec<String>,
        }

        impl TtsEngine for SlowCancelTts {
            fn synthesize_16khz(
                &mut self,
                text: &str,
                cancel: &CancelToken,
                on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
            ) -> Result<(), VoiceError> {
                cancel.check()?;
                self.spoken.push(text.to_owned());
                // Wait briefly so the LLM fills the bounded queue (capacity 2) and blocks on send.
                for _ in 0..40 {
                    if self.sent.load(Ordering::SeqCst) >= 3 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                on_chunk(&[0.2; 160])?;
                // Cancel while producer is blocked on full bounded queue!
                cancel.cancel();
                Err(VoiceError::Cancelled)
            }
        }

        let sent = Arc::new(AtomicUsize::new(0));
        let cfg = ConversationEngineConfig {
            tts_queue_capacity: 2,
            record_interrupted_turns: true,
            ..ConversationEngineConfig::default()
        };
        let mut engine = LocalConversationEngine::with_config(
            MockStt::with_fixed("Burst"),
            BurstLlm {
                sent: Arc::clone(&sent),
            },
            SlowCancelTts {
                sent: Arc::clone(&sent),
                spoken: Vec::new(),
            },
            cfg,
        );
        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();

        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect("cancelled cleanly without deadlock");
        assert_eq!(outcome, TurnOutcome::Cancelled);
        assert_eq!(engine.tts().spoken, vec!["Sentence number 0 is ready."]);
        // Only the spoken sentence was recorded, NEVER dropped queued sentences!
        assert_eq!(engine.history().len(), 2);
        assert_eq!(
            engine.history()[1].content,
            "Sentence number 0 is ready. [interrupted]"
        );
    }

    #[test]
    fn tts_error_propagates_cleanly_when_bounded_queue_is_full() {
        use std::time::Duration;

        use crate::traits::VoiceError;
        use crate::tts::TtsEngine;

        struct FailingTts;

        impl TtsEngine for FailingTts {
            fn synthesize_16khz(
                &mut self,
                _text: &str,
                _cancel: &CancelToken,
                _on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
            ) -> Result<(), VoiceError> {
                std::thread::sleep(Duration::from_millis(30));
                Err(VoiceError::Tts("cloud tts 502 bad gateway".to_owned()))
            }
        }

        let llm = MockLlm::with_fixed_deltas([
            "Sentence one. ",
            "Sentence two. ",
            "Sentence three. ",
            "Sentence four. ",
            "Sentence five. ",
            "Sentence six. ",
        ]);
        let cfg = ConversationEngineConfig {
            tts_queue_capacity: 2,
            ..ConversationEngineConfig::default()
        };
        let mut engine = LocalConversationEngine::with_config(
            MockStt::with_fixed("Trigger tts error"),
            llm,
            FailingTts,
            cfg,
        );
        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();

        let err = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect_err("TTS error must propagate without deadlock");
        assert!(
            matches!(err, VoiceError::Tts(ref msg) if msg.contains("502")),
            "unexpected error: {err:?}"
        );
        assert_eq!(engine.history(), []);
    }

    #[test]
    fn record_interrupted_turns_records_mid_speech_and_balanced_completed_tool_steps() {
        // 1. Mid-speech interrupt after completed tool step keeps balanced (assistant_tool_calls, tool_result)
        let stt = MockStt::with_fixed("Check status and explain");
        let llm = MockLlm::from_steps(vec![
            MockLlmStep::tool_calls(
                Vec::<String>::new(),
                vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            ),
            MockLlmStep::text(["First spoken sentence. ", "Second dropped sentence."]),
        ]);
        let tts = MockTts::new(4, 160);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::clone(&calls),
            cancel_after_first: false,
        };
        let cfg = ConversationEngineConfig {
            record_interrupted_turns: true,
            max_history_turns: 2,
            ..ConversationEngineConfig::default()
        };
        let mut engine = LocalConversationEngine::with_config(stt, llm, tts, cfg)
            .with_tool_dispatcher(Box::new(dispatcher));

        let cancel = CancelToken::new();
        let cancel_on_speak = cancel.clone();
        let mut sink = MockAudioSink::new();
        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |event| {
                if matches!(event, TurnEvent::SpeakingStarted) {
                    cancel_on_speak.cancel();
                }
            })
            .expect("cancelled turn");
        assert_eq!(outcome, TurnOutcome::Cancelled);

        // History must have: User -> Assistant(tool_calls: [call_1]) -> Tool(call_1) -> Assistant("First spoken sentence. [interrupted]")
        let hist = engine.history();
        assert_eq!(hist.len(), 4, "{hist:?}");
        assert_eq!(hist[0].role, ChatRole::User);
        assert_eq!(hist[0].content, "Check status and explain");
        assert_eq!(hist[1].role, ChatRole::Assistant);
        assert_eq!(
            hist[1].tool_calls.as_ref().map(Vec::len),
            Some(1),
            "completed tool_calls preserved"
        );
        assert_eq!(hist[2].role, ChatRole::Tool);
        assert_eq!(hist[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(hist[3].role, ChatRole::Assistant);
        assert_eq!(hist[3].content, "First spoken sentence. [interrupted]");
        assert!(hist[3].tool_calls.is_none());
    }

    #[test]
    fn cancellation_mid_tool_loop_rolls_back_incomplete_tool_step_preserving_balance() {
        // Preamble speech starts audio (`speaking_started == true`), then model requests
        // 2 tools (`call_a`, `call_b`) and gets cancelled after `call_a` before `call_b` runs!
        // History MUST NOT contain a dangling assistant_tool_calls or orphan tool_result!
        let stt = MockStt::with_fixed("Run two tools with preamble");
        let llm = MockLlm::from_steps(vec![MockLlmStep::tool_calls(
            ["Let me check both for you. "],
            vec![
                ToolCall {
                    id: "call_a".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                },
                ToolCall {
                    id: "call_b".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                },
            ],
        )]);
        let tts = MockTts::new(1, 160);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::clone(&calls),
            cancel_after_first: true,
        };
        let cfg = ConversationEngineConfig {
            record_interrupted_turns: true,
            ..ConversationEngineConfig::default()
        };
        let mut engine = LocalConversationEngine::with_config(stt, llm, tts, cfg)
            .with_tool_dispatcher(Box::new(dispatcher));

        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();
        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect("cancelled mid-tool-loop");
        assert_eq!(outcome, TurnOutcome::Cancelled);

        // Strictly balanced: ONLY [User, Assistant("Let me check both for you. [interrupted]")]
        // with ZERO dangling tool_calls and ZERO orphan tool_result!
        let hist = engine.history();
        assert_eq!(hist.len(), 2, "{hist:?}");
        assert_eq!(hist[0].role, ChatRole::User);
        assert_eq!(hist[1].role, ChatRole::Assistant);
        assert_eq!(hist[1].content, "Let me check both for you. [interrupted]");
        assert!(hist[1].tool_calls.is_none());
        assert!(!hist.iter().any(|m| m.role == ChatRole::Tool));
    }

    #[test]
    fn llm_panic_inside_stream_chat_aborts_pipeline_without_deadlock() {
        use std::time::{Duration, Instant};

        use crate::llm::{ChatMessage, LlmBackend};
        use crate::traits::VoiceError;

        struct PanickingLlm;

        impl LlmBackend for PanickingLlm {
            fn stream_chat(
                &mut self,
                _messages: &[ChatMessage],
                _cancel: &CancelToken,
                _on_delta: &mut dyn FnMut(&str),
            ) -> Result<String, VoiceError> {
                panic!("simulated LLM panic mid-turn");
            }
        }

        let mut engine = LocalConversationEngine::new(
            MockStt::with_fixed("Trigger LLM panic"),
            PanickingLlm,
            MockTts::new(1, 160),
        );
        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();

        let started = Instant::now();
        let err = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect_err("LLM panic must surface as Err without deadlocking");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "LLM panic recovery took too long: {:?}",
            started.elapsed()
        );
        assert!(
            matches!(err, VoiceError::Llm(ref msg) if msg.contains("simulated LLM panic mid-turn")),
            "unexpected error: {err:?}"
        );
        assert_eq!(engine.history(), []);
    }

    #[test]
    fn tts_panic_while_bounded_queue_is_full_aborts_pipeline_without_deadlock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        use crate::llm::{ChatMessage, LlmBackend};
        use crate::traits::VoiceError;
        use crate::tts::TtsEngine;

        struct FloodingLlm {
            emitted: Arc<AtomicUsize>,
        }

        impl LlmBackend for FloodingLlm {
            fn stream_chat(
                &mut self,
                _messages: &[ChatMessage],
                cancel: &CancelToken,
                on_delta: &mut dyn FnMut(&str),
            ) -> Result<String, VoiceError> {
                let mut full = String::new();
                for i in 0..12 {
                    cancel.check()?;
                    let sentence = format!("Queued sentence number {i}. ");
                    full.push_str(&sentence);
                    on_delta(&sentence);
                    self.emitted.fetch_add(1, Ordering::SeqCst);
                }
                Ok(full)
            }
        }

        struct PanickingTts {
            emitted: Arc<AtomicUsize>,
        }

        impl TtsEngine for PanickingTts {
            fn synthesize_16khz(
                &mut self,
                _text: &str,
                _cancel: &CancelToken,
                _on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
            ) -> Result<(), VoiceError> {
                // Wait until the producer has filled the bounded queue (capacity = 2)
                // and is blocked in `push_sentence`.
                let deadline = Instant::now() + Duration::from_secs(1);
                while self.emitted.load(Ordering::SeqCst) < 3 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("simulated TTS panic on full queue");
            }
        }

        let emitted = Arc::new(AtomicUsize::new(0));
        let cfg = ConversationEngineConfig {
            tts_queue_capacity: 2,
            ..ConversationEngineConfig::default()
        };
        let mut engine = LocalConversationEngine::with_config(
            MockStt::with_fixed("Trigger TTS panic"),
            FloodingLlm {
                emitted: Arc::clone(&emitted),
            },
            PanickingTts {
                emitted: Arc::clone(&emitted),
            },
            cfg,
        );
        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();

        let started = Instant::now();
        let err = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect_err("TTS panic must surface as Err without deadlocking");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "TTS panic recovery took too long: {:?}",
            started.elapsed()
        );
        assert!(
            matches!(err, VoiceError::Tts(ref msg) if msg.contains("simulated TTS panic on full queue")),
            "unexpected error: {err:?}"
        );
        assert_eq!(engine.history(), []);
    }

    #[test]
    fn interrupted_history_preserves_step0_spoken_preamble_when_step1_cancels_before_speech() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use crate::llm::{ChatMessage, LlmBackend, LlmStepOutput};
        use crate::traits::VoiceError;

        struct TwoStepCancelLlm {
            step: AtomicUsize,
            cancel_to_trigger: CancelToken,
        }

        impl LlmBackend for TwoStepCancelLlm {
            fn stream_chat(
                &mut self,
                _messages: &[ChatMessage],
                _cancel: &CancelToken,
                _on_delta: &mut dyn FnMut(&str),
            ) -> Result<String, VoiceError> {
                unreachable!("tool-enabled turn uses stream_chat_with_tools");
            }

            fn stream_chat_with_tools(
                &mut self,
                _messages: &[ChatMessage],
                _tools: &[ToolDefinition],
                cancel: &CancelToken,
                on_delta: &mut dyn FnMut(&str),
            ) -> Result<LlmStepOutput, VoiceError> {
                let idx = self.step.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    on_delta("Preamble spoken aloud. ");
                    Ok(LlmStepOutput {
                        content: "Preamble spoken aloud. ".to_owned(),
                        tool_calls: vec![ToolCall {
                            id: "call_step0".to_owned(),
                            name: "orca_status".to_owned(),
                            arguments: "{}".to_owned(),
                        }],
                    })
                } else {
                    // Step 1 blocks without speaking any new text until cancel fires.
                    let trigger = self.cancel_to_trigger.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(25));
                        trigger.cancel();
                    });
                    while !cancel.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(VoiceError::Cancelled)
                }
            }
        }

        let cancel = CancelToken::new();
        let stt = MockStt::with_fixed("Check status with preamble");
        let llm = TwoStepCancelLlm {
            step: AtomicUsize::new(0),
            cancel_to_trigger: cancel.clone(),
        };
        let tts = MockTts::new(2, 160);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::clone(&calls),
            cancel_after_first: false,
        };
        let cfg = ConversationEngineConfig {
            record_interrupted_turns: true,
            ..ConversationEngineConfig::default()
        };
        let mut engine = LocalConversationEngine::with_config(stt, llm, tts, cfg)
            .with_tool_dispatcher(Box::new(dispatcher));

        let mut sink = MockAudioSink::new();
        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect("step 1 cancel returns Ok(Cancelled)");
        assert_eq!(outcome, TurnOutcome::Cancelled);

        // History must preserve balanced Step 0 tool call/result AND end with
        // Assistant("Preamble spoken aloud. [interrupted]"), NEVER bare "[interrupted]".
        let hist = engine.history();
        assert_eq!(hist.len(), 4, "{hist:?}");
        assert_eq!(hist[0].role, ChatRole::User);
        assert_eq!(hist[0].content, "Check status with preamble");
        assert_eq!(hist[1].role, ChatRole::Assistant);
        assert_eq!(hist[1].tool_calls.as_ref().map(Vec::len), Some(1));
        assert_eq!(hist[2].role, ChatRole::Tool);
        assert_eq!(hist[2].tool_call_id.as_deref(), Some("call_step0"));
        assert_eq!(hist[3].role, ChatRole::Assistant);
        assert_eq!(hist[3].content, "Preamble spoken aloud. [interrupted]");
        assert!(hist[3].tool_calls.is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn max_tool_steps_sends_synthesis_prompt_with_tool_choice_none_and_flushes_interim_narration() {
        use crate::llm::{ChatMessage, LlmBackend, LlmStepOutput, ToolChoice};
        use crate::traits::VoiceError;

        struct RecordingToolChoiceLlm {
            step: usize,
            recorded_choices: Vec<ToolChoice>,
            recorded_tool_counts: Vec<usize>,
            recorded_messages: Vec<Vec<ChatMessage>>,
        }

        impl LlmBackend for RecordingToolChoiceLlm {
            fn stream_chat(
                &mut self,
                _messages: &[ChatMessage],
                _cancel: &CancelToken,
                _on_delta: &mut dyn FnMut(&str),
            ) -> Result<String, VoiceError> {
                unreachable!()
            }

            fn stream_chat_with_tools(
                &mut self,
                _messages: &[ChatMessage],
                _tools: &[ToolDefinition],
                _cancel: &CancelToken,
                _on_delta: &mut dyn FnMut(&str),
            ) -> Result<LlmStepOutput, VoiceError> {
                unreachable!("engine must call stream_chat_with_tool_choice")
            }

            fn stream_chat_with_tool_choice(
                &mut self,
                messages: &[ChatMessage],
                tools: &[ToolDefinition],
                tool_choice: ToolChoice,
                _cancel: &CancelToken,
                on_delta: &mut dyn FnMut(&str),
            ) -> Result<LlmStepOutput, VoiceError> {
                self.recorded_choices.push(tool_choice);
                self.recorded_tool_counts.push(tools.len());
                self.recorded_messages.push(messages.to_vec());
                let idx = self.step;
                self.step += 1;
                if idx == 0 {
                    // Emit interim narration WITHOUT trailing punctuation alongside a tool call!
                    on_delta("Checking your repo status");
                    Ok(LlmStepOutput {
                        content: "Checking your repo status".to_owned(),
                        tool_calls: vec![ToolCall {
                            id: "call_1".to_owned(),
                            name: "orca_status".to_owned(),
                            arguments: "{}".to_owned(),
                        }],
                    })
                } else {
                    on_delta("Everything looks clean.");
                    Ok(LlmStepOutput {
                        content: "Everything looks clean.".to_owned(),
                        tool_calls: Vec::new(),
                    })
                }
            }
        }

        let stt = MockStt::with_fixed("Check repo");
        let llm = RecordingToolChoiceLlm {
            step: 0,
            recorded_choices: Vec::new(),
            recorded_tool_counts: Vec::new(),
            recorded_messages: Vec::new(),
        };
        let tts = MockTts::new(1, 160);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::clone(&calls),
            cancel_after_first: false,
        };
        let mut engine = LocalConversationEngine::new(stt, llm, tts)
            .with_tool_dispatcher(Box::new(dispatcher))
            .with_max_tool_steps(1);

        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::new();
        let outcome = engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |_| {})
            .expect("turn succeeds");

        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                transcript: "Check repo".to_owned(),
                reply: "Everything looks clean.".to_owned(),
            }
        );

        // Step 0 used ToolChoice::Auto; Step 1 synthesis kept tools and used ToolChoice::None!
        assert_eq!(
            engine.llm().recorded_choices,
            vec![ToolChoice::Auto, ToolChoice::None]
        );
        assert_eq!(engine.llm().recorded_tool_counts, vec![1, 1]);
        let synth_last_msg = engine.llm().recorded_messages[1]
            .last()
            .expect("synthesis prompt message");
        assert_eq!(synth_last_msg.role, ChatRole::User);
        assert!(
            synth_last_msg.content.contains("Tool limit reached"),
            "{}",
            synth_last_msg.content
        );

        // Interim narration without trailing punctuation MUST have been flushed to TTS!
        let spoken = engine.tts().spoken();
        assert!(
            spoken
                .iter()
                .any(|s| s.contains("Checking your repo status")),
            "expected interim narration flushed to TTS, got {spoken:?}"
        );
        assert!(
            spoken.iter().any(|s| s.contains("Everything looks clean.")),
            "expected final reply spoken, got {spoken:?}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn empty_or_failed_synthesis_and_empty_normal_reply_speak_fallback_unless_cancelled() {
        use crate::llm::{ChatMessage, LlmBackend, LlmStepOutput, ToolChoice};
        use crate::traits::VoiceError;

        struct ScriptedOutcomeLlm {
            fail_synthesis: bool,
            cancel_before_empty: Option<CancelToken>,
            step: usize,
        }

        impl LlmBackend for ScriptedOutcomeLlm {
            fn stream_chat(
                &mut self,
                _messages: &[ChatMessage],
                _cancel: &CancelToken,
                _on_delta: &mut dyn FnMut(&str),
            ) -> Result<String, VoiceError> {
                Ok(String::new())
            }

            fn stream_chat_with_tool_choice(
                &mut self,
                _messages: &[ChatMessage],
                _tools: &[ToolDefinition],
                tool_choice: ToolChoice,
                _cancel: &CancelToken,
                _on_delta: &mut dyn FnMut(&str),
            ) -> Result<LlmStepOutput, VoiceError> {
                let idx = self.step;
                self.step += 1;
                if idx == 0 && matches!(tool_choice, ToolChoice::Auto) {
                    Ok(LlmStepOutput {
                        content: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call_1".to_owned(),
                            name: "orca_status".to_owned(),
                            arguments: "{}".to_owned(),
                        }],
                    })
                } else {
                    if let Some(tok) = &self.cancel_before_empty {
                        tok.cancel();
                    }
                    if self.fail_synthesis {
                        Err(VoiceError::Llm(
                            "Gemini returned an empty response (finishReason=MAX_TOKENS)"
                                .to_owned(),
                        ))
                    } else {
                        Ok(LlmStepOutput {
                            content: "   ".to_owned(),
                            tool_calls: Vec::new(),
                        })
                    }
                }
            }
        }

        // 1. Empty synthesis after max_tool_steps -> speaks non-empty fallback!
        for fail_synthesis in [false, true] {
            let stt = MockStt::with_fixed("Check everything");
            let llm = ScriptedOutcomeLlm {
                fail_synthesis,
                cancel_before_empty: None,
                step: 0,
            };
            let tts = MockTts::new(1, 160);
            let calls = Arc::new(Mutex::new(Vec::new()));
            let dispatcher = MockToolDispatcher {
                defs: sample_tool_defs(),
                calls,
                cancel_after_first: false,
            };
            let mut engine = LocalConversationEngine::new(stt, llm, tts)
                .with_tool_dispatcher(Box::new(dispatcher))
                .with_max_tool_steps(1);

            let cancel = CancelToken::new();
            let mut sink = MockAudioSink::new();
            let mut events = Vec::new();
            let outcome = engine
                .run_turn(&[0.1; 800], "sys", &cancel, &mut sink, &mut |ev| {
                    events.push(ev);
                })
                .expect("fallback prevents silent turn");

            match outcome {
                TurnOutcome::Completed { reply, .. } => {
                    assert!(!reply.trim().is_empty(), "reply must be non-empty");
                    assert!(reply.contains("tools"), "{reply}");
                }
                other => panic!("expected Completed with fallback, got {other:?}"),
            }
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, TurnEvent::SpeakingStarted)),
                "fallback must speak aloud"
            );
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, TurnEvent::AssistantDelta(d) if !d.trim().is_empty()))
            );
            assert!(
                !engine.tts().spoken().is_empty(),
                "fallback must produce TTS speech"
            );
        }

        // 2. Normal completion with empty reply (no tools) -> speaks non-empty fallback.
        let mut no_tool_engine = LocalConversationEngine::new(
            MockStt::with_fixed("Hello"),
            MockLlm::from_turns(vec![vec![String::new()]]),
            MockTts::new(1, 160),
        );
        let mut sink = MockAudioSink::new();
        let outcome = no_tool_engine
            .run_turn(
                &[0.1; 800],
                "sys",
                &CancelToken::new(),
                &mut sink,
                &mut |_| {},
            )
            .expect("empty normal reply falls back");
        match outcome {
            TurnOutcome::Completed { reply, .. } => {
                assert_ne!(reply.trim(), "");
                assert!(!reply.contains("tools"), "{reply}");
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert!(
            !no_tool_engine.tts().spoken().is_empty(),
            "normal fallback must speak aloud"
        );

        // 3. Barge-in cancellation during failed/empty synthesis -> TurnCancelled, ZERO fallback speech!
        let cancel = CancelToken::new();
        let stt = MockStt::with_fixed("Check cancelled");
        let llm = ScriptedOutcomeLlm {
            fail_synthesis: true,
            cancel_before_empty: Some(cancel.clone()),
            step: 0,
        };
        let tts = MockTts::new(1, 160);
        let dispatcher = MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::new(Mutex::new(Vec::new())),
            cancel_after_first: false,
        };
        let mut cancelled_engine = LocalConversationEngine::new(stt, llm, tts)
            .with_tool_dispatcher(Box::new(dispatcher))
            .with_max_tool_steps(1);
        let mut sink_cancel = MockAudioSink::new();
        let mut cancel_events = Vec::new();
        let outcome_cancel = cancelled_engine
            .run_turn(&[0.1; 800], "sys", &cancel, &mut sink_cancel, &mut |ev| {
                cancel_events.push(ev);
            })
            .expect("cancel returns Ok(Cancelled)");
        assert_eq!(outcome_cancel, TurnOutcome::Cancelled);
        assert!(
            cancelled_engine.tts().spoken().is_empty(),
            "cancelled turn must NEVER speak fallback"
        );
        assert!(
            cancel_events
                .iter()
                .any(|e| matches!(e, TurnEvent::TurnCancelled))
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn max_tool_steps_synthesis_propagates_tts_error_and_producer_panic_without_swallowing() {
        use crate::llm::{ChatMessage, LlmBackend, LlmStepOutput, ToolChoice};
        use crate::traits::VoiceError;
        use crate::tts::TtsEngine;

        struct PanicOnSynthLlm {
            step: usize,
        }
        impl LlmBackend for PanicOnSynthLlm {
            fn stream_chat(
                &mut self,
                _messages: &[ChatMessage],
                _cancel: &CancelToken,
                _on_delta: &mut dyn FnMut(&str),
            ) -> Result<String, VoiceError> {
                unreachable!()
            }
            fn stream_chat_with_tool_choice(
                &mut self,
                _messages: &[ChatMessage],
                _tools: &[ToolDefinition],
                _tool_choice: ToolChoice,
                _cancel: &CancelToken,
                _on_delta: &mut dyn FnMut(&str),
            ) -> Result<LlmStepOutput, VoiceError> {
                let idx = self.step;
                self.step += 1;
                if idx == 0 {
                    Ok(LlmStepOutput {
                        content: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call_1".to_owned(),
                            name: "orca_status".to_owned(),
                            arguments: "{}".to_owned(),
                        }],
                    })
                } else {
                    panic!("simulated synthesis worker panic");
                }
            }
        }
        struct FailingTts;
        impl TtsEngine for FailingTts {
            fn synthesize_16khz(
                &mut self,
                _text: &str,
                _cancel: &CancelToken,
                _on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
            ) -> Result<(), VoiceError> {
                Err(VoiceError::Tts("audio device unavailable".to_owned()))
            }
        }

        // 1. Producer panic during max_tool_steps synthesis must propagate Err(VoiceError::Llm), not TurnCancelled.
        let mut panic_engine = LocalConversationEngine::new(
            MockStt::with_fixed("Check panic"),
            PanicOnSynthLlm { step: 0 },
            MockTts::new(1, 160),
        )
        .with_tool_dispatcher(Box::new(MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::new(Mutex::new(Vec::new())),
            cancel_after_first: false,
        }))
        .with_max_tool_steps(1);
        let mut sink = MockAudioSink::new();
        let panic_err = panic_engine
            .run_turn(
                &[0.1; 800],
                "sys",
                &CancelToken::new(),
                &mut sink,
                &mut |_| {},
            )
            .expect_err("synthesis producer panic must propagate as Err");
        assert!(
            matches!(panic_err, VoiceError::Llm(ref m) if m.contains("panicked")),
            "got {panic_err:?}"
        );

        // 2. TTS error during max_tool_steps synthesis must propagate Err(VoiceError::Tts), not TurnCancelled.
        let llm_ok = MockLlm::from_steps(vec![
            MockLlmStep::tool_calls(
                Vec::<String>::new(),
                vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            ),
            MockLlmStep::text(["Everything looks clean."]),
        ]);
        let mut tts_err_engine = LocalConversationEngine::new(
            MockStt::with_fixed("Check tts error"),
            llm_ok,
            FailingTts,
        )
        .with_tool_dispatcher(Box::new(MockToolDispatcher {
            defs: sample_tool_defs(),
            calls: Arc::new(Mutex::new(Vec::new())),
            cancel_after_first: false,
        }))
        .with_max_tool_steps(1);
        let mut sink2 = MockAudioSink::new();
        let tts_err = tts_err_engine
            .run_turn(
                &[0.1; 800],
                "sys",
                &CancelToken::new(),
                &mut sink2,
                &mut |_| {},
            )
            .expect_err("synthesis TTS error must propagate as Err");
        assert!(matches!(tts_err, VoiceError::Tts(_)), "got {tts_err:?}");
    }
}
