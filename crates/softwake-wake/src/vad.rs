//! Neural Voice Activity Detection (VAD) boundary and Silero VAD v5 engine.
//!
//! Canonical input is a 10 ms mono 16 kHz frame (`[f32; 160]` or `[i16; 160]`).
//! [`SileroWindowFramer`] accumulates 160-sample frames into Silero v5's native
//! 512-sample (32 ms) window with zero heap allocations on the hot path.
//!
//! Behind feature `sherpa-local`, [`SherpaSileroVad`] wraps
//! `sherpa_onnx::VoiceActivityDetector` on CPU (`num_threads: 1`).

use std::collections::VecDeque;
use std::path::PathBuf;

#[cfg(feature = "sherpa-local")]
use crate::SAMPLE_RATE_HZ;
use crate::models::silero_vad_model_path;
use crate::{FRAME_SAMPLES, SILERO_WINDOW_SAMPLES};

/// Default Silero VAD v5 speech probability threshold.
pub const DEFAULT_SILERO_THRESHOLD: f32 = 0.5;

/// Default Silero VAD minimum silence duration in seconds.
pub const DEFAULT_SILERO_MIN_SILENCE_S: f32 = 0.25;

/// Default Silero VAD minimum speech duration in seconds.
pub const DEFAULT_SILERO_MIN_SPEECH_S: f32 = 0.10;

/// Default Silero VAD maximum single-segment speech duration in seconds.
pub const DEFAULT_SILERO_MAX_SPEECH_S: f32 = 30.0;

/// Default internal segment ring capacity for `sherpa-onnx` VAD in seconds.
pub const DEFAULT_SILERO_BUFFER_S: f32 = 10.0;

/// Default RMS threshold for [`EnergyFallbackVad`].
pub const DEFAULT_ENERGY_RMS_THRESHOLD: f32 = 0.02;

/// Convert a 10 ms 16-bit mono PCM frame into normalized `f32` (`-1.0..1.0`).
#[must_use]
pub fn i16_frame_to_f32(samples: &[i16; FRAME_SAMPLES]) -> [f32; FRAME_SAMPLES] {
    let mut out = [0.0_f32; FRAME_SAMPLES];
    i16_frame_to_f32_into(samples, &mut out);
    out
}

/// Convert a 10 ms 16-bit mono PCM frame into `out` without allocating.
pub fn i16_frame_to_f32_into(samples: &[i16; FRAME_SAMPLES], out: &mut [f32; FRAME_SAMPLES]) {
    for (dst, &src) in out.iter_mut().zip(samples.iter()) {
        *dst = f32::from(src) / 32_768.0;
    }
}

/// Convert a 10 ms normalized `f32` frame (`-1.0..=1.0`) into 16-bit mono PCM.
#[must_use]
pub fn f32_frame_to_i16(samples: &[f32; FRAME_SAMPLES]) -> [i16; FRAME_SAMPLES] {
    let mut out = [0_i16; FRAME_SAMPLES];
    for (dst, &src) in out.iter_mut().zip(samples.iter()) {
        let clamped = if src.is_finite() {
            src.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        #[allow(clippy::cast_possible_truncation)] // Clamped to [-32_767.0, 32_767.0].
        {
            *dst = (clamped * 32_767.0).round() as i16;
        }
    }
    out
}

/// Per-frame output from a [`VadEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VadDecision {
    /// Whether the frame is classified as speech.
    pub is_speech: bool,
    /// Speech confidence/probability in `0.0..=1.0`.
    pub probability: f32,
}

impl VadDecision {
    /// Construct a silence decision (`is_speech: false, probability: 0.0`).
    #[must_use]
    pub const fn silence() -> Self {
        Self {
            is_speech: false,
            probability: 0.0,
        }
    }

    /// Construct a speech decision with explicit probability.
    #[must_use]
    pub const fn speech(probability: f32) -> Self {
        Self {
            is_speech: true,
            probability,
        }
    }
}

/// Voice Activity Detection boundary operating on canonical 10 ms 16 kHz frames.
pub trait VadEngine {
    /// Evaluate one 10 ms (160-sample) mono 16 kHz `f32` frame.
    #[must_use]
    fn process_frame(&mut self, frame_16khz: &[f32; FRAME_SAMPLES]) -> VadDecision;

