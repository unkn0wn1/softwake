//! VAD-gated always-on [`SleepGate`] orchestrator.
//!
//! Combines a [`VadEngine`] (Silero VAD v5) with a [`WakeDetector`] (tightened
//! `sherpa-onnx` KWS) into a deterministic, zero-I/O, real-time gate:
//!
//! - While silent (outside hangover), only the VAD runs; each 10 ms frame is
//!   kept in a fixed-size pre-roll ring buffer and **zero** frames are pushed
//!   to `WakeDetector`.
//! - On speech onset, the pre-roll ring buffer is flushed chronologically into
//!   `WakeDetector` before the live speech frame so word onsets are never
//!   clipped.
//! - On hangover expiry (speech ended), `WakeDetector::reset_stream()` is
//!   invoked cleanly (replacing brittle wall-clock stream resets), active
//!   speech state clears, and [`GateOutput::speech_ended`] is emitted.

use crate::vad::{VadDecision, VadEngine, f32_frame_to_i16, i16_frame_to_f32_into};
use crate::{FRAME_SAMPLES, PhraseDetection, WakeDetector};

/// Default pre-roll buffer depth: 30 frames = 300 ms at 10 ms/frame.
pub const DEFAULT_PRE_ROLL_FRAMES: usize = 30;

/// Default post-speech hangover duration: 60 frames = 600 ms at 10 ms/frame.
pub const DEFAULT_HANGOVER_FRAMES: usize = 60;

/// Configuration for [`SleepGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SleepGateConfig {
    /// Number of 10 ms frames retained before speech onset (default `30` = 300 ms).
    pub pre_roll_frames: usize,
    /// Number of consecutive silent 10 ms frames before ending speech and
    /// calling [`WakeDetector::reset_stream`] (default `60` = 600 ms).
    pub hangover_frames: usize,
}

impl Default for SleepGateConfig {
    fn default() -> Self {
        Self {
            pre_roll_frames: DEFAULT_PRE_ROLL_FRAMES,
            hangover_frames: DEFAULT_HANGOVER_FRAMES,
        }
    }
}

/// Structured per-frame output emitted by [`SleepGate::process_frame`].
#[derive(Debug, Clone, PartialEq)]
pub struct GateOutput {
    /// Raw per-frame decision from the underlying [`VadEngine`].
    pub vad: VadDecision,
    /// `true` while speech is active (including post-speech hangover).
    pub speech_active: bool,
    /// `true` on the exact frame that transitioned silence -> speech.
    pub speech_started: bool,
    /// `true` on the exact frame where post-speech hangover expired.
    pub speech_ended: bool,
    /// Wake, sleep, or hibernate phrase detection emitted on this frame.
    pub detection: Option<PhraseDetection>,
}

/// Fixed-capacity ring buffer of 10 ms PCM frames (zero allocations after init).
#[derive(Debug, Clone)]
struct PreRollRing {
    frames: Vec<[i16; FRAME_SAMPLES]>,
    write_idx: usize,
    count: usize,
}

impl PreRollRing {
    fn new(capacity: usize) -> Self {
        Self {
            frames: vec![[0_i16; FRAME_SAMPLES]; capacity],
            write_idx: 0,
            count: 0,
        }
    }

    fn push(&mut self, frame: &[i16; FRAME_SAMPLES]) {
        let cap = self.frames.len();
        if cap == 0 {
            return;
        }
        self.frames[self.write_idx].copy_from_slice(frame);
        self.write_idx = (self.write_idx + 1) % cap;
        if self.count < cap {
            self.count += 1;
        }
    }

    fn drain_chronological<F>(&mut self, mut visit: F)
    where
        F: FnMut(&[i16; FRAME_SAMPLES]),
    {
        let cap = self.frames.len();
        if cap == 0 || self.count == 0 {
            self.write_idx = 0;
            self.count = 0;
            return;
        }
        let start = (self.write_idx + cap - self.count) % cap;
        for offset in 0..self.count {
            let idx = (start + offset) % cap;
            visit(&self.frames[idx]);
        }
        self.write_idx = 0;
        self.count = 0;
    }

