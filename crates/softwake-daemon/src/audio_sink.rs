//! Lock-free playback bridge (`PlaybackAudioSink`), audio-thread control channel,
//! and shared active-turn cancellation slot.

use std::fmt;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, PoisonError};

use softwake_audio::{AudioPlayback, Earcon, PlaybackControl};
use softwake_ipc::TurnPhase;
use softwake_state::VoiceState;
use softwake_voice::{AudioSink, CancelToken, VoiceError};
use softwake_wake::{VadEngine, WakeDetector};

use crate::audio_loop::BargeInConfig;

/// How `audio_loop` routes AEC-cleaned 16 kHz microphone frames while `Awake`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AwakeAudioMode {
    /// Buffer speech locally and finalize utterances via `TurnDetector` (local backend).
    #[default]
    Utterance,
    /// Batch AEC-cleaned 16 kHz `i16` frames and `try_send` continuously to the S2S bridge.
    ContinuousStream,
}

/// Bounded control messages sent into the real-time audio/DSP thread.
pub enum AudioControl {
    /// Start full-duplex audio capture/playback streams.
    StartCapture {
        /// Optional synchronous completion acknowledgement.
        ack: Option<SyncSender<Result<(), String>>>,
    },
    /// Stop audio capture/playback streams (used on `Hibernate`).
    StopCapture {
        /// Optional synchronous completion acknowledgement.
        ack: Option<SyncSender<()>>,
    },
    /// Mirror the supervisor's committed [`VoiceState`] onto the audio loop.
    SetVoiceState(VoiceState),
    /// Mirror the supervisor's active [`TurnPhase`] onto the audio loop.
    SetTurnPhase(TurnPhase),
    /// Allow short spoken utterances (e.g. "confirm"/"cancel") during `TurnPhase::Thinking`
    /// while a Tier 2 tool confirmation is pending.
    SetAwaitingConfirmation(bool),
    /// Enable or disable Thinking-phase barge-in while `Awake` (default `false`;
    /// enabled only when `VoiceBackend::Cascaded && cascaded.allow_thinking_barge_in`).
    SetThinkingBargeIn(bool),
    /// Switch between local utterance buffering and continuous S2S mic streaming.
    SetAwakeAudioMode(AwakeAudioMode),
    /// Attach or detach the bounded S2S outbound PCM16 mic stream sender.
    SetStreamSender(Option<SyncSender<Vec<i16>>>),
    /// Update operator microphone mute state.
    SetMicMuted(bool),
    /// Update playback barge-in config and optionally swap the dedicated barge-in VAD.
    ///
    /// `barge_in_vad`: `None` preserves the current dedicated barge-in VAD;
    /// `Some(vad)` replaces it (`Some(None)` clears it).
    UpdateBargeIn {
        /// New runtime barge-in configuration.
        config: BargeInConfig,
        /// Optional replacement dedicated barge-in VAD built off the audio thread.
        barge_in_vad: Option<Option<Box<dyn VadEngine + Send>>>,
    },
    /// Swap the `SleepGate`'s active [`WakeDetector`] with a pre-built replacement.
    ReplaceWakeDetector {
        /// Ready-to-run replacement detector built off the audio thread.
        detector: Box<dyn WakeDetector + Send>,
    },
    /// Enqueue synthesized 16 kHz mono `f32` TTS PCM tagged with `generation`.
    EnqueuePcm16k {
        /// 16 kHz mono `f32` PCM samples.
        samples: Vec<f32>,
        /// Playback generation counter; stale chunks are dropped cleanly.
        generation: u64,
    },
    /// Synthesize and enqueue a bundled local [`Earcon`] chime.
    PlayEarcon {
        /// Chime to synthesize and play locally.
        earcon: Earcon,
    },
    /// Immediately flush active playback and bump generation.
    Flush {
        /// Optional reply returning the new generation counter.
        ack: Option<SyncSender<u64>>,
    },
    /// FIFO barrier sent after `TurnCompleted`: notifies Supervisor if playback is already drained.
    CheckPlaybackDrained,
    /// Stop the audio thread cleanly on daemon shutdown.
    Shutdown,
}

impl fmt::Debug for AudioControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartCapture { ack } => formatter
                .debug_struct("StartCapture")
                .field("has_ack", &ack.is_some())
                .finish(),
            Self::StopCapture { ack } => formatter
                .debug_struct("StopCapture")
                .field("has_ack", &ack.is_some())
                .finish(),
            Self::SetVoiceState(state) => {
                formatter.debug_tuple("SetVoiceState").field(state).finish()
            }
            Self::SetTurnPhase(phase) => {
                formatter.debug_tuple("SetTurnPhase").field(phase).finish()
            }
            Self::SetAwaitingConfirmation(awaiting) => formatter
                .debug_tuple("SetAwaitingConfirmation")
                .field(awaiting)
                .finish(),
            Self::SetThinkingBargeIn(enabled) => formatter
                .debug_tuple("SetThinkingBargeIn")
                .field(enabled)
                .finish(),
            Self::SetAwakeAudioMode(mode) => formatter
                .debug_tuple("SetAwakeAudioMode")
                .field(mode)
                .finish(),
            Self::SetStreamSender(tx) => formatter
                .debug_tuple("SetStreamSender")
                .field(&tx.is_some())
                .finish(),
            Self::SetMicMuted(muted) => formatter.debug_tuple("SetMicMuted").field(muted).finish(),
            Self::UpdateBargeIn {
                config,
                barge_in_vad,
            } => formatter
                .debug_struct("UpdateBargeIn")
                .field("config", config)
                .field(
                    "barge_in_vad",
                    &barge_in_vad
                        .as_ref()
                        .map(|inner| if inner.is_some() { "Some(vad)" } else { "None" }),
                )
                .finish(),
            Self::ReplaceWakeDetector { .. } => formatter
                .debug_struct("ReplaceWakeDetector")
                .finish_non_exhaustive(),
            Self::EnqueuePcm16k {
                samples,
                generation,
            } => formatter
                .debug_struct("EnqueuePcm16k")
                .field("samples_len", &samples.len())
                .field("generation", generation)
                .finish(),
            Self::PlayEarcon { earcon } => formatter
                .debug_struct("PlayEarcon")
                .field("earcon", earcon)
                .finish(),
            Self::Flush { ack } => formatter
                .debug_struct("Flush")
                .field("has_ack", &ack.is_some())
                .finish(),
            Self::CheckPlaybackDrained => formatter.write_str("CheckPlaybackDrained"),
            Self::Shutdown => formatter.write_str("Shutdown"),
        }
    }
}

