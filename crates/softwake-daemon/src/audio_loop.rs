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

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use softwake_audio::{
    AudioDuplex, EchoCanceller, FRAME_SAMPLES, FullDuplexProcessor, ProcessedFrame, SAMPLE_RATE_HZ,
};
use softwake_ipc::TurnPhase;
use softwake_state::VoiceState;
use softwake_voice::{TurnDetector, f32_to_pcm16_samples};
use softwake_wake::{PhraseKind, SleepGate, VadEngine, WakeDetector};

use crate::audio_sink::{ActiveCancel, AudioControl, AwakeAudioMode};
use crate::supervisor::SupervisorMsg;

/// Legacy synthetic unit-test barge-in hold frame count (12 * 10 ms = 120 ms).
pub const BARGE_IN_CONSECUTIVE_FRAMES: usize = 12;

/// Ring capacity of AEC-cleaned frames retained during playback so genuine
/// barge-in forwards the opening syllables (`40 * 10 ms = 400 ms`).
const BARGE_IN_PREROLL_FRAMES: usize = 40;

/// Emit playback AEC3/VAD diagnostic telemetry every 200 ms (`20 * 10 ms`).
const PLAYBACK_TELEMETRY_INTERVAL_FRAMES: u32 = 20;

/// Configuration controlling AEC3-assisted playback barge-in gating and echo protection.
#[derive(Debug, Clone, PartialEq)]
pub struct BargeInConfig {
    /// Whether playback barge-in (local + server VAD) is enabled (`--no-barge-in` sets `false`).
    pub enabled: bool,
    /// Consecutive speech hold duration in ms required to trigger barge-in (default `200` ms).
    pub hold_ms: u32,
    /// Minimum AEC-cleaned capture RMS required for a frame to count toward barge-in (default `0.015`).
    pub min_rms: f32,
    /// Dedicated barge-in VAD speech threshold / fallback probability floor (default `0.65`).
    pub vad_threshold: f32,
    /// Initial playback grace period in ms while AEC3 converges (default `500` ms).
    pub onset_grace_ms: u32,
    /// Post-playback room-reverb echo tail guard in ms after normal drain (default `250` ms).
    pub echo_tail_ms: u32,
    /// Optional manual AEC3 render-to-capture delay override in ms (`None` uses live `cpal` estimate).
    pub aec_delay_ms: Option<i32>,
}

impl Default for BargeInConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hold_ms: 200,
            min_rms: 0.015,
            vad_threshold: 0.65,
            onset_grace_ms: 500,
            echo_tail_ms: 250,
            aec_delay_ms: None,
        }
    }
}

impl BargeInConfig {
    /// Fast synthetic-test preset (`onset_grace_ms = 0`, `echo_tail_ms = 0`,
    /// `hold_ms = 120`, `min_rms = 0.0`, `vad_threshold = 0.5`) for legacy
    /// scripted-VAD barge-in tests.
    #[must_use]
    pub const fn for_unit_tests() -> Self {
        Self {
            enabled: true,
            hold_ms: 120,
            min_rms: 0.0,
            vad_threshold: 0.5,
            onset_grace_ms: 0,
            echo_tail_ms: 0,
            aec_delay_ms: None,
        }
    }

    #[must_use]
    fn hold_frames(&self) -> usize {
        (usize::try_from(self.hold_ms).unwrap_or(200) / 10).max(1)
    }

    #[must_use]
    const fn onset_grace_frames(&self) -> u32 {
        self.onset_grace_ms / 10
    }

