//! CI-safe mock STT, conversation engine, and TTS.
//!
//! None of these mocks open an audio device, spawn a subprocess, or make a
//! network call.

use std::collections::VecDeque;
use std::convert::Infallible;

use crate::{ConversationEngine, SpeechToText, TextToSpeech, TranscriptEvent};

/// Speech-to-text stand-in that accepts injected transcript events.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MockStt {
    pending: VecDeque<TranscriptEvent>,
}

impl MockStt {
    /// Queue a partial transcript for later [`MockStt::pop`] or drain.
    pub fn inject_partial(&mut self, text: impl Into<String>) {
        self.pending
            .push_back(TranscriptEvent::Partial { text: text.into() });
    }

    /// Queue a final transcript for later [`MockStt::pop`] or drain.
    pub fn inject_final(&mut self, text: impl Into<String>) {
        self.pending
            .push_back(TranscriptEvent::Final { text: text.into() });
    }

    /// Take the next queued event, if any.
    pub fn pop(&mut self) -> Option<TranscriptEvent> {
        self.pending.pop_front()
    }

    /// Drain every queued event in order.
    pub fn drain(&mut self) -> Vec<TranscriptEvent> {
        self.pending.drain(..).collect()
    }

    /// Whether any injected event is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

impl SpeechToText for MockStt {
    type Error = Infallible;

    fn push_samples(&mut self, _samples: &[i16]) -> Result<Option<TranscriptEvent>, Self::Error> {
        Ok(None)
    }
}

/// Text-to-speech stand-in that records spoken strings.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MockTts {
    spoken: Vec<String>,
}

impl MockTts {
    /// Strings passed to [`TextToSpeech::speak`], in order.
    #[must_use]
    pub fn spoken(&self) -> &[String] {
        &self.spoken
    }

    /// Clear the recorded utterances.
    pub fn clear(&mut self) {
        self.spoken.clear();
    }
}

impl TextToSpeech for MockTts {
    type Error = Infallible;

    fn speak(&mut self, text: &str) -> Result<(), Self::Error> {
        self.spoken.push(text.to_owned());
        Ok(())
    }
}

/// Conversation engine stand-in that returns a fixed reply and records turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockConversationEngine {
    reply: String,
    turns: Vec<(String, String)>,
}

impl Default for MockConversationEngine {
    fn default() -> Self {
        Self::new("ok")
    }
}

impl MockConversationEngine {
    /// Create a mock engine that answers every utterance with `reply`.
    #[must_use]
    pub fn new(reply: impl Into<String>) -> Self {
        Self {
            reply: reply.into(),
            turns: Vec::new(),
        }
    }

    /// Recorded `(system_prompt, user_text)` pairs since the last reset.
    #[must_use]
    pub fn turns(&self) -> &[(String, String)] {
        &self.turns
    }
}

impl ConversationEngine for MockConversationEngine {
    type Error = Infallible;

    fn respond(&mut self, system_prompt: &str, user_text: &str) -> Result<String, Self::Error> {
        self.turns
            .push((system_prompt.to_owned(), user_text.to_owned()));
        Ok(self.reply.clone())
    }

    fn reset(&mut self) {
        self.turns.clear();
    }
}
