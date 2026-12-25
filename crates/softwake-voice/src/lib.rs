//! Awake voice conversation boundary (STT, LLM, TTS).
//!
//! Softwake listens for wake phrases while asleep through `softwake-wake`.
//! Once awake, [`SpeechToText`], [`ConversationEngine`], and [`TextToSpeech`]
//! form the Phase-1 local conversation pipeline (ADR-0054).
//!
//! PR 1 provides the clean trait boundaries, PCM/WAV helpers, model directory
//! paths, and CI-safe mocks ([`MockStt`], [`MockConversationEngine`],
//! [`MockTts`]). Local Smart Turn, Moonshine/Parakeet STT, managed `llama.cpp`
//! Vulkan LLM, and Kokoro-82M streaming TTS plug into these boundaries in PR 4.

mod mock;
mod pcm_wav;
mod xdg;

pub use mock::{MockConversationEngine, MockStt, MockTts};
pub use pcm_wav::{TALK_MAX_SAMPLES, TALK_MIN_SAMPLES, TalkBuffer, wav_from_pcm16};
pub use xdg::{asr_model_dir, llm_model_dir, tts_model_dir};

use std::fmt;

/// One streaming transcript update from STT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEvent {
    /// Incremental text. May be replaced by a later partial or a final.
    Partial {
        /// Transcript text so far.
        text: String,
    },
    /// Utterance is complete.
    Final {
        /// Final transcript text.
        text: String,
    },
}

impl TranscriptEvent {
    /// Stable log spelling for the kind.
    #[must_use]
    pub const fn kind_as_str(&self) -> &'static str {
        match self {
            Self::Partial { .. } => "partial",
            Self::Final { .. } => "final",
        }
    }

    /// Transcript text carried by this event.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Partial { text } | Self::Final { text } => text,
        }
    }
}

impl fmt::Display for TranscriptEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: \"{}\"", self.kind_as_str(), self.text())
    }
}

/// Streaming speech-to-text while the daemon is awake.
///
/// Sleep and hibernate must not feed an acting STT channel.
pub trait SpeechToText {
    /// Backend failure while decoding or configuring the engine.
    type Error: std::error::Error;

    /// Feed one window of interleaved 16-bit mono PCM (16 kHz).
    ///
    /// Returns the next transcript event when the engine has one, or `Ok(None)`
    /// when the window produced nothing yet.
    ///
    /// # Errors
    ///
    /// Returns the backend error when the engine cannot accept samples.
    fn push_samples(&mut self, samples: &[i16]) -> Result<Option<TranscriptEvent>, Self::Error>;
}

/// Text-to-speech while the daemon is awake.
///
/// The default mock records strings instead of opening an audio device.
/// Subprocess playback (`ffplay`/`mpv`) is intentionally absent; in-process
/// PCM streaming lands with `softwake-audio` (PR 2) and Kokoro-82M (PR 4).
pub trait TextToSpeech {
    /// Backend failure while synthesizing audio.
    type Error: std::error::Error;

    /// Speak one utterance, or record it in a mock sink.
    ///
    /// # Errors
    ///
    /// Returns the backend error when synthesis fails.
    fn speak(&mut self, text: &str) -> Result<(), Self::Error>;
}

/// Local awake conversation engine boundary (PR 4 plugs in `llama.cpp`).
///
/// Receives the validated system prompt rendered by `softwake-soul` and one
/// user utterance, and returns the assistant reply text. Must only be invoked
/// while the daemon is in `VoiceState::Awake`.
pub trait ConversationEngine {
    /// Backend failure while generating a reply.
    type Error: std::error::Error;

    /// Generate a reply for `user_text` under `system_prompt`.
    ///
    /// # Errors
    ///
    /// Returns the backend error when inference fails.
    fn respond(&mut self, system_prompt: &str, user_text: &str) -> Result<String, Self::Error>;

    /// Clear conversation turn history when returning to sleep.
    fn reset(&mut self);
}

#[cfg(test)]
mod tests {
    use super::{
        ConversationEngine, MockConversationEngine, MockStt, MockTts, SpeechToText, TextToSpeech,
        TranscriptEvent, asr_model_dir, llm_model_dir, tts_model_dir,
    };

    #[test]
    fn transcript_event_display_is_stable() {
        let partial = TranscriptEvent::Partial {
            text: "hello".to_owned(),
        };
        let final_event = TranscriptEvent::Final {
            text: "hello world".to_owned(),
        };
        assert_eq!(partial.kind_as_str(), "partial");
        assert_eq!(final_event.kind_as_str(), "final");
        assert_eq!(partial.to_string(), "partial: \"hello\"");
        assert_eq!(final_event.to_string(), "final: \"hello world\"");
    }

    #[test]
    fn mock_stt_injects_partial_then_final() {
        let mut stt = MockStt::default();
        assert!(stt.push_samples(&[0; 160]).unwrap().is_none());
        stt.inject_partial("hel");
        stt.inject_final("hello");
        assert_eq!(
            stt.pop(),
            Some(TranscriptEvent::Partial {
                text: "hel".to_owned()
            })
        );
        assert_eq!(
            stt.pop(),
            Some(TranscriptEvent::Final {
                text: "hello".to_owned()
            })
        );
        assert_eq!(stt.pop(), None);
    }

    #[test]
    fn mock_tts_records_spoken_strings() {
        let mut tts = MockTts::default();
        tts.speak("hi").unwrap();
        tts.speak("there").unwrap();
        assert_eq!(tts.spoken(), &["hi".to_owned(), "there".to_owned()]);
    }

    #[test]
    fn mock_conversation_engine_replies_and_resets() {
        let mut engine = MockConversationEngine::new("acknowledged");
        let reply = engine.respond("system", "ping").unwrap();
        assert_eq!(reply, "acknowledged");
        assert_eq!(engine.turns().len(), 1);
        engine.reset();
        assert_eq!(engine.turns(), []);
    }

    #[test]
    fn xdg_model_dirs_end_with_asr_llm_and_tts() {
        let asr = asr_model_dir();
        let llm = llm_model_dir();
        let tts = tts_model_dir();
        assert!(asr.ends_with("softwake/asr") || asr.ends_with("softwake\\asr"));
        assert!(llm.ends_with("softwake/llm") || llm.ends_with("softwake\\llm"));
        assert!(tts.ends_with("softwake/tts") || tts.ends_with("softwake\\tts"));
    }
}