    #[must_use]
    const fn echo_tail_frames(&self) -> u32 {
        self.echo_tail_ms / 10
    }
}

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
#[allow(clippy::too_many_arguments)]
pub fn spawn_audio_loop<D, V, K, T>(
    duplex: D,
    sleep_gate: SleepGate<V, K>,
    turn_detector: T,
    barge_in: BargeInConfig,
    barge_in_vad: Option<Box<dyn VadEngine + Send>>,
    audio_rx: Receiver<AudioControl>,
    supervisor_tx: SyncSender<SupervisorMsg>,
    active_cancel: ActiveCancel,
    awaiting_confirmation_flag: Arc<AtomicBool>,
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
            let aec = match barge_in.aec_delay_ms {
                Some(delay_ms) => EchoCanceller::with_initial_delay_ms(delay_ms),
                None => EchoCanceller::new(),
            };
            let sleep_gate =
                sleep_gate.map_detector(|k| Box::new(k) as Box<dyn WakeDetector + Send>);
            let initial_drops = duplex.ring_drop_counts();
            let mut actor = AudioActor {
                duplex,
                dsp: FullDuplexProcessor::new(aec),
                sleep_gate,
                turn_detector,
                barge_in,
                barge_in_vad,
                audio_rx,
                supervisor_tx,
                active_cancel,
                awaiting_confirmation_flag,
                state: VoiceState::Sleep,
                turn_phase: TurnPhase::Idle,
                awaiting_confirmation: false,
                was_awaiting_confirmation: false,
                thinking_barge_in_enabled: false,
                awake_mode: AwakeAudioMode::Utterance,
                stream_tx: None,
                stream_batch: Vec::with_capacity(STREAM_BATCH_SAMPLES),
                mic_muted: false,
                tts_playback_gen: None,
                was_tts_playing: false,
                was_in_playback_guard: false,
                speaking_frames: 0,
                echo_tail_remaining: 0,
                playback_telemetry_ticks: 0,
                barge_in_streak: 0,
                barge_in_preroll: VecDeque::with_capacity(BARGE_IN_PREROLL_FRAMES),
                utterance_buf: Vec::with_capacity(SAMPLE_RATE_HZ as usize * 4),
                utterance_active: false,
                trailing_silence_ms: 0,
                last_ring_drops: initial_drops,
                last_level_emit: Instant::now()
                    .checked_sub(AUDIO_LEVEL_THROTTLE)
                    .unwrap_or_else(Instant::now),
            };
            actor.run();
        })
        .expect("spawn softwaked-audio-dsp thread")
}

#[allow(clippy::struct_excessive_bools)]
struct AudioActor<D, V, T> {
    duplex: D,
    dsp: FullDuplexProcessor,
    sleep_gate: SleepGate<V, Box<dyn WakeDetector + Send>>,
    turn_detector: T,
    barge_in: BargeInConfig,
    barge_in_vad: Option<Box<dyn VadEngine + Send>>,
    audio_rx: Receiver<AudioControl>,
    supervisor_tx: SyncSender<SupervisorMsg>,
    active_cancel: ActiveCancel,
    awaiting_confirmation_flag: Arc<AtomicBool>,
    state: VoiceState,
    turn_phase: TurnPhase,
    awaiting_confirmation: bool,
    was_awaiting_confirmation: bool,
    thinking_barge_in_enabled: bool,
    awake_mode: AwakeAudioMode,
    stream_tx: Option<SyncSender<Vec<i16>>>,
    stream_batch: Vec<i16>,
    mic_muted: bool,
    tts_playback_gen: Option<u64>,
    was_tts_playing: bool,
    was_in_playback_guard: bool,
    speaking_frames: u32,
    echo_tail_remaining: u32,
    playback_telemetry_ticks: u32,
    barge_in_streak: usize,
    barge_in_preroll: VecDeque<[f32; FRAME_SAMPLES]>,
    utterance_buf: Vec<f32>,
    utterance_active: bool,
    trailing_silence_ms: u32,
    last_ring_drops: (u64, u64, u64),
    last_level_emit: Instant,
}