    /// Clear any internal RNN/filter/window state.
    fn reset(&mut self);

    /// Convenience adapter evaluating one 10 ms (160-sample) 16-bit mono PCM frame.
    #[must_use]
    fn process_i16_frame(&mut self, frame_16khz: &[i16; FRAME_SAMPLES]) -> VadDecision {
        let f32_frame = i16_frame_to_f32(frame_16khz);
        self.process_frame(&f32_frame)
    }
}

/// Zero-allocation framer converting 10 ms (160-sample) frames into Silero v5's
/// 32 ms (512-sample) inference windows.
#[derive(Debug, Clone)]
pub struct SileroWindowFramer {
    buf: [f32; SILERO_WINDOW_SAMPLES + FRAME_SAMPLES],
    len: usize,
}

impl Default for SileroWindowFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl SileroWindowFramer {
    /// Create an empty framer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buf: [0.0; SILERO_WINDOW_SAMPLES + FRAME_SAMPLES],
            len: 0,
        }
    }

    /// Number of samples currently buffered awaiting a full 512-sample window.
    #[must_use]
    pub const fn buffered_samples(&self) -> usize {
        self.len
    }

    /// Discard any buffered partial window.
    pub const fn reset(&mut self) {
        self.len = 0;
    }

    /// Append one 160-sample frame and invoke `on_window` with a borrowed
    /// 512-sample slice whenever a full window completes.
    ///
    /// Returns `true` if a 512-sample window was emitted. Performs zero heap
    /// allocations.
    pub fn push_frame_with<F>(&mut self, frame: &[f32; FRAME_SAMPLES], mut on_window: F) -> bool
    where
        F: FnMut(&[f32; SILERO_WINDOW_SAMPLES]),
    {
        debug_assert!(self.len < SILERO_WINDOW_SAMPLES);
        let end = self.len + FRAME_SAMPLES;
        self.buf[self.len..end].copy_from_slice(frame);
        self.len = end;

        if self.len >= SILERO_WINDOW_SAMPLES {
            if let Ok(window) =
                <&[f32; SILERO_WINDOW_SAMPLES]>::try_from(&self.buf[..SILERO_WINDOW_SAMPLES])
            {
                on_window(window);
            }
            let remaining = self.len - SILERO_WINDOW_SAMPLES;
            if remaining > 0 {
                self.buf.copy_within(SILERO_WINDOW_SAMPLES..self.len, 0);
            }
            self.len = remaining;
            true
        } else {
            false
        }
    }

    /// Append one 160-sample frame and return a 512-sample window when ready.
    ///
    /// Performs zero heap allocations.
    #[must_use]
    pub fn push_frame(
        &mut self,
        frame: &[f32; FRAME_SAMPLES],
    ) -> Option<[f32; SILERO_WINDOW_SAMPLES]> {
        let mut emitted = None;
        self.push_frame_with(frame, |window| {
            emitted = Some(*window);
        });
        emitted
    }
}

/// Scriptable VAD test double returning a prepared sequence of [`VadDecision`]s.
///
/// Once the scripted sequence is exhausted, further frames return silence.
#[derive(Debug, Default, Clone)]
pub struct MockVad {
    decisions: VecDeque<VadDecision>,
    frames_processed: usize,
    reset_count: usize,
}

impl MockVad {
    /// Construct a mock yielding `decisions` in order.
    #[must_use]
    pub fn new(decisions: impl IntoIterator<Item = VadDecision>) -> Self {
        Self {
            decisions: decisions.into_iter().collect(),
            frames_processed: 0,
            reset_count: 0,
        }
    }

    /// Construct a mock from boolean speech flags (`true` -> probability `1.0`).
    #[must_use]
    pub fn from_speech_flags(flags: impl IntoIterator<Item = bool>) -> Self {
        Self::new(flags.into_iter().map(|is_speech| VadDecision {
            is_speech,
            probability: if is_speech { 1.0 } else { 0.0 },
        }))
    }

