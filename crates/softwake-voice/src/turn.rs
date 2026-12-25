//! End-of-turn detection boundary and deterministic VAD-silence fallback.
//!
//! When Smart Turn v3.2 ONNX weights are unavailable or disabled,
//! [`VadSilenceTurnDetector`] provides a snappy deterministic fallback
//! (`550 ms` default trailing silence with a `15_000 ms` utterance safety cap).

use crate::traits::{VOICE_SAMPLE_RATE_HZ, VoiceError};

/// Result of evaluating whether the user has finished speaking their turn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnDecision {
    /// `true` when the detector judges the user's turn is complete.
    pub complete: bool,
    /// Confidence score in `[0.0, 1.0]`.
    pub probability: f32,
}

/// End-of-turn detector evaluated while collecting an awake user utterance.
pub trait TurnDetector {
    /// Decide whether `pcm_16khz` (captured utterance audio at 16 kHz mono)
    /// with `trailing_silence_ms` of VAD silence marks the end of a turn.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::TurnDetection`] if backend inference fails.
    fn is_turn_complete(
        &mut self,
        pcm_16khz: &[f32],
        trailing_silence_ms: u32,
    ) -> Result<TurnDecision, VoiceError>;
}

/// Configuration for [`VadSilenceTurnDetector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VadSilenceConfig {
    /// Trailing silence required to mark a turn complete (default: `550 ms`).
    pub silence_threshold_ms: u32,
    /// Hard upper bound on utterance duration (default: `15_000 ms`).
    pub max_utterance_ms: u32,
    /// Minimum buffered utterance length before silence completes a turn (default: `150 ms`).
    pub min_utterance_ms: u32,
}

impl Default for VadSilenceConfig {
    fn default() -> Self {
        Self {
            silence_threshold_ms: 550,
            max_utterance_ms: 15_000,
            min_utterance_ms: 150,
        }
    }
}

/// Fast deterministic silence-based turn detector.
///
/// Uses a `550 ms` default trailing-silence window (replacing legacy 2,000 ms
/// energy hangovers) plus a `15_000 ms` maximum utterance safety cap.
#[derive(Debug, Clone, Default)]
pub struct VadSilenceTurnDetector {
    config: VadSilenceConfig,
}

impl VadSilenceTurnDetector {
    /// Create a detector with custom silence and duration bounds.
    #[must_use]
    pub const fn new(config: VadSilenceConfig) -> Self {
        Self { config }
    }

    /// Active detector configuration.
    #[must_use]
    pub const fn config(&self) -> VadSilenceConfig {
        self.config
    }
}

#[allow(clippy::cast_precision_loss)]
impl TurnDetector for VadSilenceTurnDetector {
    fn is_turn_complete(
        &mut self,
        pcm_16khz: &[f32],
        trailing_silence_ms: u32,
    ) -> Result<TurnDecision, VoiceError> {
        let samples_per_ms = usize::try_from(VOICE_SAMPLE_RATE_HZ / 1_000).unwrap_or(16);
        let utterance_ms = u32::try_from(pcm_16khz.len() / samples_per_ms).unwrap_or(u32::MAX);

        if self.config.max_utterance_ms > 0 && utterance_ms >= self.config.max_utterance_ms {
            return Ok(TurnDecision {
                complete: true,
                probability: 1.0,
            });
        }

        if utterance_ms < self.config.min_utterance_ms {
            return Ok(TurnDecision {
                complete: false,
                probability: 0.0,
            });
        }

        if self.config.silence_threshold_ms == 0 {
            return Ok(TurnDecision {
                complete: true,
                probability: 1.0,
            });
        }

        let probability =
            (trailing_silence_ms as f32 / self.config.silence_threshold_ms as f32).clamp(0.0, 1.0);
        Ok(TurnDecision {
            complete: trailing_silence_ms >= self.config.silence_threshold_ms,
            probability,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{TurnDetector, VadSilenceConfig, VadSilenceTurnDetector};

    #[test]
    fn silence_detector_completes_at_threshold_and_respects_min_utterance() {
        let mut detector = VadSilenceTurnDetector::default();

        // Too short (< 150 ms = 2_400 samples) -> never completes early.
        let short_pcm = vec![0.1f32; 1_600];
        let d_short = detector
            .is_turn_complete(&short_pcm, 800)
            .expect("short decision");
        assert!(!d_short.complete);
        assert!(d_short.probability <= f32::EPSILON);

        // 1 second of audio, below 550 ms silence.
        let speech_pcm = vec![0.1f32; 16_000];
        let d_mid = detector
            .is_turn_complete(&speech_pcm, 275)
            .expect("mid decision");
        assert!(!d_mid.complete);
        assert!((d_mid.probability - 0.5).abs() < 0.01);

        // At 550 ms silence -> complete.
        let d_done = detector
            .is_turn_complete(&speech_pcm, 550)
            .expect("done decision");
        assert!(d_done.complete);
        assert!((d_done.probability - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn silence_detector_enforces_max_utterance_cap() {
        let mut detector = VadSilenceTurnDetector::new(VadSilenceConfig {
            silence_threshold_ms: 550,
            max_utterance_ms: 15_000,
            min_utterance_ms: 150,
        });
        let long_pcm = vec![0.2f32; 16_000 * 15];
        let decision = detector
            .is_turn_complete(&long_pcm, 0)
            .expect("capped decision");
        assert!(decision.complete);
        assert!((decision.probability - 1.0).abs() < f32::EPSILON);
    }
}