    const fn clear(&mut self) {
        self.write_idx = 0;
        self.count = 0;
    }

    const fn len(&self) -> usize {
        self.count
    }
}

/// Always-on local Sleep Gate combining neural VAD with a [`WakeDetector`].
#[derive(Debug)]
pub struct SleepGate<V, K> {
    vad: V,
    detector: K,
    config: SleepGateConfig,
    pre_roll: PreRollRing,
    speech_active: bool,
    silence_frames: usize,
    f32_scratch: [f32; FRAME_SAMPLES],
}

impl<V: VadEngine, K: WakeDetector> SleepGate<V, K> {
    /// Construct a [`SleepGate`] with default timing ([`SleepGateConfig::default`]).
    #[must_use]
    pub fn new(vad: V, detector: K) -> Self {
        Self::with_config(vad, detector, SleepGateConfig::default())
    }

    /// Construct a [`SleepGate`] with explicit [`SleepGateConfig`].
    #[must_use]
    pub fn with_config(vad: V, detector: K, config: SleepGateConfig) -> Self {
        Self {
            vad,
            detector,
            config,
            pre_roll: PreRollRing::new(config.pre_roll_frames),
            speech_active: false,
            silence_frames: 0,
            f32_scratch: [0.0; FRAME_SAMPLES],
        }
    }

    /// Process one canonical 10 ms (160-sample) 16-bit mono 16 kHz frame.
    #[must_use]
    pub fn process_frame(&mut self, frame_i16: &[i16; FRAME_SAMPLES]) -> GateOutput {
        i16_frame_to_f32_into(frame_i16, &mut self.f32_scratch);
        let vad = self.vad.process_frame(&self.f32_scratch);
        self.step_with_vad(frame_i16, vad)
    }

    /// Process one canonical 10 ms (160-sample) `f32` mono 16 kHz frame.
    #[must_use]
    pub fn process_f32_frame(&mut self, samples: &[f32; FRAME_SAMPLES]) -> GateOutput {
        let vad = self.vad.process_frame(samples);
        let pcm = f32_frame_to_i16(samples);
        self.step_with_vad(&pcm, vad)
    }

    fn step_with_vad(&mut self, frame_i16: &[i16; FRAME_SAMPLES], vad: VadDecision) -> GateOutput {
        if !self.speech_active {
            if !vad.is_speech {
                // Silent outside hangover: buffer pre-roll, push ZERO frames to KWS.
                self.pre_roll.push(frame_i16);
                return GateOutput {
                    vad,
                    speech_active: false,
                    speech_started: false,
                    speech_ended: false,
                    detection: None,
                };
            }

            // Speech onset: flush pre-roll in chronological order, then feed current frame.
            self.speech_active = true;
            self.silence_frames = 0;

            let mut detection: Option<PhraseDetection> = None;
            let detector = &mut self.detector;
            self.pre_roll.drain_chronological(|buffered| {
                let hit = detector.push_samples_detected(buffered);
                if detection.is_none() {
                    detection = hit;
                }
            });

            let live_hit = self.detector.push_samples_detected(frame_i16);
            if detection.is_none() {
                detection = live_hit;
            }

            return GateOutput {
                vad,
                speech_active: true,
                speech_started: true,
                speech_ended: false,
                detection,
            };
        }

        // Currently in active speech or post-speech hangover.
        if vad.is_speech {
            self.silence_frames = 0;
            let detection = self.detector.push_samples_detected(frame_i16);
            return GateOutput {
                vad,
                speech_active: true,
                speech_started: false,
                speech_ended: false,
                detection,
            };
        }

        // Silent frame while speech is active -> advance hangover.
        self.silence_frames += 1;
        if self.silence_frames >= self.config.hangover_frames {
            self.detector.reset_stream();
            self.speech_active = false;
            self.silence_frames = 0;
            // Seed pre-roll with this post-hangover silent frame for the next utterance.
            self.pre_roll.push(frame_i16);
            return GateOutput {
                vad,
                speech_active: false,
                speech_started: false,
                speech_ended: true,
                detection: None,
            };
        }

        let detection = self.detector.push_samples_detected(frame_i16);
        GateOutput {
            vad,
            speech_active: true,
            speech_started: false,
            speech_ended: false,
            detection,
        }
    }

