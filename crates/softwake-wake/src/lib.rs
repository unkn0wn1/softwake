//! Always-on local Sleep Gate: Silero VAD v5 + tightened `sherpa-onnx` KWS.
//!
//! Operates strictly on-device with zero network I/O and pure CPU ONNX
//! inference (behind `--features sherpa-local`; `sherpa-kws` is retained as a
//! feature alias).
//!
//! Architecture:
//! - [`VadEngine`] classifies canonical 10 ms (160-sample) 16 kHz mono frames.
//!   [`SileroWindowFramer`] batches 160-sample frames into Silero v5's native
//!   512-sample (32 ms) window with zero heap allocations.
//! - [`validate_phrase`], [`DefaultPhrases`], and [`KwsThresholds`] enforce
//!   strict phrase-length/stop-word rules and a `0.25` threshold floor.
//! - [`SleepGate`] runs only VAD while silent, buffers a fixed pre-roll ring,
//!   flushes pre-roll on speech onset into [`WakeDetector`], and calls
//!   [`WakeDetector::reset_stream`] cleanly when post-speech hangover expires.
//! - [`models`] exports versioned [`ModelSpec`] manifests shared with
//!   `softwaked setup`.

mod bpe;
mod gate;
pub mod models;
mod phrases;
#[cfg(feature = "sherpa-local")]
mod sherpa;
mod thresholds;
mod vad;

use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;

pub use bpe::{UnigramModel, build_keywords_buf, encode_keyword_tokens, parse_token_pieces};
pub use gate::{
    DEFAULT_HANGOVER_FRAMES, DEFAULT_PRE_ROLL_FRAMES, GateOutput, SleepGate, SleepGateConfig,
};
pub use models::{
    KWS_ZIPFORMER_MODEL, ModelSpec, SILERO_VAD_MODEL, SLEEP_GATE_MODELS, kws_model_dir,
    silero_vad_model_dir, silero_vad_model_path, softwake_data_dir,
};
pub use phrases::{
    DEFAULT_HIBERNATE_PHRASES, DEFAULT_SLEEP_PHRASES, DEFAULT_WAKE_PHRASES, DefaultPhrases,
    MIN_SINGLE_WORD_LETTERS, NormalizedPhrase, PhraseError, STOP_WORDS, hit_from_keyword,
    validate_phrase,
};
#[cfg(feature = "sherpa-local")]
pub use sherpa::SherpaKwsDetector;
pub use thresholds::{
    DEFAULT_KEYWORDS_SCORE, DEFAULT_KWS_THRESHOLD, KwsThresholds, MAX_KEYWORDS_SCORE,
    MAX_KWS_THRESHOLD, MIN_KEYWORDS_SCORE, MIN_KWS_THRESHOLD, ThresholdError, validate_threshold,
};
#[cfg(feature = "sherpa-local")]
pub use vad::SherpaSileroVad;
pub use vad::{
    DEFAULT_ENERGY_RMS_THRESHOLD, DEFAULT_SILERO_BUFFER_S, DEFAULT_SILERO_MAX_SPEECH_S,
    DEFAULT_SILERO_MIN_SILENCE_S, DEFAULT_SILERO_MIN_SPEECH_S, DEFAULT_SILERO_THRESHOLD,
    EnergyFallbackVad, MockVad, SileroVadConfig, SileroWindowFramer, VadDecision, VadEngine,
    VadError, f32_frame_to_i16, i16_frame_to_f32, i16_frame_to_f32_into,
};

/// Canonical audio sample rate for Sleep Gate VAD and KWS (16 kHz mono).
pub const SAMPLE_RATE_HZ: u32 = 16_000;

/// Canonical 10 ms frame length at [`SAMPLE_RATE_HZ`] (160 samples).
pub const FRAME_SAMPLES: usize = 160;

/// Silero VAD v5 inference window length at [`SAMPLE_RATE_HZ`] (512 samples = 32 ms).
pub const SILERO_WINDOW_SAMPLES: usize = 512;

