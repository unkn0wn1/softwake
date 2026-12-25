//! Modular [`LocalConversationEngine`] wiring `SttEngine -> LlmBackend ->
//! SentenceChunker -> TtsEngine -> AudioSink`, plus CI-safe [`MockConversationEngine`].

use crate::llm::{ChatMessage, LlmBackend};
use crate::sentence::{SentenceChunker, SentenceChunkerConfig};
use crate::stt::SttEngine;
use crate::traits::{
    AudioSink, CancelToken, ConversationEngine, TurnEvent, TurnOutcome, VoiceError,
};
use crate::tts::TtsEngine;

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
#[derive(Debug)]
pub struct LocalConversationEngine<S, L, T> {
    stt: S,
    llm: L,
    tts: T,
    history: Vec<ChatMessage>,
    config: ConversationEngineConfig,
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
        }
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

        // Stage 2 + 3: Streaming LLM -> SentenceChunker -> Streaming TTS -> AudioSink.
        let messages = self.build_messages(system_prompt, &transcript);
        let generation = audio_out.current_generation();
        let mut chunker = SentenceChunker::new(self.config.chunker);
        let mut speaking_started = false;
        let mut aborted_cancelled = false;
        let mut pipeline_error: Option<VoiceError> = None;

        let tts = &mut self.tts;
        let llm_result = self.llm.stream_chat(&messages, cancel, &mut |delta| {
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
                        if !speaking_started {
                            speaking_started = true;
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
        });

        if let Some(err) = pipeline_error {
            return Err(err);
        }

        let full_reply = match llm_result {
            Ok(reply) => reply,
            Err(VoiceError::Cancelled) => {
                on_event(TurnEvent::TurnCancelled);
                return Ok(TurnOutcome::Cancelled);
            }
            Err(err) => return Err(err),
        };

        if aborted_cancelled
            || cancel.is_cancelled()
            || audio_out.current_generation() != generation
        {
            on_event(TurnEvent::TurnCancelled);
            return Ok(TurnOutcome::Cancelled);
        }

        // Flush any trailing non-terminated text from the sentence chunker into TTS.
        if let Some(remainder) = chunker.flush_remainder() {
            let synth = self
                .tts
                .synthesize_16khz(&remainder, cancel, &mut |pcm_chunk| {
                    cancel.check()?;
                    if audio_out.current_generation() != generation {
                        return Err(VoiceError::Cancelled);
                    }
                    if !pcm_chunk.is_empty() {
                        if !speaking_started {
                            speaking_started = true;
                            on_event(TurnEvent::SpeakingStarted);
                        }
                        audio_out.push_pcm_16khz(pcm_chunk, generation)?;
                    }
                    Ok(())
                });
            match synth {
                Ok(()) => {}
                Err(VoiceError::Cancelled) => {
                    on_event(TurnEvent::TurnCancelled);
                    return Ok(TurnOutcome::Cancelled);
                }
                Err(err) => return Err(err),
            }
        }

        if cancel.is_cancelled() || audio_out.current_generation() != generation {
            on_event(TurnEvent::TurnCancelled);
            return Ok(TurnOutcome::Cancelled);
        }

        self.record_turn(transcript.clone(), full_reply.clone());
        on_event(TurnEvent::TurnCompleted {
            full_reply: full_reply.clone(),
        });
        Ok(TurnOutcome::Completed {
            transcript,
            reply: full_reply,
        })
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
    use super::{ConversationEngineConfig, LocalConversationEngine, MockConversationEngine};
    use crate::llm::{ChatRole, MockLlm};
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
}
