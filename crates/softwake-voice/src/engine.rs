//! Modular [`LocalConversationEngine`] wiring `SttEngine -> LlmBackend ->
//! SentenceChunker -> TtsEngine -> AudioSink`, plus CI-safe [`MockConversationEngine`].

use std::fmt;

use crate::llm::{ChatMessage, LlmBackend, LlmStepOutput, ToolDefinition};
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

/// Configuration for [`LocalConversationEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationEngineConfig {
    /// Maximum rolling user/assistant turn pairs retained in memory (default `12`).
    pub max_history_turns: usize,
    /// Streaming sentence chunking thresholds for TTS dispatch.
    pub chunker: SentenceChunkerConfig,
}

impl Default for ConversationEngineConfig {
    fn default() -> Self {
        Self {
            max_history_turns: 12,
            chunker: SentenceChunkerConfig::default(),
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

    fn record_turn(&mut self, user_transcript: String, assistant_reply: String) {
        if self.config.max_history_turns == 0 {
            self.history.clear();
            return;
        }
        self.history.push(ChatMessage::user(user_transcript));
        self.history.push(ChatMessage::assistant(assistant_reply));

        let max_messages = self.config.max_history_turns.saturating_mul(2);
        if self.history.len() > max_messages {
            let excess = self.history.len() - max_messages;
            self.history.drain(..excess);
        }
    }
}

enum StepRunOutcome {
    Completed {
        output: LlmStepOutput,
        chunker: SentenceChunker,
    },
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
fn run_streaming_step<L: LlmBackend, T: TtsEngine>(
    llm: &mut L,
    tts: &mut T,
    chunker_cfg: SentenceChunkerConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    use_tools_api: bool,
    generation: u64,
    speaking_started: &mut bool,
    cancel: &CancelToken,
    audio_out: &mut dyn AudioSink,
    on_event: &mut dyn FnMut(TurnEvent),
) -> Result<StepRunOutcome, VoiceError> {
    if cancel.is_cancelled() || audio_out.current_generation() != generation {
        return Ok(StepRunOutcome::Cancelled);
    }

    let mut chunker = SentenceChunker::new(chunker_cfg);
    let mut aborted_cancelled = false;
    let mut pipeline_error: Option<VoiceError> = None;

    let mut handle_delta = |delta: &str| {
        if aborted_cancelled || pipeline_error.is_some() {
            return;
        }
        if cancel.is_cancelled() || audio_out.current_generation() != generation {
            aborted_cancelled = true;
            cancel.cancel();
            return;
        }

        on_event(TurnEvent::AssistantDelta(delta.to_owned()));

        for sentence in chunker.push_delta(delta) {
            if cancel.is_cancelled() || audio_out.current_generation() != generation {
                aborted_cancelled = true;
                cancel.cancel();
                break;
            }

            let synth = tts.synthesize_16khz(&sentence, cancel, &mut |pcm_chunk| {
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
                }
                Ok(())
            });

            match synth {
                Ok(()) => {}
                Err(VoiceError::Cancelled) => {
                    aborted_cancelled = true;
                    cancel.cancel();
                    break;
                }
                Err(err) => {
                    pipeline_error = Some(err);
                    cancel.cancel();
                    break;
                }
            }
        }
    };

    let llm_result = if use_tools_api {
        llm.stream_chat_with_tools(messages, tools, cancel, &mut handle_delta)
    } else {
        llm.stream_chat(messages, cancel, &mut handle_delta)
            .map(|content| LlmStepOutput {
                content,
                tool_calls: Vec::new(),
            })
    };

    if let Some(err) = pipeline_error {
        return Err(err);
    }

    let output = match llm_result {
        Ok(out) => out,
        Err(VoiceError::Cancelled) => return Ok(StepRunOutcome::Cancelled),
        Err(err) => return Err(err),
    };

    if aborted_cancelled || cancel.is_cancelled() || audio_out.current_generation() != generation {
        return Ok(StepRunOutcome::Cancelled);
    }

    Ok(StepRunOutcome::Completed { output, chunker })
}

#[allow(clippy::too_many_arguments)]
fn flush_chunker_to_tts<T: TtsEngine>(
    tts: &mut T,
    chunker: &mut SentenceChunker,
    generation: u64,
    speaking_started: &mut bool,
    cancel: &CancelToken,
    audio_out: &mut dyn AudioSink,
    on_event: &mut dyn FnMut(TurnEvent),
) -> Result<bool, VoiceError> {
    if let Some(remainder) = chunker.flush_remainder() {
        let synth = tts.synthesize_16khz(&remainder, cancel, &mut |pcm_chunk| {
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
            }
            Ok(())
        });
        match synth {
            Ok(()) => {}
            Err(VoiceError::Cancelled) => return Ok(false),
            Err(err) => return Err(err),
        }
    }

    Ok(!(cancel.is_cancelled() || audio_out.current_generation() != generation))
}

#[allow(clippy::too_many_lines)]
impl<S, L, T> ConversationEngine for LocalConversationEngine<S, L, T>
where
    S: SttEngine,
    L: LlmBackend,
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

