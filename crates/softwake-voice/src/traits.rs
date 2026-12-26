//! Core traits, cancellation primitives, audio sink boundary, and error types
//! for the Phase-1 local awake conversation engine.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use thiserror::Error;

/// Canonical audio sample rate (16 kHz mono) shared across Phase-1 voice modules.
pub const VOICE_SAMPLE_RATE_HZ: u32 = 16_000;

/// Unified error type returned by awake voice pipeline components.
#[derive(Debug, Error)]
pub enum VoiceError {
    /// Active turn was cancelled via [`CancelToken`] or barge-in generation bump.
    #[error("voice turn cancelled")]
    Cancelled,
    /// Caller supplied invalid configuration or input parameters.
    #[error("invalid voice input: {0}")]
    InvalidInput(String),
    /// Required local model weight or asset is missing on disk.
    #[error("missing local model at {}: {detail}", path.display())]
    ModelMissing {
        /// Expected file or directory path.
        path: PathBuf,
        /// Human-readable description of the missing asset.
        detail: String,
    },
    /// End-of-turn detector failed.
    #[error("turn detection error: {0}")]
    TurnDetection(String),
    /// Speech-to-text backend failed.
    #[error("stt error: {0}")]
    Stt(String),
    /// Local LLM inference or streaming failed.
    #[error("llm error: {0}")]
    Llm(String),
    /// Managed `llama-server` lifecycle failure.
    #[error("llama-server error: {0}")]
    Server(String),
    /// Text-to-speech synthesis failed.
    #[error("tts error: {0}")]
    Tts(String),
    /// Audio playback sink rejected PCM samples.
    #[error("audio sink error: {0}")]
    AudioSink(String),
    /// Authentication or credential resolution failure (e.g. xAI OAuth).
    #[error("auth error: {0}")]
    Auth(String),
    /// Realtime Speech-to-Speech (S2S) protocol or transport failure.
    #[error("s2s error: {0}")]
    S2s(String),
    /// Underlying filesystem or process I/O error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization or deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Lightweight, thread-safe cancellation flag for instant barge-in and sleep teardown.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// Create a new non-cancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Signal cancellation to every clone sharing this token.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Reset the cancellation flag back to false.
    pub fn reset(&self) {
        self.cancelled.store(false, Ordering::Release);
    }