impl<D, V, T> AudioActor<D, V, T>
where
    D: AudioDuplex,
    V: VadEngine,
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
                            self.check_ring_drops();
                            self.handle_clean_frame(&processed);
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

    #[allow(clippy::too_many_lines)]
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
                self.awaiting_confirmation = false;
                self.was_awaiting_confirmation = false;
                self.thinking_barge_in_enabled = false;
                self.clear_utterance_and_barge_in();
                self.tts_playback_gen = None;
                if let Some(reply) = ack {
                    let _ = reply.send(());
                }
            }
            AudioControl::SetVoiceState(next) => {
                if next != self.state {
                    self.state = next;
                    self.awaiting_confirmation = false;
                    self.was_awaiting_confirmation = false;
                    self.clear_utterance_and_barge_in();
                    self.sleep_gate.reset();
                    match next {
                        VoiceState::Awake => {
                            self.turn_phase = TurnPhase::Listening;
                        }
                        VoiceState::Sleep | VoiceState::Hibernate => {
                            self.turn_phase = TurnPhase::Idle;
                            self.thinking_barge_in_enabled = false;
                            self.tts_playback_gen = None;
                        }
                    }
                }
            }
            AudioControl::SetTurnPhase(phase) => {
                self.turn_phase = phase;
                let keep_guard = phase == TurnPhase::Speaking
                    || (self.thinking_barge_in_enabled
                        && phase == TurnPhase::Thinking
                        && !self.is_awaiting_confirmation())
                    || self.echo_tail_remaining > 0
                    || self.duplex.is_playing();
                if !keep_guard {
                    self.barge_in_streak = 0;
                    self.barge_in_preroll.clear();
                }
            }
            AudioControl::SetAwaitingConfirmation(awaiting) => {
                self.awaiting_confirmation = awaiting;
                let effective = self.is_awaiting_confirmation();
                if effective && !self.was_awaiting_confirmation {
                    self.was_awaiting_confirmation = true;
                    self.utterance_buf.clear();
                    self.utterance_active = false;
                    self.trailing_silence_ms = 0;
                    self.barge_in_streak = 0;
                    self.barge_in_preroll.clear();
                } else if !effective {
                    self.was_awaiting_confirmation = false;
                    self.utterance_buf.clear();
                    self.utterance_active = false;
                    self.trailing_silence_ms = 0;
                }
            }
            AudioControl::SetThinkingBargeIn(enabled) => {
                self.thinking_barge_in_enabled = enabled;
                if !enabled
                    && self.turn_phase == TurnPhase::Thinking
                    && self.echo_tail_remaining == 0
                    && !self.duplex.is_playing()
                {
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
            AudioControl::UpdateBargeIn {
                config,
                barge_in_vad,
            } => {
                if config.aec_delay_ms != self.barge_in.aec_delay_ms {
                    self.dsp.set_manual_delay_ms(config.aec_delay_ms);
                }
                self.barge_in = config;
                if let Some(next_vad) = barge_in_vad {
                    self.barge_in_vad = next_vad;
                }
                self.barge_in_streak = 0;
                if let Some(bvad) = self.barge_in_vad.as_mut() {
                    bvad.reset();
                }
            }
            AudioControl::ReplaceWakeDetector { detector } => {
                let _old = self.sleep_gate.replace_detector(detector);
            }
            AudioControl::EnqueuePcm16k {
                samples,
                generation,
            } => {
                if generation == self.duplex.generation() {
                    match self.duplex.enqueue_16k(&samples, generation) {
                        Ok(accepted) => {
                            if accepted > 0 {
                                self.tts_playback_gen = Some(generation);
                            }
                            if accepted < samples.len() {
                                tracing::warn!(
                                    accepted,
                                    requested = samples.len(),
                                    dropped_samples = samples.len() - accepted,
                                    generation,
                                    "playback ring overflow: truncated TTS/S2S audio chunk"
                                );
                            }
                            self.check_ring_drops();
                        }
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
                self.reset_playback_guard();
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

    fn check_ring_drops(&mut self) {
        let drops = self.duplex.ring_drop_counts();
        if drops != self.last_ring_drops {
            tracing::warn!(
                drops_capture = drops.0,
                drops_playback = drops.1,
                drops_render_ref = drops.2,
                "audio ring buffer drop count increased"
            );
            self.last_ring_drops = drops;
        }
    }

    fn is_awaiting_confirmation(&self) -> bool {
        self.awaiting_confirmation || self.awaiting_confirmation_flag.load(Ordering::Acquire)
    }

    fn reset_playback_guard(&mut self) {
        self.was_tts_playing = false;
        self.was_in_playback_guard = false;
        self.speaking_frames = 0;
        self.echo_tail_remaining = 0;
        self.playback_telemetry_ticks = 0;
        self.barge_in_streak = 0;
        self.barge_in_preroll.clear();
        if let Some(bvad) = self.barge_in_vad.as_mut() {
            bvad.reset();
        }
    }

    fn clear_utterance_and_barge_in(&mut self) {
        self.reset_playback_guard();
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

    fn handle_clean_frame(&mut self, processed: &ProcessedFrame) {
        if self.mic_muted {
            self.maybe_emit_audio_level(0.0, false);
            return;
        }

        let samples = &processed.frame.samples;
        let gate = self.sleep_gate.process_f32_frame(samples);
        self.maybe_emit_audio_level(processed.clean_rms, gate.speech_active);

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
                self.handle_awake_frame(processed, &gate);
            }
        }
    }

    fn push_barge_in_preroll(&mut self, frame: &[f32; FRAME_SAMPLES]) {
        if self.barge_in_preroll.len() >= BARGE_IN_PREROLL_FRAMES {
            let _ = self.barge_in_preroll.pop_front();
        }
        self.barge_in_preroll.push_back(*frame);
    }

    #[allow(clippy::too_many_arguments)]
    fn log_playback_telemetry(
        &self,
        event: &'static str,
        processed: &ProcessedFrame,
        vad_speech: bool,
        vad_prob: f32,
        in_grace: bool,
        barge_in_streak_ms: usize,
        speaking_ms: u32,
        echo_tail_ms: u32,
    ) {
        let drops = self.duplex.ring_drop_counts();
        let m = processed.metrics;
        tracing::debug!(
            event,
            raw_rms = format_args!("{:.4}", processed.raw_capture_rms),
            render_rms = format_args!("{:.4}", processed.render_ref_rms),
            clean_rms = format_args!("{:.4}", processed.clean_rms),
            erle_db = format_args!("{:.2}", m.echo_return_loss_enhancement_db),
            erl_db = format_args!("{:.2}", m.echo_return_loss_db),
            aec_delay_ms = m.delay_ms,
            render_jitter_max = m.render_jitter_max,
            capture_jitter_max = m.capture_jitter_max,
            render_frames_fed = processed.render_frames_fed,
            vad_speech,
            vad_prob = format_args!("{vad_prob:.3}"),
            barge_in_streak_ms,
            speaking_ms,
            in_grace,
            echo_tail_ms,
            drops_capture = drops.0,
            drops_playback = drops.1,
            drops_render_ref = drops.2,
            "playback AEC3/barge-in telemetry"
        );
    }

    #[allow(clippy::too_many_lines)]
    fn handle_awake_frame(&mut self, processed: &ProcessedFrame, gate: &softwake_wake::GateOutput) {
        let samples = &processed.frame.samples;

        // 1. Always watch for sleep / hibernate phrases unconditionally,
        // even during thinking/speaking or with `--no-barge-in`!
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

        // 2. Hardened playback barge-in & echo-safe S2S uplink guard.
        let tts_playing =
            self.duplex.is_playing() && self.tts_playback_gen == Some(self.duplex.generation());
        if tts_playing {
            self.was_tts_playing = true;
            self.echo_tail_remaining = 0;
        } else if self.was_tts_playing {
            // Normal playback drain (not barge-in): enter room-reverb echo tail guard.
            self.was_tts_playing = false;
            self.echo_tail_remaining = self.barge_in.echo_tail_frames();
        }

        let awaiting_confirmation = self.is_awaiting_confirmation();
        if awaiting_confirmation && !self.was_awaiting_confirmation {
            // Synchronously detected confirmation entry via atomic flag (even before
            // AudioControl::SetAwaitingConfirmation is drained): reset Thinking barge-in
            // streak/preroll and start a fresh confirmation utterance buffer once.
            self.was_awaiting_confirmation = true;
            self.barge_in_streak = 0;
            self.barge_in_preroll.clear();
            self.utterance_buf.clear();
            self.utterance_active = false;
            self.trailing_silence_ms = 0;
        } else if !awaiting_confirmation && self.was_awaiting_confirmation {
            self.was_awaiting_confirmation = false;
        }

        let speaking_barge_in_eligible = self.turn_phase == TurnPhase::Speaking || tts_playing;
        let thinking_barge_in_eligible = self.thinking_barge_in_enabled
            && self.turn_phase == TurnPhase::Thinking
            && !awaiting_confirmation;
        let barge_in_eligible = speaking_barge_in_eligible || thinking_barge_in_eligible;
        let in_playback_guard = barge_in_eligible || self.echo_tail_remaining > 0;

        if !speaking_barge_in_eligible {
            // Keep onset_grace_frames() fresh whenever Speaking/playback actually begins.
            self.speaking_frames = 0;
        }

        if in_playback_guard && !self.was_in_playback_guard {
            self.was_in_playback_guard = true;
            self.speaking_frames = 0;
            self.barge_in_streak = 0;
            self.barge_in_preroll.clear();
            self.playback_telemetry_ticks = 0;
            if let Some(bvad) = self.barge_in_vad.as_mut() {
                bvad.reset();
            }
        } else if !in_playback_guard && self.was_in_playback_guard {
            self.was_in_playback_guard = false;
            self.speaking_frames = 0;
            self.barge_in_streak = 0;
            self.barge_in_preroll.clear();
            self.playback_telemetry_ticks = 0;
            if let Some(bvad) = self.barge_in_vad.as_mut() {
                bvad.reset();
            }
        }

        if in_playback_guard {
            self.push_barge_in_preroll(samples);

            let in_grace = if speaking_barge_in_eligible {
                let grace = self.speaking_frames < self.barge_in.onset_grace_frames();
                self.speaking_frames = self.speaking_frames.saturating_add(1);
                grace
            } else if thinking_barge_in_eligible {
                // Speakers are silent while waiting on cloud STT/LLM; no AEC3 convergence grace needed.
                false
            } else {
                self.echo_tail_remaining = self.echo_tail_remaining.saturating_sub(1);
                false
            };

            let (vad_speech, vad_prob) = if barge_in_eligible && self.barge_in.enabled {
                if let Some(bvad) = self.barge_in_vad.as_mut() {
                    let decision = bvad.process_frame(samples);
                    (decision.is_speech, decision.probability)
                } else {
                    let is_speech =
                        gate.vad.is_speech && gate.vad.probability >= self.barge_in.vad_threshold;
                    (is_speech, gate.vad.probability)
                }
            } else {
                (gate.vad.is_speech, gate.vad.probability)
            };

            if !self.barge_in.enabled {
                self.barge_in_streak = 0;
                if self.playback_telemetry_ticks % PLAYBACK_TELEMETRY_INTERVAL_FRAMES == 0 {
                    self.log_playback_telemetry(
                        "guard_disabled",
                        processed,
                        vad_speech,
                        vad_prob,
                        in_grace,
                        0,
                        self.speaking_frames.saturating_mul(10),
                        self.echo_tail_remaining.saturating_mul(10),
                    );
                }
                self.playback_telemetry_ticks = self.playback_telemetry_ticks.wrapping_add(1);
                if self.awake_mode == AwakeAudioMode::ContinuousStream {
                    self.forward_continuous_stream_frame(&[0.0_f32; FRAME_SAMPLES]);
                }
                return;
            }

            if barge_in_eligible {
                if in_grace {
                    self.barge_in_streak = 0;
                } else if vad_speech && processed.clean_rms >= self.barge_in.min_rms {
                    self.barge_in_streak += 1;
                } else {
                    self.barge_in_streak = 0;
                }
            } else {
                self.barge_in_streak = 0;
            }

            let streak_ms = self.barge_in_streak.saturating_mul(10);
            let speaking_ms = self.speaking_frames.saturating_mul(10);
            let echo_tail_ms = self.echo_tail_remaining.saturating_mul(10);

            if barge_in_eligible && self.barge_in_streak >= self.barge_in.hold_frames() {
                // Final atomic double-check right before cancelling: if a Tier 2
                // confirmation registered concurrently on the worker thread, abort
                // Thinking barge-in so spoken "confirm"/"cancel" is never cancelled.
                if !speaking_barge_in_eligible && self.is_awaiting_confirmation() {
                    self.was_awaiting_confirmation = true;
                    self.barge_in_streak = 0;
                    self.barge_in_preroll.clear();
                    return;
                }

                // Instantaneous (<20 ms) barge-in flush + cancel!
                let flush_start = Instant::now();
                let new_gen = self.duplex.flush();
                self.tts_playback_gen = None;
                self.active_cancel.cancel_current();
                let flush_us = flush_start.elapsed().as_micros();

                self.log_playback_telemetry(
                    "barge_in_triggered",
                    processed,
                    vad_speech,
                    vad_prob,
                    in_grace,
                    streak_ms,
                    speaking_ms,
                    echo_tail_ms,
                );
                tracing::info!(
                    generation = new_gen,
                    flush_us,
                    streak_ms,
                    clean_rms = format_args!("{:.4}", processed.clean_rms),
                    erle_db =
                        format_args!("{:.2}", processed.metrics.echo_return_loss_enhancement_db),
                    "barge-in detected; playback flushed"
                );

                self.turn_phase = TurnPhase::Listening;
                let mut preroll = std::mem::take(&mut self.barge_in_preroll);
                self.reset_playback_guard();

                let _ = self.supervisor_tx.try_send(SupervisorMsg::BargeIn {
                    generation: new_gen,
                });

                match self.awake_mode {
                    AwakeAudioMode::ContinuousStream => {
                        // Drop any partial silence batch and flush pre-rolled user speech
                        // immediately so xAI receives the interrupting utterance from onset.
                        self.stream_batch.clear();
                        while let Some(frame) = preroll.pop_front() {
                            self.forward_continuous_stream_frame(&frame);
                        }
                    }
                    AwakeAudioMode::Utterance => {
                        self.utterance_buf.clear();
                        while let Some(frame) = preroll.pop_front() {
                            self.utterance_buf.extend_from_slice(&frame);
                        }
                        self.utterance_active = true;
                        self.trailing_silence_ms = 0;
                    }
                }
                return;
            }

            if self.playback_telemetry_ticks % PLAYBACK_TELEMETRY_INTERVAL_FRAMES == 0 {
                self.log_playback_telemetry(
                    "guard_tick",
                    processed,
                    vad_speech,
                    vad_prob,
                    in_grace,
                    streak_ms,
                    speaking_ms,
                    echo_tail_ms,
                );
            }
            self.playback_telemetry_ticks = self.playback_telemetry_ticks.wrapping_add(1);

            // While guarded and barge-in has not fired, send zeroed silence to S2S
            // uplink instead of residual speaker echo, and never feed utterance_buf.
            if self.awake_mode == AwakeAudioMode::ContinuousStream {
                self.forward_continuous_stream_frame(&[0.0_f32; FRAME_SAMPLES]);
            }
            return;
        }

        // 3. Continuous S2S streaming mode: batch 20 ms AEC-cleaned frames and try_send
        // (never blocks audio_loop; bypasses local utterance_buf / TurnDetector).
        if self.awake_mode == AwakeAudioMode::ContinuousStream {
            self.forward_continuous_stream_frame(samples);
            return;
        }

        // 4. Do not start overlapping utterances while the worker is thinking,
        //    unless a Tier 2 tool confirmation is actively awaiting spoken "confirm"/"cancel".
        if self.turn_phase == TurnPhase::Thinking && !awaiting_confirmation {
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
        if !self.is_awaiting_confirmation() {
            self.turn_phase = TurnPhase::Thinking;
        }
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