    /// Construct a mock that classifies every frame as silence.
    #[must_use]
    pub fn always_silent() -> Self {
        Self::default()
    }

    /// Append additional scripted decisions to the queue.
    pub fn push_decisions(&mut self, decisions: impl IntoIterator<Item = VadDecision>) {
        self.decisions.extend(decisions);
    }

    /// Total frames evaluated via [`VadEngine::process_frame`].
    #[must_use]
    pub const fn frames_processed(&self) -> usize {
        self.frames_processed
    }

    /// Total times [`VadEngine::reset`] was invoked.
    #[must_use]
    pub const fn reset_count(&self) -> usize {
        self.reset_count
    }
}

impl VadEngine for MockVad {
    fn process_frame(&mut self, _frame_16khz: &[f32; FRAME_SAMPLES]) -> VadDecision {
        self.frames_processed += 1;
        self.decisions
            .pop_front()
            .unwrap_or_else(VadDecision::silence)
    }

    fn reset(&mut self) {
        self.reset_count += 1;
    }
}

/// Simple RMS energy VAD for non-ONNX tests or degraded fallback.
///
/// Production builds should prefer [`SherpaSileroVad`] behind `sherpa-local`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EnergyFallbackVad {
    rms_threshold: f32,
}

impl Default for EnergyFallbackVad {
    fn default() -> Self {
        Self::new(DEFAULT_ENERGY_RMS_THRESHOLD)
    }
}

impl EnergyFallbackVad {
    /// Create an energy-threshold fallback VAD (`rms_threshold` clamped to `> 0`).
    #[must_use]
    pub fn new(rms_threshold: f32) -> Self {
        let rms_threshold = if rms_threshold.is_finite() {
            rms_threshold.clamp(0.000_1, 1.0)
        } else {
            DEFAULT_ENERGY_RMS_THRESHOLD
        };
        Self { rms_threshold }
    }

    /// Active RMS threshold.
    #[must_use]
    pub const fn rms_threshold(&self) -> f32 {
        self.rms_threshold
    }
}

impl VadEngine for EnergyFallbackVad {
    fn process_frame(&mut self, frame_16khz: &[f32; FRAME_SAMPLES]) -> VadDecision {
        let sum_sq: f32 = frame_16khz.iter().map(|&s| s * s).sum();
        #[allow(clippy::cast_precision_loss)] // FRAME_SAMPLES = 160 fits losslessly in f32.
        let rms = (sum_sq / FRAME_SAMPLES as f32).sqrt();
        let is_speech = rms >= self.rms_threshold;
        let probability = (rms / (self.rms_threshold * 2.0)).clamp(0.0, 1.0);
        VadDecision {
            is_speech,
            probability,
        }
    }

    fn reset(&mut self) {}
}

/// Configuration for [`SherpaSileroVad`].
#[derive(Debug, Clone, PartialEq)]
pub struct SileroVadConfig {
    /// Path to `silero_vad.onnx`.
    pub model_path: PathBuf,
    /// Speech probability threshold in `(0.0, 1.0)` (default `0.5`).
    pub threshold: f32,
    /// Minimum silence duration in seconds (default `0.25`).
    pub min_silence_duration: f32,
    /// Minimum speech duration in seconds (default `0.10`).
    pub min_speech_duration: f32,
    /// Maximum single speech segment duration in seconds (default `30.0`).
    pub max_speech_duration: f32,
    /// Internal `sherpa-onnx` result ring buffer size in seconds (default `10.0`).
    pub buffer_size_seconds: f32,
}

impl Default for SileroVadConfig {
    fn default() -> Self {
        Self {
            model_path: silero_vad_model_path(),
            threshold: DEFAULT_SILERO_THRESHOLD,
            min_silence_duration: DEFAULT_SILERO_MIN_SILENCE_S,
            min_speech_duration: DEFAULT_SILERO_MIN_SPEECH_S,
            max_speech_duration: DEFAULT_SILERO_MAX_SPEECH_S,
            buffer_size_seconds: DEFAULT_SILERO_BUFFER_S,
        }
    }
}

