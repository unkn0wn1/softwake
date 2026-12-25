//! Real-time Audio / DSP Actor Thread (`audio_loop`).
//!
//! Runs continuously at 10 ms frame cadence — NEVER blocks on LLM HTTP calls,
//! TTS synthesis, or IPC clients.
//!
//! Pipeline per 10 ms frame:
//! 1. Drain bounded [`AudioControl`] messages (`StartCapture`, `StopCapture`,
//!    `EnqueuePcm16k`, `PlayEarcon`, `Flush`, state/phase updates).
//! 2. Pull capture + far-end reference through [`FullDuplexProcessor`] (WebRTC
//!    `aec3`) to produce AEC-cleaned 16 kHz mono 10 ms frames.
//! 3. Feed cleaned frames into [`SleepGate`] (Silero VAD v5 + tightened KWS).
//! 4. Enforce state invariants:
//!    - `Hibernate`: capture stopped; zero VAD/KWS/network.
//!    - `Sleep`: zero network/STT/LLM/TTS; only `SleepGate` watches for wake/hibernate.
//!    - `Awake`: always watches for sleep/hibernate phrases; performs <20 ms
//!      AEC-clean barge-in (>= 120 ms / 12 consecutive speech frames while
//!      speaking); buffers user speech and queries [`TurnDetector`] to dispatch
//!      finalized utterances to the Supervisor.

use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use softwake_audio::{
    AudioDuplex, EchoCanceller, FRAME_SAMPLES, FullDuplexProcessor, SAMPLE_RATE_HZ, rms_level_f32,
};
use softwake_ipc::TurnPhase;
use softwake_state::VoiceState;
use softwake_voice::{TurnDetector, f32_to_pcm16_samples};
use softwake_wake::{PhraseKind, SleepGate, VadEngine, WakeDetector};

use crate::audio_sink::{ActiveCancel, AudioControl, AwakeAudioMode};
use crate::supervisor::SupervisorMsg;

/// Consecutive AEC-cleaned speech frames required to trigger barge-in (12 * 10 ms = 120 ms).
pub const BARGE_IN_CONSECUTIVE_FRAMES: usize = 12;

/// Throttle interval for pushing `AudioLevel` events (~18 Hz; never floods IPC).
const AUDIO_LEVEL_THROTTLE: Duration = Duration::from_millis(55);

/// Poll wait while idle between incoming 10 ms frames (wakes immediately on `AudioControl`).
const IDLE_WAIT: Duration = Duration::from_millis(2);

/// Maximum frames drained per control-check batch so flush/control stay sub-millisecond.
const MAX_FRAMES_PER_BATCH: usize = 8;

/// Maximum buffered awake utterance duration (30 s at 16 kHz) to bound memory.
const MAX_UTTERANCE_SAMPLES: usize = (SAMPLE_RATE_HZ as usize) * 30;

/// Minimum speech burst length (150 ms) before discarding tiny noise clicks on hangover end.
const MIN_UTTERANCE_SAMPLES: usize = FRAME_SAMPLES * 15;

/// Continuous S2S stream batch size: 2 * 10 ms frames = 20 ms = 320 `i16` samples at 16 kHz.
const STREAM_BATCH_SAMPLES: usize = FRAME_SAMPLES * 2;

/// Spawn the real-time Audio / DSP thread.
///
/// # Panics
///
/// Panics if the OS refuses to spawn the audio thread.
pub fn spawn_audio_loop<D, V, K, T>(
    duplex: D,
    sleep_gate: SleepGate<V, K>,
    turn_detector: T,
    audio_rx: Receiver<AudioControl>,
    supervisor_tx: SyncSender<SupervisorMsg>,
    active_cancel: ActiveCancel,
) -> JoinHandle<()>
where
    D: AudioDuplex + Send + 'static,
    V: VadEngine + Send + 'static,
    K: WakeDetector + Send + 'static,
    T: TurnDetector + Send + 'static,
{
    thread::Builder::new()
        .name("softwaked-audio-dsp".to_owned())
        .spawn(move || {
            let mut actor = AudioActor {
                duplex,
                dsp: FullDuplexProcessor::new(EchoCanceller::new()),
                sleep_gate,
                turn_detector,
                audio_rx,
                supervisor_tx,
                active_cancel,
                state: VoiceState::Sleep,
                turn_phase: TurnPhase::Idle,
                awake_mode: AwakeAudioMode::Utterance,
                stream_tx: None,
                stream_batch: Vec::with_capacity(STREAM_BATCH_SAMPLES),
                mic_muted: false,
                tts_playback_gen: None,
                barge_in_streak: 0,
                barge_in_preroll: Vec::with_capacity(FRAME_SAMPLES * BARGE_IN_CONSECUTIVE_FRAMES),
                utterance_buf: Vec::with_capacity(SAMPLE_RATE_HZ as usize * 4),
                utterance_active: false,
                trailing_silence_ms: 0,
                last_level_emit: Instant::now()
                    .checked_sub(AUDIO_LEVEL_THROTTLE)
                    .unwrap_or_else(Instant::now),
            };
            actor.run();
        })
        .expect("spawn softwaked-audio-dsp thread")
}