    /// Reset VAD state, KWS stream, pre-roll ring, and active hangover state.
    pub fn reset(&mut self) {
        self.vad.reset();
        self.detector.reset_stream();
        self.pre_roll.clear();
        self.speech_active = false;
        self.silence_frames = 0;
    }

    /// Active gate configuration.
    #[must_use]
    pub const fn config(&self) -> SleepGateConfig {
        self.config
    }

    /// Whether the gate is currently in an active speech/hangover window.
    #[must_use]
    pub const fn is_speech_active(&self) -> bool {
        self.speech_active
    }

    /// Number of silent frames currently stored in the pre-roll ring.
    #[must_use]
    pub const fn pre_roll_len(&self) -> usize {
        self.pre_roll.len()
    }

    /// Borrow the underlying VAD engine.
    #[must_use]
    pub const fn vad(&self) -> &V {
        &self.vad
    }

    /// Mutably borrow the underlying VAD engine.
    #[must_use]
    pub const fn vad_mut(&mut self) -> &mut V {
        &mut self.vad
    }

    /// Borrow the underlying wake detector.
    #[must_use]
    pub const fn detector(&self) -> &K {
        &self.detector
    }

    /// Mutably borrow the underlying wake detector.
    #[must_use]
    pub const fn detector_mut(&mut self) -> &mut K {
        &mut self.detector
    }

    /// Transform the underlying [`WakeDetector`] while preserving VAD, config,
    /// and internal pre-roll/hangover buffers.
    #[must_use]
    pub fn map_detector<K2: WakeDetector>(self, f: impl FnOnce(K) -> K2) -> SleepGate<V, K2> {
        SleepGate {
            vad: self.vad,
            detector: f(self.detector),
            config: self.config,
            pre_roll: self.pre_roll,
            speech_active: self.speech_active,
            silence_frames: self.silence_frames,
            f32_scratch: self.f32_scratch,
        }
    }

    /// Swap the underlying [`WakeDetector`] in place, resetting pre-roll,
    /// active speech/hangover state, and calling [`WakeDetector::reset_stream`]
    /// on the new detector.
    pub fn replace_detector(&mut self, mut detector: K) -> K {
        detector.reset_stream();
        self.pre_roll.clear();
        self.speech_active = false;
        self.silence_frames = 0;
        std::mem::replace(&mut self.detector, detector)
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_HANGOVER_FRAMES, DEFAULT_PRE_ROLL_FRAMES, SleepGate, SleepGateConfig};
    use crate::vad::MockVad;
    use crate::{FRAME_SAMPLES, MockWakeDetector, PhraseDetection, PhraseKind};

    fn tagged_frame(tag: i16) -> [i16; FRAME_SAMPLES] {
        [tag; FRAME_SAMPLES]
    }

    #[test]
    fn silent_frames_push_zero_frames_to_wake_detector() {
        let vad = MockVad::from_speech_flags(std::iter::repeat_n(false, 100));
        let detector = MockWakeDetector::new();
        let mut gate = SleepGate::new(vad, detector);

        for i in 0..100_i16 {
            let out = gate.process_frame(&tagged_frame(i));
            assert!(!out.vad.is_speech);
            assert!(!out.speech_active);
            assert!(!out.speech_started);
            assert!(!out.speech_ended);
            assert!(out.detection.is_none());
        }

        assert_eq!(gate.vad().frames_processed(), 100);
        assert_eq!(gate.detector().pushed_frames().len(), 0);
        assert_eq!(gate.detector().reset_count(), 0);
        assert_eq!(gate.pre_roll_len(), DEFAULT_PRE_ROLL_FRAMES);
    }