impl SileroVadConfig {
    /// Validate numeric bounds before constructing a VAD runtime.
    ///
    /// # Errors
    ///
    /// Returns [`VadError`] if any threshold or duration is non-finite or out of range.
    pub fn validate(&self) -> Result<(), VadError> {
        if !self.threshold.is_finite() || self.threshold <= 0.0 || self.threshold >= 1.0 {
            return Err(VadError::InvalidThreshold(self.threshold));
        }
        validate_non_negative("min_silence_duration", self.min_silence_duration)?;
        validate_non_negative("min_speech_duration", self.min_speech_duration)?;
        validate_positive("max_speech_duration", self.max_speech_duration)?;
        validate_positive("buffer_size_seconds", self.buffer_size_seconds)?;
        Ok(())
    }
}

fn validate_non_negative(field: &'static str, value: f32) -> Result<(), VadError> {
    if !value.is_finite() || value < 0.0 {
        return Err(VadError::InvalidDuration { field, value });
    }
    Ok(())
}

fn validate_positive(field: &'static str, value: f32) -> Result<(), VadError> {
    if !value.is_finite() || value <= 0.0 {
        return Err(VadError::InvalidDuration { field, value });
    }
    Ok(())
}

/// Construction error for a neural VAD engine.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum VadError {
    /// Silero ONNX weight file does not exist at the configured path.
    #[error("Silero VAD model file not found: {0}")]
    ModelNotFound(PathBuf),
    /// Configured probability threshold was outside `(0.0, 1.0)`.
    #[error("Silero VAD threshold must be finite and in (0.0, 1.0), got {0}")]
    InvalidThreshold(f32),
    /// Configured duration parameter was non-finite or negative/zero.
    #[error("Silero VAD {field} is invalid: {value}")]
    InvalidDuration {
        /// Parameter name.
        field: &'static str,
        /// Rejected value.
        value: f32,
    },
    /// `sherpa-onnx` failed to initialize the Silero ONNX session.
    #[error("failed to initialize Silero VAD from {0}")]
    EngineInitFailed(PathBuf),
}

/// Always-on local Silero VAD v5 engine backed by `sherpa-onnx` on CPU.
#[cfg(feature = "sherpa-local")]
pub struct SherpaSileroVad {
    detector: sherpa_onnx::VoiceActivityDetector,
    framer: SileroWindowFramer,
    config: SileroVadConfig,
    last_decision: VadDecision,
}

#[cfg(feature = "sherpa-local")]
impl std::fmt::Debug for SherpaSileroVad {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SherpaSileroVad")
            .field("config", &self.config)
            .field("buffered_samples", &self.framer.buffered_samples())
            .field("last_decision", &self.last_decision)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "sherpa-local")]
impl SherpaSileroVad {
    /// Load Silero VAD v5 from `config` on CPU (`num_threads: 1`, `sample_rate: 16_000`, `window_size: 512`).
    ///
    /// # Errors
    ///
    /// Returns [`VadError`] if configuration bounds are invalid, the ONNX file
    /// is missing, or `sherpa-onnx` fails to create the detector.
    pub fn new(config: SileroVadConfig) -> Result<Self, VadError> {
        config.validate()?;
        if !config.model_path.is_file() {
            return Err(VadError::ModelNotFound(config.model_path));
        }

        let model_str = config.model_path.to_string_lossy().into_owned();
        let window_size = i32::try_from(SILERO_WINDOW_SAMPLES).unwrap_or(512);
        let sample_rate = i32::try_from(SAMPLE_RATE_HZ).unwrap_or(16_000);

        let vad_config = sherpa_onnx::VadModelConfig {
            silero_vad: sherpa_onnx::SileroVadModelConfig {
                model: Some(model_str),
                threshold: config.threshold,
                min_silence_duration: config.min_silence_duration,
                min_speech_duration: config.min_speech_duration,
                window_size,
                max_speech_duration: config.max_speech_duration,
            },
            ten_vad: sherpa_onnx::TenVadModelConfig::default(),
            sample_rate,
            num_threads: 1,
            provider: Some("cpu".to_owned()),
            debug: false,
        };

        let detector =
            sherpa_onnx::VoiceActivityDetector::create(&vad_config, config.buffer_size_seconds)
                .ok_or_else(|| VadError::EngineInitFailed(config.model_path.clone()))?;

        Ok(Self {
            detector,
            framer: SileroWindowFramer::new(),
            config,
            last_decision: VadDecision::silence(),
        })
    }