/// Shared slot holding the active conversation turn's [`CancelToken`].
///
/// Allows the real-time audio thread to cancel an in-flight LLM/TTS turn in
/// microseconds on barge-in or sleep phrase without waiting on the supervisor.
#[derive(Debug, Clone, Default)]
pub struct ActiveCancel {
    inner: Arc<Mutex<CancelToken>>,
}

impl ActiveCancel {
    /// Create a fresh slot with a non-cancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel any currently active turn token immediately.
    pub fn cancel_current(&self) {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.cancel();
    }

    /// Cancel any previous token, install a fresh token, and return a clone.
    #[must_use]
    pub fn replace_fresh(&self) -> CancelToken {
        let fresh = CancelToken::new();
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.cancel();
        *guard = fresh.clone();
        fresh
    }

    /// Clone the currently installed turn cancellation token.
    #[must_use]
    pub fn current(&self) -> CancelToken {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether the currently installed token has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.is_cancelled()
    }
}

/// [`AudioSink`] adapter bridging `softwake-voice` TTS chunks into the
/// real-time audio thread's [`AudioPlayback`] with lock-free generation checks.
#[derive(Debug, Clone)]
pub struct PlaybackAudioSink {
    playback_ctrl: PlaybackControl,
    audio_tx: SyncSender<AudioControl>,
}

impl PlaybackAudioSink {
    /// Construct a sink backed by lock-free [`PlaybackControl`] and `audio_tx`.
    #[must_use]
    pub const fn new(playback_ctrl: PlaybackControl, audio_tx: SyncSender<AudioControl>) -> Self {
        Self {
            playback_ctrl,
            audio_tx,
        }
    }

    /// Borrow the underlying atomic [`PlaybackControl`].
    #[must_use]
    pub const fn playback_control(&self) -> &PlaybackControl {
        &self.playback_ctrl
    }
}

impl AudioSink for PlaybackAudioSink {
    fn push_pcm_16khz(&mut self, samples: &[f32], generation: u64) -> Result<(), VoiceError> {
        if samples.is_empty() || generation != self.playback_ctrl.generation() {
            return Ok(());
        }
        self.audio_tx
            .send(AudioControl::EnqueuePcm16k {
                samples: samples.to_vec(),
                generation,
            })
            .map_err(|_| VoiceError::AudioSink("audio thread disconnected".to_owned()))
    }

    fn current_generation(&self) -> u64 {
        self.playback_ctrl.generation()
    }

    fn flush_barge_in(&mut self) -> u64 {
        self.playback_ctrl.flush()
    }
}

/// Direct single-thread [`AudioSink`] adapter over any [`AudioPlayback`].
pub struct DirectPlaybackSink<'a, P> {
    playback: &'a mut P,
}

impl<'a, P: AudioPlayback> DirectPlaybackSink<'a, P> {
    /// Wrap a mutable [`AudioPlayback`] backend directly.
    #[must_use]
    pub fn new(playback: &'a mut P) -> Self {
        Self { playback }
    }
}

impl<P: AudioPlayback> AudioSink for DirectPlaybackSink<'_, P> {
    fn push_pcm_16khz(&mut self, samples: &[f32], generation: u64) -> Result<(), VoiceError> {
        if samples.is_empty() || generation != self.playback.generation() {
            return Ok(());
        }
        self.playback
            .enqueue_16k(samples, generation)
            .map(|_| ())
            .map_err(|err| VoiceError::AudioSink(err.to_string()))
    }

    fn current_generation(&self) -> u64 {
        self.playback.generation()
    }

    fn flush_barge_in(&mut self) -> u64 {
        self.playback.flush()
    }
}

#[cfg(test)]
mod tests {
    use softwake_audio::{AudioDuplex, AudioPlayback, MockAudioDuplex};
    use softwake_voice::AudioSink;

    use super::{ActiveCancel, DirectPlaybackSink};

    #[test]
    fn direct_playback_sink_enqueues_and_flushes_stale_generations() {
        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");
        let mut sink = DirectPlaybackSink::new(&mut duplex);

        let gen0 = sink.current_generation();
        sink.push_pcm_16khz(&[0.25; 160], gen0).expect("push");
        assert!(duplex.is_playing());

        let mut sink = DirectPlaybackSink::new(&mut duplex);
        let gen1 = sink.flush_barge_in();
        assert_eq!(gen1, gen0 + 1);
        sink.push_pcm_16khz(&[0.5; 160], gen0).expect("stale drop");
        assert!(!duplex.is_playing());
    }

    #[test]
    fn active_cancel_cancels_previous_token_on_replace() {
        let slot = ActiveCancel::new();
        let t1 = slot.replace_fresh();
        assert!(!t1.is_cancelled());
        let t2 = slot.replace_fresh();
        assert!(t1.is_cancelled());
        assert!(!t2.is_cancelled());
        slot.cancel_current();
        assert!(t2.is_cancelled());
    }
}