    #[test]
    fn speech_onset_flushes_30_frame_pre_roll_in_exact_chronological_order() {
        // 50 silent frames (tags 0..50) so ring wraps cleanly, then 1 speech frame (tag 50).
        let mut flags = vec![false; 50];
        flags.push(true);

        let vad = MockVad::from_speech_flags(flags);
        let detector = MockWakeDetector::new();
        let mut gate = SleepGate::new(vad, detector);

        for tag in 0..50_i16 {
            let out = gate.process_frame(&tagged_frame(tag));
            assert!(!out.speech_active);
        }
        assert_eq!(gate.detector().pushed_frames().len(), 0);

        let onset = gate.process_frame(&tagged_frame(50));
        assert!(onset.vad.is_speech);
        assert!(onset.speech_active);
        assert!(onset.speech_started);
        assert!(!onset.speech_ended);

        // Expected pushed frames: tags 20..=49 (30 pre-roll frames) + tag 50 (live speech frame).
        let pushed = gate.detector().pushed_frames();
        assert_eq!(pushed.len(), DEFAULT_PRE_ROLL_FRAMES + 1);
        for (idx, frame) in pushed.iter().enumerate() {
            let expected_tag = i16::try_from(20 + idx).expect("fits");
            assert_eq!(frame.len(), FRAME_SAMPLES);
            assert_eq!(
                frame[0], expected_tag,
                "frame {idx} out of chronological order"
            );
        }
    }

    #[test]
    fn hangover_expiry_calls_reset_stream_and_emits_speech_ended() {
        // 1 speech frame + DEFAULT_HANGOVER_FRAMES (60) silent frames.
        let mut flags = vec![true];
        flags.extend(std::iter::repeat_n(false, DEFAULT_HANGOVER_FRAMES));

        let vad = MockVad::from_speech_flags(flags);
        let detector = MockWakeDetector::new();
        let mut gate = SleepGate::new(vad, detector);

        let onset = gate.process_frame(&tagged_frame(1));
        assert!(onset.speech_started);
        assert!(onset.speech_active);

        // First 59 silent frames remain in hangover; no reset yet.
        for i in 1..DEFAULT_HANGOVER_FRAMES {
            let out = gate.process_frame(&tagged_frame(i16::try_from(i + 1).expect("fits")));
            assert!(out.speech_active, "frame {i} should stay active");
            assert!(!out.speech_started);
            assert!(!out.speech_ended);
            assert_eq!(gate.detector().reset_count(), 0);
        }

        // 60th silent frame expires hangover -> reset_stream() + speech_ended.
        let ended = gate.process_frame(&tagged_frame(999));
        assert!(!ended.speech_active);
        assert!(!ended.speech_started);
        assert!(ended.speech_ended);
        assert_eq!(gate.detector().reset_count(), 1);
        assert!(!gate.is_speech_active());

        // Subsequent silence does not push frames or reset again.
        let idle = gate.process_frame(&tagged_frame(1000));
        assert!(!idle.speech_active);
        assert!(!idle.speech_ended);
        assert_eq!(gate.detector().reset_count(), 1);
    }

    #[test]
    fn speech_resuming_mid_hangover_cancels_expiry() {
        let config = SleepGateConfig {
            pre_roll_frames: 2,
            hangover_frames: 3,
        };
        // Speech, 2 silent (under hangover), speech again, 3 silent -> end.
        let flags = [true, false, false, true, false, false, false];
        let mut gate = SleepGate::with_config(
            MockVad::from_speech_flags(flags),
            MockWakeDetector::new(),
            config,
        );

        let f0 = gate.process_frame(&tagged_frame(0));
        assert!(f0.speech_started && f0.speech_active);

        let f1 = gate.process_frame(&tagged_frame(1));
        let f2 = gate.process_frame(&tagged_frame(2));
        assert!(f1.speech_active && !f1.speech_ended);
        assert!(f2.speech_active && !f2.speech_ended);

        // Speech resumes: still active, not a new onset, counter resets.
        let f3 = gate.process_frame(&tagged_frame(3));
        assert!(f3.speech_active && !f3.speech_started && !f3.speech_ended);
        assert_eq!(gate.detector().reset_count(), 0);

        assert!(!gate.process_frame(&tagged_frame(4)).speech_ended);
        assert!(!gate.process_frame(&tagged_frame(5)).speech_ended);
        let f6 = gate.process_frame(&tagged_frame(6));
        assert!(f6.speech_ended && !f6.speech_active);
        assert_eq!(gate.detector().reset_count(), 1);
    }