    /// Active [`SileroVadConfig`].
    #[must_use]
    pub const fn config(&self) -> &SileroVadConfig {
        &self.config
    }

    /// Number of samples currently waiting in the 160 -> 512 framer.
    #[must_use]
    pub const fn buffered_samples(&self) -> usize {
        self.framer.buffered_samples()
    }
}

#[cfg(feature = "sherpa-local")]
impl VadEngine for SherpaSileroVad {
    fn process_frame(&mut self, frame_16khz: &[f32; FRAME_SAMPLES]) -> VadDecision {
        let detector = &self.detector;
        let last_decision = &mut self.last_decision;
        self.framer.push_frame_with(frame_16khz, |window| {
            detector.accept_waveform(window);
            // Drain finalized speech segments so the internal segment queue
            // stays bounded during always-on operation.
            while !detector.is_empty() {
                detector.pop();
            }
            let is_speech = detector.detected();
            // `sherpa-onnx` C API exposes binary `detected()` against the
            // configured Silero threshold rather than the raw float score.
            *last_decision = VadDecision {
                is_speech,
                probability: if is_speech { 1.0 } else { 0.0 },
            };
        });
        self.last_decision
    }

    fn reset(&mut self) {
        self.framer.reset();
        self.detector.reset();
        self.detector.clear();
        self.last_decision = VadDecision::silence();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EnergyFallbackVad, MockVad, SileroVadConfig, SileroWindowFramer, VadDecision, VadEngine,
        VadError, f32_frame_to_i16, i16_frame_to_f32,
    };
    use crate::{FRAME_SAMPLES, SILERO_WINDOW_SAMPLES};

    #[test]
    fn silero_window_framer_reframes_160_to_512_deterministically() {
        // 16 frames * 160 samples = 2560 samples = exact 5 * 512 windows.
        let mut framer = SileroWindowFramer::new();
        let mut emitted_windows: Vec<[f32; SILERO_WINDOW_SAMPLES]> = Vec::new();
        let mut emission_frames: Vec<usize> = Vec::new();

        for frame_idx in 0..16_usize {
            let mut frame = [0.0_f32; FRAME_SAMPLES];
            for (offset, slot) in frame.iter_mut().enumerate() {
                let global_sample = frame_idx * FRAME_SAMPLES + offset;
                #[allow(clippy::cast_precision_loss)] // <= 2560 fits losslessly in f32.
                {
                    *slot = global_sample as f32;
                }
            }
            if let Some(window) = framer.push_frame(&frame) {
                emitted_windows.push(window);
                emission_frames.push(frame_idx);
            }
        }

        assert_eq!(emitted_windows.len(), 5);
        assert_eq!(emission_frames, vec![3, 6, 9, 12, 15]);
        assert_eq!(framer.buffered_samples(), 0);

        // Verify every single sample across all 5 windows is contiguous and exact.
        for (win_idx, window) in emitted_windows.iter().enumerate() {
            for (offset, &val) in window.iter().enumerate() {
                let expected_idx = win_idx * SILERO_WINDOW_SAMPLES + offset;
                #[allow(clippy::cast_precision_loss)]
                let expected = expected_idx as f32;
                assert!(
                    (val - expected).abs() < f32::EPSILON,
                    "window {win_idx} sample {offset}: got {val}, expected {expected}"
                );
            }
        }
    }