    /// Whether cancellation has been signaled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Return `Err(VoiceError::Cancelled)` if this token has been cancelled.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::Cancelled`] when [`Self::is_cancelled`] is `true`.
    pub fn check(&self) -> Result<(), VoiceError> {
        if self.is_cancelled() {
            Err(VoiceError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Playback sink decoupling `softwake-voice` from `softwake-audio`.
///
/// PR 5 implements this over `softwake_audio::AudioPlayback` in `softwake-daemon`.
/// Each barge-in increments the monotonic generation counter so stale in-flight
/// PCM chunks from an interrupted turn are dropped immediately.
pub trait AudioSink {
    /// Enqueue mono 16 kHz `f32` PCM samples tagged with `generation`.
    ///
    /// Implementations should silently drop (or reject) chunks whose
    /// `generation` no longer matches [`Self::current_generation`].
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::AudioSink`] on unrecoverable playback queue failure.
    fn push_pcm_16khz(&mut self, samples: &[f32], generation: u64) -> Result<(), VoiceError>;

    /// Current active playback generation counter.
    fn current_generation(&self) -> u64;

    /// Immediately flush queued audio for barge-in and return the new generation.
    fn flush_barge_in(&mut self) -> u64;
}

/// CI-safe in-memory [`AudioSink`] recording accepted PCM chunks and barge-in flushes.
#[derive(Debug, Default, Clone)]
pub struct MockAudioSink {
    generation: u64,
    accepted_chunks: Vec<Vec<f32>>,
    dropped_stale_chunks: usize,
    barge_in_flushes: usize,
}

impl MockAudioSink {
    /// Create an empty mock sink starting at generation `0`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// All PCM chunks accepted at the current generation, in push order.
    #[must_use]
    pub fn accepted_chunks(&self) -> &[Vec<f32>] {
        &self.accepted_chunks
    }

    /// Total number of accepted 16 kHz PCM samples across all chunks.
    #[must_use]
    pub fn total_samples(&self) -> usize {
        self.accepted_chunks.iter().map(Vec::len).sum()
    }

    /// Number of stale chunks dropped because their generation was outdated.
    #[must_use]
    pub const fn dropped_stale_chunks(&self) -> usize {
        self.dropped_stale_chunks
    }

    /// Number of times [`AudioSink::flush_barge_in`] was invoked.
    #[must_use]
    pub const fn barge_in_flushes(&self) -> usize {
        self.barge_in_flushes
    }

    /// Clear recorded chunks without altering the generation counter.
    pub fn clear_recorded(&mut self) {
        self.accepted_chunks.clear();
    }
}

impl AudioSink for MockAudioSink {
    fn push_pcm_16khz(&mut self, samples: &[f32], generation: u64) -> Result<(), VoiceError> {
        if generation != self.generation {
            self.dropped_stale_chunks += 1;
            return Ok(());
        }
        if !samples.is_empty() {
            self.accepted_chunks.push(samples.to_vec());
        }
        Ok(())
    }

    fn current_generation(&self) -> u64 {
        self.generation
    }

    fn flush_barge_in(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.barge_in_flushes += 1;
        self.accepted_chunks.clear();
        self.generation
    }
}

/// Events emitted incrementally during an awake conversation turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEvent {
    /// Finalized user speech transcript from STT.
    Transcript(String),
    /// Streamed assistant text delta from the LLM.
    AssistantDelta(String),
    /// Model requested a tool invocation during the turn.
    ToolCallStarted {
        /// Provider-assigned tool call identifier.
        call_id: String,
        /// Registered tool name.
        name: String,
    },
    /// A tool invocation finished and returned output to the model.
    ToolCallFinished {
        /// Provider-assigned tool call identifier.
        call_id: String,
        /// Registered tool name.
        name: String,
        /// Whether the tool completed its intended action cleanly.
        ok: bool,
        /// Concise human-readable summary of the result.
        summary: String,
    },
    /// First synthesized PCM chunk was dispatched to [`AudioSink`].
    SpeakingStarted,
    /// Turn completed cleanly with the full assistant reply.
    TurnCompleted {
        /// Complete assistant text reply.
        full_reply: String,
    },
    /// Turn was aborted mid-flight via cancellation or barge-in.
    TurnCancelled,
}

/// Dispatches local LLM tool calls to the guarded `softwake-tools` engine.
pub trait ToolTurnDispatcher: Send {
    /// Tool definitions advertised to the local LLM for the active turn.
    fn tool_definitions(&self) -> Vec<crate::llm::ToolDefinition>;

    /// Execute one requested tool call synchronously, returning structured output.
    fn execute_tool(
        &self,
        call_id: &str,
        name: &str,
        arguments: &str,
        cancel: &CancelToken,
    ) -> softwake_tools::ToolOutput;
}

/// Terminal outcome returned by [`ConversationEngine::run_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    /// Turn ran through STT, LLM, and TTS to completion.
    Completed {
        /// Finalized user transcript.
        transcript: String,
        /// Full assistant reply.
        reply: String,
    },
    /// Audio produced no speech transcript; LLM and TTS were skipped.
    EmptyTranscript,
    /// Turn was cancelled before completion.
    Cancelled,
}

/// High-level awake conversation engine boundary (`STT -> LLM -> TTS -> AudioSink`).
///
/// Must only be driven while `softwake-state` is in `VoiceState::Awake`.
pub trait ConversationEngine {
    /// Execute one awake conversation turn on `pcm_16khz` under `system_prompt`.
    ///
    /// Emits incremental [`TurnEvent`] notifications via `on_event` and streams
    /// 16 kHz mono PCM into `audio_out`. Checks `cancel` across STT, LLM, and
    /// TTS boundaries so barge-in or `Sleep` aborts immediately.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError`] on backend failure. Cancellation returns
    /// `Ok(TurnOutcome::Cancelled)` after emitting [`TurnEvent::TurnCancelled`].
    fn run_turn(
        &mut self,
        pcm_16khz: &[f32],
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError>;

    /// Clear rolling conversation history (e.g. on `Sleep` or new session).
    fn reset_history(&mut self);

    /// Synchronous teardown called on `Sleep` / `ReleaseActingResources`.
    ///
    /// Clears state and stops any managed local server (e.g. `llama-server`)
    /// when configured for zero idle VRAM/RAM.
    fn shutdown(&mut self);

    /// Backwards-compatible alias for [`Self::reset_history`].
    fn reset(&mut self) {
        self.reset_history();
    }
}

#[cfg(test)]
mod tests {
    use super::{AudioSink, CancelToken, MockAudioSink, VoiceError};

    #[test]
    fn cancel_token_shares_state_across_clones() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        assert!(clone.check().is_ok());

        token.cancel();
        assert!(clone.is_cancelled());
        assert!(matches!(clone.check(), Err(VoiceError::Cancelled)));

        clone.reset();
        assert!(!token.is_cancelled());
    }

    #[test]
    fn mock_audio_sink_drops_stale_generations_after_barge_in() {
        let mut sink = MockAudioSink::new();
        let gen0 = sink.current_generation();
        sink.push_pcm_16khz(&[0.25, -0.25], gen0).expect("push");
        assert_eq!(sink.total_samples(), 2);

        let gen1 = sink.flush_barge_in();
        assert_eq!(gen1, gen0 + 1);
        assert_eq!(sink.total_samples(), 0);
        assert_eq!(sink.barge_in_flushes(), 1);

        // Stale chunk from gen0 must be dropped cleanly.
        sink.push_pcm_16khz(&[0.5, 0.5], gen0).expect("drop stale");
        assert_eq!(sink.total_samples(), 0);
        assert_eq!(sink.dropped_stale_chunks(), 1);

        // Current generation chunk is accepted.
        sink.push_pcm_16khz(&[0.1, 0.2, 0.3], gen1)
            .expect("push gen1");
        assert_eq!(sink.total_samples(), 3);
    }
}