/// Coarse phrase classification returned by [`WakeDetector::push_samples`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhraseHit {
    /// No configured phrase detected in this window.
    #[default]
    None,
    /// Configured wake phrase matched.
    Wake,
    /// Configured sleep phrase matched.
    Sleep,
    /// Configured hibernate phrase matched.
    Hibernate,
}

impl PhraseHit {
    /// Stable lowercase log spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Wake => "wake",
            Self::Sleep => "sleep",
            Self::Hibernate => "hibernate",
        }
    }
}

impl fmt::Display for PhraseHit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Non-empty phrase category for [`PhraseDetection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhraseKind {
    /// Wake phrase (e.g. `"hey softwake"`).
    Wake,
    /// Sleep phrase (e.g. `"softwake sleep"`, `"go to sleep"`).
    Sleep,
    /// Hibernate phrase (e.g. `"softwake hibernate"`).
    Hibernate,
}

impl PhraseKind {
    /// Stable lowercase log spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wake => "wake",
            Self::Sleep => "sleep",
            Self::Hibernate => "hibernate",
        }
    }

    /// Convert a [`PhraseHit`] into `Option<PhraseKind>`.
    #[must_use]
    pub const fn from_hit(hit: PhraseHit) -> Option<Self> {
        match hit {
            PhraseHit::None => None,
            PhraseHit::Wake => Some(Self::Wake),
            PhraseHit::Sleep => Some(Self::Sleep),
            PhraseHit::Hibernate => Some(Self::Hibernate),
        }
    }

    /// Convert into [`PhraseHit`].
    #[must_use]
    pub const fn to_hit(self) -> PhraseHit {
        match self {
            Self::Wake => PhraseHit::Wake,
            Self::Sleep => PhraseHit::Sleep,
            Self::Hibernate => PhraseHit::Hibernate,
        }
    }
}

impl From<PhraseKind> for PhraseHit {
    fn from(kind: PhraseKind) -> Self {
        kind.to_hit()
    }
}

impl fmt::Display for PhraseKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structured wake, sleep, or hibernate detection emitted by [`SleepGate`].
#[derive(Debug, Clone, PartialEq)]
pub struct PhraseDetection {
    /// Whether this detection is wake, sleep, or hibernate.
    pub kind: PhraseKind,
    /// Normalized phrase that matched.
    pub phrase: String,
    /// Confidence or trigger threshold score associated with the match.
    pub score: f32,
}

/// Error returned when configuring or initializing a KWS detector.
#[derive(Debug, thiserror::Error)]
pub enum KwsError {
    /// A configured phrase failed validation.
    #[error("invalid phrase: {0}")]
    InvalidPhrase(#[from] PhraseError),
    /// Configured trigger threshold or boosting score violated strict bounds.
    #[error("invalid KWS threshold: {0}")]
    InvalidThreshold(#[from] ThresholdError),
    /// No wake, sleep, or hibernate phrases were configured.
    #[error("phrase set must contain at least one phrase")]
    EmptyPhraseSet,
    /// Required KWS model directory or artifact was not found.
    #[error("KWS model missing '{missing}' in {dir}")]
    ModelNotFound {
        /// Searched model directory.
        dir: PathBuf,
        /// Missing file or directory description.
        missing: &'static str,
    },
    /// Failed to read `tokens.txt` from disk.
    #[error("failed to read KWS token table {path}: {source}")]
    TokensLoadFailed {
        /// Path to `tokens.txt`.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// `tokens.txt` contained no usable BPE token entries.
    #[error("KWS token table is empty: {0}")]
    EmptyTokenTable(PathBuf),
    /// Failed to read `bpe.model` from disk.
    #[error("failed to read KWS SentencePiece model {path}: {source}")]
    BpeModelLoadFailed {
        /// Path to `bpe.model`.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// `bpe.model` was empty, corrupt, or contained no usable token pieces.
    #[error("invalid KWS SentencePiece bpe.model: {detail}")]
    InvalidBpeModel {
        /// Human-readable parse or validation error.
        detail: String,
    },
    /// A phrase could not be encoded with the model's BPE vocabulary.
    #[error("failed to BPE-encode KWS phrase '{phrase}'")]
    BpeEncodeFailed {
        /// Offending phrase.
        phrase: String,
    },
    /// `sherpa-onnx` failed to initialize the keyword spotter session.
    #[error("failed to initialize sherpa-onnx KeywordSpotter from {0}")]
    EngineInitFailed(PathBuf),
}

impl PartialEq for KwsError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::InvalidPhrase(a), Self::InvalidPhrase(b)) => a == b,
            (Self::InvalidThreshold(a), Self::InvalidThreshold(b)) => a == b,
            (Self::EmptyPhraseSet, Self::EmptyPhraseSet) => true,
            (
                Self::ModelNotFound {
                    dir: d1,
                    missing: m1,
                },
                Self::ModelNotFound {
                    dir: d2,
                    missing: m2,
                },
            ) => d1 == d2 && m1 == m2,
            (Self::EmptyTokenTable(a), Self::EmptyTokenTable(b))
            | (Self::EngineInitFailed(a), Self::EngineInitFailed(b)) => a == b,
            (Self::BpeEncodeFailed { phrase: p1 }, Self::BpeEncodeFailed { phrase: p2 }) => {
                p1 == p2
            }
            (
                Self::TokensLoadFailed {
                    path: p1,
                    source: s1,
                },
                Self::TokensLoadFailed {
                    path: p2,
                    source: s2,
                },
            )
            | (
                Self::BpeModelLoadFailed {
                    path: p1,
                    source: s1,
                },
                Self::BpeModelLoadFailed {
                    path: p2,
                    source: s2,
                },
            ) => p1 == p2 && s1.kind() == s2.kind(),
            (Self::InvalidBpeModel { detail: d1 }, Self::InvalidBpeModel { detail: d2 }) => {
                d1 == d2
            }
            _ => false,
        }
    }
}

/// Scores 16 kHz mono 16-bit PCM capture windows for configured wake, sleep,
/// and hibernate phrases.
pub trait WakeDetector {
    /// Feed one window of 16-bit mono 16 kHz PCM samples.
    #[must_use]
    fn push_samples(&mut self, samples: &[i16]) -> PhraseHit;

    /// Feed one window and return structured [`PhraseDetection`] metadata when
    /// a configured phrase matches.
    #[must_use]
    fn push_samples_detected(&mut self, samples: &[i16]) -> Option<PhraseDetection> {
        let hit = self.push_samples(samples);
        PhraseKind::from_hit(hit).map(|kind| PhraseDetection {
            kind,
            phrase: String::new(),
            score: 1.0,
        })
    }

    /// Reset any accumulated online acoustic stream state (invoked cleanly by
    /// [`SleepGate`] on VAD hangover expiry).
    fn reset_stream(&mut self) {}
}

impl WakeDetector for Box<dyn WakeDetector + Send> {
    fn push_samples(&mut self, samples: &[i16]) -> PhraseHit {
        (**self).push_samples(samples)
    }

    fn push_samples_detected(&mut self, samples: &[i16]) -> Option<PhraseDetection> {
        (**self).push_samples_detected(samples)
    }

    fn reset_stream(&mut self) {
        (**self).reset_stream();
    }
}

/// Detector that never matches. Stand-in when no local KWS model is loaded.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NullDetector;

impl WakeDetector for NullDetector {
    #[allow(clippy::unused_self)]
    fn push_samples(&mut self, _samples: &[i16]) -> PhraseHit {
        PhraseHit::None
    }
}

/// Deterministic test double for [`WakeDetector`].
///
/// Records every pushed audio slice and every [`WakeDetector::reset_stream`]
/// call, while optionally emitting a scripted queue of [`PhraseDetection`]s.
#[derive(Debug, Default, Clone)]
pub struct MockWakeDetector {
    pushed_frames: Vec<Vec<i16>>,
    reset_count: usize,
    detections: VecDeque<Option<PhraseDetection>>,
}

impl MockWakeDetector {
    /// Create a silent recording mock.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a mock yielding `detections` in push order.
    #[must_use]
    pub fn with_detections(detections: impl IntoIterator<Item = Option<PhraseDetection>>) -> Self {
        Self {
            pushed_frames: Vec::new(),
            reset_count: 0,
            detections: detections.into_iter().collect(),
        }
    }

    /// Queue an additional detection result for a future push.
    pub fn queue_detection(&mut self, detection: Option<PhraseDetection>) {
        self.detections.push_back(detection);
    }

    /// All sample slices received via [`WakeDetector::push_samples`] or
    /// [`WakeDetector::push_samples_detected`], in exact chronological order.
    #[must_use]
    pub fn pushed_frames(&self) -> &[Vec<i16>] {
        &self.pushed_frames
    }

    /// Total PCM samples pushed so far.
    #[must_use]
    pub fn total_pushed_samples(&self) -> usize {
        self.pushed_frames.iter().map(Vec::len).sum()
    }

    /// Total number of times [`WakeDetector::reset_stream`] was called.
    #[must_use]
    pub const fn reset_count(&self) -> usize {
        self.reset_count
    }
}

impl WakeDetector for MockWakeDetector {
    fn push_samples(&mut self, samples: &[i16]) -> PhraseHit {
        self.push_samples_detected(samples)
            .map_or(PhraseHit::None, |det| det.kind.to_hit())
    }

    fn push_samples_detected(&mut self, samples: &[i16]) -> Option<PhraseDetection> {
        self.pushed_frames.push(samples.to_vec());
        self.detections.pop_front().flatten()
    }

    fn reset_stream(&mut self) {
        self.reset_count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MockWakeDetector, NullDetector, PhraseDetection, PhraseHit, PhraseKind, WakeDetector,
    };

    #[test]
    fn null_detector_never_matches() {
        let mut detector = NullDetector;
        assert_eq!(detector.push_samples(&[]), PhraseHit::None);
        assert_eq!(detector.push_samples(&[0, 1, -1]), PhraseHit::None);
        assert!(detector.push_samples_detected(&[0; 160]).is_none());
        detector.reset_stream();
    }

    #[test]
    fn phrase_hit_and_kind_conversions_are_consistent() {
        assert_eq!(PhraseHit::None.as_str(), "none");
        assert_eq!(PhraseHit::Wake.to_string(), "wake");
        assert_eq!(PhraseHit::Sleep.to_string(), "sleep");
        assert_eq!(PhraseHit::Hibernate.to_string(), "hibernate");

        assert_eq!(PhraseKind::from_hit(PhraseHit::None), None);
        assert_eq!(
            PhraseKind::from_hit(PhraseHit::Wake),
            Some(PhraseKind::Wake)
        );
        assert_eq!(PhraseHit::from(PhraseKind::Sleep), PhraseHit::Sleep);
        assert_eq!(PhraseKind::Hibernate.to_string(), "hibernate");
    }

    #[test]
    fn mock_wake_detector_records_frames_detections_and_resets() {
        let det = PhraseDetection {
            kind: PhraseKind::Wake,
            phrase: "hey softwake".to_owned(),
            score: 0.4,
        };
        let mut mock = MockWakeDetector::with_detections([None, Some(det.clone())]);
        assert!(mock.push_samples_detected(&[1, 2]).is_none());
        assert_eq!(mock.push_samples_detected(&[3, 4]), Some(det));
        assert_eq!(mock.pushed_frames(), &[vec![1, 2], vec![3, 4]]);
        assert_eq!(mock.total_pushed_samples(), 4);

        mock.reset_stream();
        assert_eq!(mock.reset_count(), 1);
    }
}