    #[test]
    fn silero_window_framer_reset_drops_partial_buffer() {
        let mut framer = SileroWindowFramer::new();
        assert!(framer.push_frame(&[1.0; FRAME_SAMPLES]).is_none());
        assert_eq!(framer.buffered_samples(), 160);
        assert!(framer.push_frame(&[2.0; FRAME_SAMPLES]).is_none());
        assert_eq!(framer.buffered_samples(), 320);

        framer.reset();
        assert_eq!(framer.buffered_samples(), 0);

        // Fresh frames after reset start cleanly from 0.
        for _ in 0..3 {
            assert!(framer.push_frame(&[3.0; FRAME_SAMPLES]).is_none());
        }
        let window = framer
            .push_frame(&[3.0; FRAME_SAMPLES])
            .expect("4th frame completes 512-sample window");
        assert!(window.iter().all(|&s| (s - 3.0).abs() < f32::EPSILON));
        assert_eq!(framer.buffered_samples(), 128);
    }

    #[test]
    fn i16_and_f32_frame_conversions_round_trip() {
        let mut pcm = [0_i16; FRAME_SAMPLES];
        pcm[0] = i16::MIN;
        pcm[1] = -16_384;
        pcm[2] = 0;
        pcm[3] = 16_384;
        pcm[4] = i16::MAX;

        let floats = i16_frame_to_f32(&pcm);
        assert!((floats[0] - (-1.0)).abs() < 0.000_1);
        assert!((floats[1] - (-0.5)).abs() < 0.000_1);
        assert!(floats[2].abs() < f32::EPSILON);
        assert!((floats[3] - 0.5).abs() < 0.000_1);
        assert!((floats[4] - 1.0).abs() < 0.001);

        let back = f32_frame_to_i16(&floats);
        assert!((i32::from(back[1]) - i32::from(pcm[1])).abs() <= 1);
        assert_eq!(back[2], 0);
        assert!((i32::from(back[3]) - i32::from(pcm[3])).abs() <= 1);
    }

    #[test]
    fn mock_vad_scripts_decisions_and_counts_resets() {
        let mut vad = MockVad::new([
            VadDecision::silence(),
            VadDecision::speech(0.85),
            VadDecision::speech(0.92),
        ]);
        let frame = [0.0_f32; FRAME_SAMPLES];
        assert!(!vad.process_frame(&frame).is_speech);
        let d1 = vad.process_frame(&frame);
        assert!(d1.is_speech);
        assert!((d1.probability - 0.85).abs() < f32::EPSILON);
        assert!(vad.process_frame(&frame).is_speech);
        // Exhausted queue yields silence.
        assert!(!vad.process_frame(&frame).is_speech);
        assert_eq!(vad.frames_processed(), 4);

        vad.reset();
        assert_eq!(vad.reset_count(), 1);
    }

    #[test]
    fn energy_fallback_vad_distinguishes_silence_from_signal() {
        let mut vad = EnergyFallbackVad::default();
        let silence = [0.0_f32; FRAME_SAMPLES];
        let loud = [0.25_f32; FRAME_SAMPLES];
        let d_quiet = vad.process_frame(&silence);
        assert!(!d_quiet.is_speech);
        assert!(d_quiet.probability < f32::EPSILON);

        let d_loud = vad.process_frame(&loud);
        assert!(d_loud.is_speech);
        assert!(d_loud.probability >= 0.5);
    }

    #[test]
    fn silero_vad_config_validates_bounds() {
        assert!(SileroVadConfig::default().validate().is_ok());

        let bad_threshold = SileroVadConfig {
            threshold: 1.0,
            ..SileroVadConfig::default()
        };
        assert!(matches!(
            bad_threshold.validate(),
            Err(VadError::InvalidThreshold(_))
        ));

        let bad_duration = SileroVadConfig {
            min_silence_duration: -0.1,
            ..SileroVadConfig::default()
        };
        assert!(matches!(
            bad_duration.validate(),
            Err(VadError::InvalidDuration {
                field: "min_silence_duration",
                ..
            })
        ));
    }

    #[cfg(feature = "sherpa-local")]
    #[test]
    fn sherpa_silero_vad_reports_missing_model_file() {
        let cfg = SileroVadConfig {
            model_path: std::path::PathBuf::from("/tmp/softwake-nonexistent-silero-vad.onnx"),
            ..SileroVadConfig::default()
        };
        let err = super::SherpaSileroVad::new(cfg).expect_err("missing file must error");
        assert!(matches!(err, VadError::ModelNotFound(_)));
    }
}