        // Stage 2 + 3: Streaming LLM (with optional multi-step tool loop) -> SentenceChunker -> TTS -> AudioSink.
        let mut working_messages = self.build_messages(system_prompt, &transcript);
        let generation = audio_out.current_generation();
        let mut speaking_started = false;
        let tool_defs: Vec<ToolDefinition> = self
            .tool_dispatcher
            .as_ref()
            .map(|d| d.tool_definitions())
            .unwrap_or_default();

        // Fast path: identical single-pass stream_chat when no tools are configured.
        if self.tool_dispatcher.is_none() || tool_defs.is_empty() {
            let StepRunOutcome::Completed {
                output,
                mut chunker,
            } = run_streaming_step(
                &mut self.llm,
                &mut self.tts,
                self.config.chunker,
                &working_messages,
                &[],
                false,
                generation,
                &mut speaking_started,
                cancel,
                audio_out,
                on_event,
            )?
            else {
                on_event(TurnEvent::TurnCancelled);
                return Ok(TurnOutcome::Cancelled);
            };

            if !flush_chunker_to_tts(
                &mut self.tts,
                &mut chunker,
                generation,
                &mut speaking_started,
                cancel,
                audio_out,
                on_event,
            )? {
                on_event(TurnEvent::TurnCancelled);
                return Ok(TurnOutcome::Cancelled);
            }

            let full_reply = output.content;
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
            let StepRunOutcome::Completed {
                output,
                mut chunker,
            } = run_streaming_step(
                &mut self.llm,
                &mut self.tts,
                self.config.chunker,
                &working_messages,
                &tool_defs,
                true,
                generation,
                &mut speaking_started,
                cancel,
                audio_out,
                on_event,
            )?
            else {
                on_event(TurnEvent::TurnCancelled);
                return Ok(TurnOutcome::Cancelled);
            };

            if output.tool_calls.is_empty() {
                if !flush_chunker_to_tts(
                    &mut self.tts,
                    &mut chunker,
                    generation,
                    &mut speaking_started,
                    cancel,
                    audio_out,
                    on_event,
                )? {
                    on_event(TurnEvent::TurnCancelled);
                    return Ok(TurnOutcome::Cancelled);
                }

                let full_reply = output.content;
                self.record_turn(transcript.clone(), full_reply.clone());
                on_event(TurnEvent::TurnCompleted {
                    full_reply: full_reply.clone(),
                });
                return Ok(TurnOutcome::Completed {
                    transcript,
                    reply: full_reply,
                });
            }

            working_messages.push(ChatMessage::assistant_tool_calls(
                output.content,
                &output.tool_calls,
            ));

            for call in output.tool_calls {
                if cancel.is_cancelled() || audio_out.current_generation() != generation {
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
                    on_event(TurnEvent::TurnCancelled);
                    return Ok(TurnOutcome::Cancelled);
                }

                on_event(TurnEvent::ToolCallFinished {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    ok: tool_output.ok,
                    summary: tool_output.summary.clone(),
                });

                working_messages.push(ChatMessage::tool_result(
                    call.id,
                    call.name,
                    tool_output.content,
                ));
            }

            if step + 1 == max_steps {
                let StepRunOutcome::Completed {
                    output: synth_output,
                    mut chunker,
                } = run_streaming_step(
                    &mut self.llm,
                    &mut self.tts,
                    self.config.chunker,
                    &working_messages,
                    &[],
                    true,
                    generation,
                    &mut speaking_started,
                    cancel,
                    audio_out,
                    on_event,
                )?
                else {
                    on_event(TurnEvent::TurnCancelled);
                    return Ok(TurnOutcome::Cancelled);
                };

                if !flush_chunker_to_tts(
                    &mut self.tts,
                    &mut chunker,
                    generation,
                    &mut speaking_started,
                    cancel,
                    audio_out,
                    on_event,
                )? {
                    on_event(TurnEvent::TurnCancelled);
                    return Ok(TurnOutcome::Cancelled);
                }

                let full_reply = synth_output.content;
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
}