struct AudioActor<D, V, K, T> {
    duplex: D,
    dsp: FullDuplexProcessor,
    sleep_gate: SleepGate<V, K>,
    turn_detector: T,
    audio_rx: Receiver<AudioControl>,
    supervisor_tx: SyncSender<SupervisorMsg>,
    active_cancel: ActiveCancel,
    state: VoiceState,
    turn_phase: TurnPhase,
    awake_mode: AwakeAudioMode,
    stream_tx: Option<SyncSender<Vec<i16>>>,
    stream_batch: Vec<i16>,
    mic_muted: bool,
    tts_playback_gen: Option<u64>,
    barge_in_streak: usize,
    barge_in_preroll: Vec<f32>,
    utterance_buf: Vec<f32>,
    utterance_active: bool,
    trailing_silence_ms: u32,
    last_level_emit: Instant,
}

impl<D, V, K, T> AudioActor<D, V, K, T>
where
    D: AudioDuplex,
    V: VadEngine,
    K: WakeDetector,
    T: TurnDetector,
{
    fn run(&mut self) {
        'audio: loop {
            if !self.drain_controls() {
                break;
            }

            // Detect when buffered TTS playback finishes draining to silence.
            if self.tts_playback_gen.is_some() && !self.duplex.is_playing() {
                self.tts_playback_gen = None;
                let _ = self.supervisor_tx.try_send(SupervisorMsg::PlaybackDrained);
            }

            let mut processed_any = false;
            if self.state != VoiceState::Hibernate && self.duplex.is_running() {
                for _ in 0..MAX_FRAMES_PER_BATCH {
                    match self.dsp.process_next(&mut self.duplex) {
                        Ok(Some(processed)) => {
                            processed_any = true;
                            self.handle_clean_frame(&processed.frame.samples);
                            // Check for urgent control messages (flush/sleep) between frames.
                            if !self.drain_controls() {
                                break 'audio;
                            }
                            if self.state == VoiceState::Hibernate || !self.duplex.is_running() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            tracing::warn!(error = %err, "audio capture poll error");
                            let _ =
                                self.supervisor_tx
                                    .try_send(SupervisorMsg::AudioError(format!(
                                        "audio capture error: {err}"
                                    )));
                            break;
                        }
                    }
                }
            }

            if !processed_any {
                match self.audio_rx.recv_timeout(IDLE_WAIT) {
                    Ok(cmd) => {
                        if !self.apply_control(cmd) {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        let _ = self.duplex.stop();
    }

    fn drain_controls(&mut self) -> bool {
        loop {
            match self.audio_rx.try_recv() {
                Ok(cmd) => {
                    if !self.apply_control(cmd) {
                        return false;
                    }
                }
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn apply_control(&mut self, cmd: AudioControl) -> bool {
        match cmd {
            AudioControl::StartCapture { ack } => {
                let res = self.duplex.start().map_err(|err| err.to_string());
                if let Some(reply) = ack {
                    let _ = reply.send(res);
                }
            }
            AudioControl::StopCapture { ack } => {
                let _ = self.duplex.stop();
                self.dsp.reset();
                self.sleep_gate.reset();
                self.clear_utterance_and_barge_in();
                self.tts_playback_gen = None;
                if let Some(reply) = ack {
                    let _ = reply.send(());
                }
            }
            AudioControl::SetVoiceState(next) => {
                if next != self.state {
                    self.state = next;
                    self.clear_utterance_and_barge_in();
                    self.sleep_gate.reset();
                    match next {
                        VoiceState::Awake => {
                            self.turn_phase = TurnPhase::Listening;
                        }
                        VoiceState::Sleep | VoiceState::Hibernate => {
                            self.turn_phase = TurnPhase::Idle;
                            self.tts_playback_gen = None;
                        }
                    }
                }
            }
            AudioControl::SetTurnPhase(phase) => {
                self.turn_phase = phase;
                if phase != TurnPhase::Speaking {
                    self.barge_in_streak = 0;
                    self.barge_in_preroll.clear();
                }
            }
            AudioControl::SetAwakeAudioMode(mode) => {
                self.awake_mode = mode;
                self.stream_batch.clear();
                self.clear_utterance_and_barge_in();
            }
            AudioControl::SetStreamSender(tx) => {
                self.stream_tx = tx;
                self.stream_batch.clear();
            }
            AudioControl::SetMicMuted(muted) => {
                self.mic_muted = muted;
                if muted {
                    self.clear_utterance_and_barge_in();
                    self.sleep_gate.reset();
                }
            }
            AudioControl::EnqueuePcm16k {
                samples,
                generation,
            } => {
                if generation == self.duplex.generation() {
                    match self.duplex.enqueue_16k(&samples, generation) {
                        Ok(accepted) if accepted > 0 => {
                            self.tts_playback_gen = Some(generation);
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to enqueue TTS audio");
                        }
                    }
                }
            }
            AudioControl::PlayEarcon { earcon } => {
                if let Err(err) = self.duplex.play_earcon(earcon) {
                    tracing::warn!(?earcon, error = %err, "failed to enqueue local earcon");
                }
            }
            AudioControl::Flush { ack } => {
                let next_gen = self.duplex.flush();
                self.tts_playback_gen = None;
                self.barge_in_streak = 0;
                self.barge_in_preroll.clear();
                if let Some(reply) = ack {
                    let _ = reply.send(next_gen);
                }
            }
            AudioControl::CheckPlaybackDrained => {
                if !self.duplex.is_playing() {
                    self.tts_playback_gen = None;
                    let _ = self.supervisor_tx.try_send(SupervisorMsg::PlaybackDrained);
                }
            }
            AudioControl::Shutdown => return false,
        }
        true
    }

    fn clear_utterance_and_barge_in(&mut self) {
        self.barge_in_streak = 0;
        self.barge_in_preroll.clear();
        self.utterance_buf.clear();
        self.utterance_active = false;
        self.trailing_silence_ms = 0;
        self.stream_batch.clear();
    }

    fn maybe_emit_audio_level(&mut self, rms: f32, speech_active: bool) {
        let now = Instant::now();
        if now.duration_since(self.last_level_emit) >= AUDIO_LEVEL_THROTTLE {
            self.last_level_emit = now;
            let _ = self
                .supervisor_tx
                .try_send(SupervisorMsg::AudioLevel { rms, speech_active });
        }
    }

    fn handle_clean_frame(&mut self, samples: &[f32; FRAME_SAMPLES]) {
        if self.mic_muted {
            self.maybe_emit_audio_level(0.0, false);
            return;
        }

        let rms = rms_level_f32(samples);
        let gate = self.sleep_gate.process_f32_frame(samples);
        self.maybe_emit_audio_level(rms, gate.speech_active);

        match self.state {
            VoiceState::Hibernate => {}
            VoiceState::Sleep => {
                // Privacy invariant: ONLY SleepGate runs in Sleep. Zero network / STT / LLM / TTS.
                if let Some(det) = gate.detection {
                    match det.kind {
                        PhraseKind::Wake => {
                            let _ = self.supervisor_tx.try_send(SupervisorMsg::WakePhrase {
                                phrase: det.phrase,
                                score: det.score,
                            });
                        }
                        PhraseKind::Hibernate => {
                            let _ = self.supervisor_tx.try_send(SupervisorMsg::HibernatePhrase {
                                phrase: det.phrase,
                                score: det.score,
                            });
                        }
                        PhraseKind::Sleep => {}
                    }
                }
            }
            VoiceState::Awake => {
                self.handle_awake_frame(samples, &gate);
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_awake_frame(
        &mut self,
        samples: &[f32; FRAME_SAMPLES],
        gate: &softwake_wake::GateOutput,
    ) {
        // 1. Always watch for sleep / hibernate phrases, even during thinking/speaking!
        if let Some(det) = &gate.detection {
            match det.kind {
                PhraseKind::Sleep => {
                    let _ = self.duplex.flush();
                    self.tts_playback_gen = None;
                    self.active_cancel.cancel_current();
                    self.clear_utterance_and_barge_in();
                    let _ = self.supervisor_tx.try_send(SupervisorMsg::SleepPhrase {
                        phrase: det.phrase.clone(),
                        score: det.score,
                    });
                    return;
                }
                PhraseKind::Hibernate => {
                    let _ = self.duplex.flush();
                    self.tts_playback_gen = None;
                    self.active_cancel.cancel_current();
                    self.clear_utterance_and_barge_in();
                    let _ = self.supervisor_tx.try_send(SupervisorMsg::HibernatePhrase {
                        phrase: det.phrase.clone(),
                        score: det.score,
                    });
                    return;
                }
                PhraseKind::Wake => {}
            }
        }

        // 2. AEC-clean Barge-in check while speaking (or while TTS audio is still playing).
        // Runs in BOTH Utterance and ContinuousStream modes for <20 ms local speaker flush.
        let tts_playing =
            self.duplex.is_playing() && self.tts_playback_gen == Some(self.duplex.generation());
        let barge_in_eligible = self.turn_phase == TurnPhase::Speaking || tts_playing;

        if barge_in_eligible {
            if gate.vad.is_speech && gate.speech_active {
                self.barge_in_streak += 1;
                if self.awake_mode == AwakeAudioMode::Utterance {
                    self.barge_in_preroll.extend_from_slice(samples);
                }
                if self.barge_in_streak >= BARGE_IN_CONSECUTIVE_FRAMES {
                    // Instantaneous (<20 ms) barge-in flush + cancel!
                    let flush_start = Instant::now();
                    let new_gen = self.duplex.flush();
                    self.tts_playback_gen = None;
                    self.active_cancel.cancel_current();
                    let flush_us = flush_start.elapsed().as_micros();
                    tracing::info!(
                        generation = new_gen,
                        flush_us,
                        "barge-in detected; playback flushed"
                    );
                    self.turn_phase = TurnPhase::Listening;

                    if self.awake_mode == AwakeAudioMode::Utterance {
                        // Preserve the 120 ms speech onset that triggered barge-in.
                        self.utterance_buf.clear();
                        self.utterance_buf.extend_from_slice(&self.barge_in_preroll);
                        self.utterance_active = true;
                        self.trailing_silence_ms = 0;
                    }
                    self.barge_in_streak = 0;
                    self.barge_in_preroll.clear();

                    let _ = self.supervisor_tx.try_send(SupervisorMsg::BargeIn {
                        generation: new_gen,
                    });
                }
            } else {
                self.barge_in_streak = 0;
                self.barge_in_preroll.clear();
            }
            if self.awake_mode == AwakeAudioMode::Utterance {
                return;
            }
        }

        // 3. Continuous S2S streaming mode: batch 20 ms AEC-cleaned frames and try_send
        // (never blocks audio_loop; bypasses local utterance_buf / TurnDetector).
        if self.awake_mode == AwakeAudioMode::ContinuousStream {
            self.forward_continuous_stream_frame(samples);
            return;
        }

        // 4. Do not start overlapping utterances while the worker is thinking.
        if self.turn_phase == TurnPhase::Thinking {
            return;
        }

        // 4. Utterance buffering + TurnDetector end-of-turn detection while Listening.
        if gate.vad.is_speech {
            if !self.utterance_active {
                self.utterance_active = true;
                self.utterance_buf.clear();
                self.trailing_silence_ms = 0;
            }
            self.utterance_buf.extend_from_slice(samples);
            self.trailing_silence_ms = 0;
            if self.utterance_buf.len() >= MAX_UTTERANCE_SAMPLES {
                self.dispatch_utterance();
            }
        } else if self.utterance_active {
            self.utterance_buf.extend_from_slice(samples);
            self.trailing_silence_ms = self.trailing_silence_ms.saturating_add(10);

            let complete = match self
                .turn_detector
                .is_turn_complete(&self.utterance_buf, self.trailing_silence_ms)
            {
                Ok(decision) => {
                    if decision.complete {
                        tracing::debug!(
                            probability = format_args!("{:.3}", decision.probability),
                            trailing_silence_ms = self.trailing_silence_ms,
                            "turn detector marked utterance complete"
                        );
                    }
                    decision.complete
                }
                Err(err) => {
                    tracing::warn!(error = %err, "turn detector failed; falling back to hangover");
                    gate.speech_ended
                }
            };

            if complete {
                self.dispatch_utterance();
            } else if gate.speech_ended && self.utterance_buf.len() < MIN_UTTERANCE_SAMPLES {
                // Discard sub-150 ms noise bursts cleanly.
                self.utterance_buf.clear();
                self.utterance_active = false;
                self.trailing_silence_ms = 0;
            }
        }
    }

    fn dispatch_utterance(&mut self) {
        let pcm = std::mem::take(&mut self.utterance_buf);
        self.utterance_active = false;
        self.trailing_silence_ms = 0;
        if pcm.len() < MIN_UTTERANCE_SAMPLES {
            return;
        }
        let duration_ms = pcm.len().saturating_mul(1_000) / (SAMPLE_RATE_HZ as usize);
        tracing::info!(
            duration_ms,
            samples = pcm.len(),
            "turn finalized; dispatching utterance"
        );
        self.turn_phase = TurnPhase::Thinking;
        let _ = self
            .supervisor_tx
            .try_send(SupervisorMsg::UtteranceFinalized { pcm });
    }

    fn forward_continuous_stream_frame(&mut self, samples: &[f32; FRAME_SAMPLES]) {
        let Some(tx) = &self.stream_tx else {
            return;
        };
        let converted = f32_to_pcm16_samples(samples);
        self.stream_batch.extend_from_slice(&converted);
        if self.stream_batch.len() >= STREAM_BATCH_SAMPLES {
            let chunk = std::mem::replace(
                &mut self.stream_batch,
                Vec::with_capacity(STREAM_BATCH_SAMPLES),
            );
            let _ = tx.try_send(chunk);
        }
    }
}