    #[test]
    fn emits_wake_sleep_and_hibernate_detections_accurately() {
        let config = SleepGateConfig {
            pre_roll_frames: 2,
            hangover_frames: 2,
        };
        let wake = PhraseDetection {
            kind: PhraseKind::Wake,
            phrase: "hey softwake".to_owned(),
            score: 0.42,
        };
        let sleep = PhraseDetection {
            kind: PhraseKind::Sleep,
            phrase: "softwake sleep".to_owned(),
            score: 0.38,
        };
        let hibernate = PhraseDetection {
            kind: PhraseKind::Hibernate,
            phrase: "softwake hibernate".to_owned(),
            score: 0.51,
        };

        // 1 silent pre-roll, then 3 speech frames.
        // On speech onset (frame 1), 1 pre-roll + 1 live frame are pushed (2 pushes total),
        // then frames 2 and 3 push 1 each (pushes 3 and 4).
        let flags = [false, true, true, true];
        let detector = MockWakeDetector::with_detections([
            None, // pre-roll frame
            Some(wake.clone()),
            Some(sleep.clone()),
            Some(hibernate.clone()),
        ]);
        let mut gate = SleepGate::with_config(MockVad::from_speech_flags(flags), detector, config);

        assert!(gate.process_frame(&tagged_frame(0)).detection.is_none());
        let out_wake = gate.process_frame(&tagged_frame(1));
        assert_eq!(out_wake.detection, Some(wake));
        assert!(out_wake.speech_started);

        let out_sleep = gate.process_frame(&tagged_frame(2));
        assert_eq!(out_sleep.detection, Some(sleep));

        let out_hib = gate.process_frame(&tagged_frame(3));
        assert_eq!(out_hib.detection, Some(hibernate));
    }

    #[test]
    fn gate_reset_resets_vad_detector_and_buffers() {
        let mut gate = SleepGate::new(
            MockVad::from_speech_flags([false, true]),
            MockWakeDetector::new(),
        );
        let _ = gate.process_frame(&tagged_frame(0));
        let _ = gate.process_frame(&tagged_frame(1));
        assert!(gate.is_speech_active());

        gate.reset();
        assert!(!gate.is_speech_active());
        assert_eq!(gate.pre_roll_len(), 0);
        assert_eq!(gate.vad().reset_count(), 1);
        assert_eq!(gate.detector().reset_count(), 1);
    }

    #[test]
    fn map_detector_and_replace_detector_swap_cleanly_and_reset_gate() {
        let mut gate = SleepGate::new(
            MockVad::from_speech_flags([false, true, true]),
            MockWakeDetector::new(),
        )
        .map_detector(|k| Box::new(k) as Box<dyn crate::WakeDetector + Send>);

        let _ = gate.process_frame(&tagged_frame(0));
        let _ = gate.process_frame(&tagged_frame(1));
        assert!(gate.is_speech_active());

        let new_det = PhraseDetection {
            kind: PhraseKind::Wake,
            phrase: "hey nova".to_owned(),
            score: 0.48,
        };
        let replacement = MockWakeDetector::with_detections([Some(new_det.clone())]);
        let _old = gate.replace_detector(Box::new(replacement));

        assert!(!gate.is_speech_active());
        assert_eq!(gate.pre_roll_len(), 0);

        let out = gate.process_frame(&tagged_frame(2));
        assert!(out.speech_started);
        assert_eq!(out.detection, Some(new_det));
    }
}
