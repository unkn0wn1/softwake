//! Tightened `sherpa-onnx` keyword spotting detector (behind `sherpa-local`).
//!
//! Runs pure CPU ONNX (`provider: "cpu"`, `num_threads: 1`) over a single
//! `OnlineStream` whose lifecycle is owned by [`crate::SleepGate`]:
//! - No loose `#0.05` / `#0.10` per-keyword threshold overrides.
//! - No brittle wall-clock stream resets mid-phrase (`reset_stream()` is called
//!   cleanly on VAD hangover expiry).
//! - Any phrase that fails BPE encoding returns [`KwsError::BpeEncodeFailed`]
//!   rather than being silently dropped.

use std::fs;
use std::path::{Path, PathBuf};

use sherpa_onnx::{
    KeywordSpotter, KeywordSpotterConfig, OnlineModelConfig, OnlineStream,
    OnlineTransducerModelConfig,
};

use crate::bpe::{UnigramModel, build_keywords_buf, parse_token_pieces};
use crate::models::{
    KWS_BPE_MODEL_FILENAME, KWS_DECODER_FILENAME, KWS_ENCODER_FILENAME, KWS_JOINER_FILENAME,
    KWS_TOKENS_FILENAME, kws_model_dir,
};
use crate::phrases::DefaultPhrases;
use crate::thresholds::KwsThresholds;
use crate::{KwsError, PhraseDetection, PhraseHit, SAMPLE_RATE_HZ, WakeDetector};

/// Local CPU `sherpa-onnx` keyword spotter implementing [`WakeDetector`].
pub struct SherpaKwsDetector {
    model_dir: PathBuf,
    phrases: DefaultPhrases,
    thresholds: KwsThresholds,
    spotter: KeywordSpotter,
    stream: OnlineStream,
    f32_scratch: Vec<f32>,
}

impl std::fmt::Debug for SherpaKwsDetector {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SherpaKwsDetector")
            .field("model_dir", &self.model_dir)
            .field("phrases", &self.phrases)
            .field("thresholds", &self.thresholds)
            .finish_non_exhaustive()
    }
}

impl SherpaKwsDetector {
    /// Load a `sherpa-onnx` Zipformer KWS model from `model_dir` with validated
    /// `phrases` and `thresholds`.
    ///
    /// # Errors
    ///
    /// Returns [`KwsError`] when `thresholds` violate the strict floor,
    /// `phrases` is empty, model files or `tokens.txt` are missing, any phrase
    /// fails BPE encoding, or `sherpa-onnx` fails to initialize the spotter.
    pub fn try_new(
        model_dir: impl Into<PathBuf>,
        phrases: DefaultPhrases,
        thresholds: KwsThresholds,
    ) -> Result<Self, KwsError> {
        let thresholds = thresholds.validate()?;
        if phrases.is_empty() {
            return Err(KwsError::EmptyPhraseSet);
        }

        let model_dir = model_dir.into();
        let paths = ModelPaths::discover(&model_dir)?;
        let tokens_text =
            fs::read_to_string(&paths.tokens).map_err(|source| KwsError::TokensLoadFailed {
                path: paths.tokens.clone(),
                source,
            })?;
        let pieces = parse_token_pieces(&tokens_text);
        if pieces.is_empty() {
            return Err(KwsError::EmptyTokenTable(paths.tokens));
        }

        let keywords_buf = if let Some(bpe_path) = &paths.bpe_model {
            let bpe_bytes = fs::read(bpe_path).map_err(|source| KwsError::BpeModelLoadFailed {
                path: bpe_path.clone(),
                source,
            })?;
            let unigram = UnigramModel::from_bytes(&bpe_bytes, &pieces)?;
            tracing::debug!(
                path = %bpe_path.display(),
                vocab_size = unigram.len(),
                "encoding KWS keywords with SentencePiece Unigram Viterbi bpe.model"
            );
            unigram.build_keywords_buf(&phrases)?
        } else {
            tracing::debug!(
                dir = %model_dir.display(),
                "bpe.model absent; falling back to greedy longest-piece BPE encoding"
            );
            build_keywords_buf(&pieces, &phrases)?
        };

        let config = KeywordSpotterConfig {
            model_config: OnlineModelConfig {
                transducer: OnlineTransducerModelConfig {
                    encoder: Some(paths.encoder.to_string_lossy().into_owned()),
                    decoder: Some(paths.decoder.to_string_lossy().into_owned()),
                    joiner: Some(paths.joiner.to_string_lossy().into_owned()),
                },
                tokens: Some(paths.tokens.to_string_lossy().into_owned()),
                num_threads: 1,
                provider: Some("cpu".to_owned()),
                debug: false,
                ..OnlineModelConfig::default()
            },
            keywords_buf: Some(keywords_buf),
            keywords_threshold: thresholds.threshold,
            keywords_score: thresholds.boosting_score,
            ..KeywordSpotterConfig::default()
        };

        let spotter = KeywordSpotter::create(&config)
            .ok_or_else(|| KwsError::EngineInitFailed(model_dir.clone()))?;
        let stream = spotter.create_stream();

        Ok(Self {
            model_dir,
            phrases,
            thresholds,
            spotter,
            stream,
            f32_scratch: Vec::with_capacity(crate::FRAME_SAMPLES),
        })
    }

    /// Validate raw wake/sleep/hibernate phrase iterables and construct a detector.
    ///
    /// # Errors
    ///
    /// Returns [`KwsError`] if any phrase fails [`crate::validate_phrase`] or
    /// model loading / BPE encoding fails.
    pub fn from_raw_phrases<W, S, H, T, U, V>(
        model_dir: impl Into<PathBuf>,
        wake: W,
        sleep: S,
        hibernate: H,
        thresholds: KwsThresholds,
    ) -> Result<Self, KwsError>
    where
        W: IntoIterator<Item = T>,
        S: IntoIterator<Item = U>,
        H: IntoIterator<Item = V>,
        T: AsRef<str>,
        U: AsRef<str>,
        V: AsRef<str>,
    {
        let phrases = DefaultPhrases::from_raw(wake, sleep, hibernate)?;
        Self::try_new(model_dir, phrases, thresholds)
    }

    /// Construct a detector using [`kws_model_dir`], [`DefaultPhrases::default`],
    /// and [`KwsThresholds::default`].
    ///
    /// # Errors
    ///
    /// Returns [`KwsError`] when weights are missing or fail to initialize.
    pub fn with_defaults() -> Result<Self, KwsError> {
        Self::try_new(
            kws_model_dir(),
            DefaultPhrases::default(),
            KwsThresholds::default(),
        )
    }

    /// Default model directory (`<data>/softwake/kws`).
    #[must_use]
    pub fn default_model_dir() -> PathBuf {
        kws_model_dir()
    }

    /// Configured model directory.
    #[must_use]
    pub fn model_dir(&self) -> &Path {
        &self.model_dir
    }

    /// Validated phrase sets loaded into this spotter.
    #[must_use]
    pub const fn phrases(&self) -> &DefaultPhrases {
        &self.phrases
    }

    /// Active validated trigger thresholds.
    #[must_use]
    pub const fn thresholds(&self) -> KwsThresholds {
        self.thresholds
    }

    /// Alias for [`WakeDetector::reset_stream`].
    pub fn rearm(&mut self) {
        self.reset_stream();
    }
}

impl WakeDetector for SherpaKwsDetector {
    fn push_samples(&mut self, samples: &[i16]) -> PhraseHit {
        self.push_samples_detected(samples)
            .map_or(PhraseHit::None, |det| det.kind.to_hit())
    }

    fn push_samples_detected(&mut self, samples: &[i16]) -> Option<PhraseDetection> {
        if samples.is_empty() {
            return None;
        }
        self.f32_scratch.clear();
        self.f32_scratch
            .extend(samples.iter().map(|&s| f32::from(s) / 32_768.0));

        let sample_rate = i32::try_from(SAMPLE_RATE_HZ).unwrap_or(16_000);
        self.stream.accept_waveform(sample_rate, &self.f32_scratch);

        while self.spotter.is_ready(&self.stream) {
            self.spotter.decode(&self.stream);
            if let Some(result) = self.spotter.get_result(&self.stream)
                && !result.keyword.is_empty()
            {
                self.spotter.reset(&self.stream);
                if let Some((kind, phrase)) = self.phrases.match_keyword(&result.keyword) {
                    return Some(PhraseDetection {
                        kind,
                        phrase,
                        // `sherpa-onnx` fires only when a keyword crosses
                        // `keywords_threshold`; it does not expose a per-hit score.
                        score: self.thresholds.threshold,
                    });
                }
            }
        }
        None
    }

    fn reset_stream(&mut self) {
        self.spotter.reset(&self.stream);
    }
}

struct ModelPaths {
    encoder: PathBuf,
    decoder: PathBuf,
    joiner: PathBuf,
    tokens: PathBuf,
    bpe_model: Option<PathBuf>,
}

impl ModelPaths {
    fn discover(model_dir: &Path) -> Result<Self, KwsError> {
        if !model_dir.is_dir() {
            return Err(KwsError::ModelNotFound {
                dir: model_dir.to_path_buf(),
                missing: "model directory",
            });
        }
        let encoder =
            find_model_file(model_dir, "encoder", KWS_ENCODER_FILENAME).ok_or_else(|| {
                KwsError::ModelNotFound {
                    dir: model_dir.to_path_buf(),
                    missing: KWS_ENCODER_FILENAME,
                }
            })?;
        let decoder =
            find_model_file(model_dir, "decoder", KWS_DECODER_FILENAME).ok_or_else(|| {
                KwsError::ModelNotFound {
                    dir: model_dir.to_path_buf(),
                    missing: KWS_DECODER_FILENAME,
                }
            })?;
        let joiner =
            find_model_file(model_dir, "joiner", KWS_JOINER_FILENAME).ok_or_else(|| {
                KwsError::ModelNotFound {
                    dir: model_dir.to_path_buf(),
                    missing: KWS_JOINER_FILENAME,
                }
            })?;
        let tokens = model_dir.join(KWS_TOKENS_FILENAME);
        if !tokens.is_file() {
            return Err(KwsError::ModelNotFound {
                dir: model_dir.to_path_buf(),
                missing: KWS_TOKENS_FILENAME,
            });
        }
        let bpe_model_path = model_dir.join(KWS_BPE_MODEL_FILENAME);
        let bpe_model = bpe_model_path.is_file().then_some(bpe_model_path);
        Ok(Self {
            encoder,
            decoder,
            joiner,
            tokens,
            bpe_model,
        })
    }
}

#[allow(clippy::case_sensitive_file_extension_comparisons)] // Model files ship lowercase .onnx.
fn find_model_file(dir: &Path, prefix: &str, canonical_name: &str) -> Option<PathBuf> {
    let preferred = [
        canonical_name.to_owned(),
        format!("{prefix}.int8.onnx"),
        format!("{prefix}.onnx"),
    ];
    for name in &preferred {
        let path = dir.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut matches: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(prefix) && name.ends_with(".onnx"))
        })
        .collect();
    matches.sort_by_key(|path| {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        (!name.contains("int8"), name.to_owned())
    });
    matches.into_iter().next()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{ModelPaths, SherpaKwsDetector};
    use crate::models::{
        KWS_BPE_MODEL_FILENAME, KWS_DECODER_FILENAME, KWS_ENCODER_FILENAME, KWS_JOINER_FILENAME,
        KWS_TOKENS_FILENAME,
    };
    use crate::{DefaultPhrases, KwsError, KwsThresholds, ThresholdError};

    fn temp_model_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("softwake-sherpa-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn seed_dummy_kws_files(dir: &std::path::Path) {
        fs::write(dir.join(KWS_ENCODER_FILENAME), b"dummy").expect("encoder");
        fs::write(dir.join(KWS_DECODER_FILENAME), b"dummy").expect("decoder");
        fs::write(dir.join(KWS_JOINER_FILENAME), b"dummy").expect("joiner");
        fs::write(
            dir.join(KWS_TOKENS_FILENAME),
            "<blk> 0\n▁HE 1\nY 2\n▁SO 3\nF 4\nT 5\nW 6\nA 7\nKE 8\n",
        )
        .expect("tokens");
    }

    #[test]
    fn rejects_threshold_below_floor_before_loading_models() {
        let bad = KwsThresholds {
            threshold: 0.10,
            boosting_score: 1.5,
        };
        let err =
            SherpaKwsDetector::try_new("/tmp/softwake-kws-missing", DefaultPhrases::default(), bad)
                .expect_err("must reject threshold below 0.25");
        assert!(matches!(
            err,
            KwsError::InvalidThreshold(ThresholdError::BelowFloor { .. })
        ));
    }

    #[test]
    fn reports_missing_model_directory_cleanly() {
        let err = SherpaKwsDetector::try_new(
            "/tmp/softwake-kws-nonexistent-dir",
            DefaultPhrases::default(),
            KwsThresholds::default(),
        )
        .expect_err("missing dir must error");
        assert!(matches!(err, KwsError::ModelNotFound { .. }));
    }

    #[test]
    fn rejects_banned_phrase_in_from_raw_phrases() {
        let err = SherpaKwsDetector::from_raw_phrases(
            "/tmp/softwake-kws-missing",
            ["hi"],
            ["softwake sleep"],
            ["softwake hibernate"],
            KwsThresholds::default(),
        )
        .expect_err("stop-word must be rejected");
        assert!(matches!(err, KwsError::InvalidPhrase(_)));
    }

    #[test]
    fn model_paths_discovers_optional_bpe_model() {
        let dir = temp_model_dir("discover");
        seed_dummy_kws_files(&dir);

        let without = ModelPaths::discover(&dir).expect("discover without bpe.model");
        assert!(without.bpe_model.is_none());

        let bpe_path = dir.join(KWS_BPE_MODEL_FILENAME);
        fs::write(&bpe_path, b"placeholder").expect("write bpe.model");
        let with = ModelPaths::discover(&dir).expect("discover with bpe.model");
        assert_eq!(with.bpe_model, Some(bpe_path));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_bpe_model_returns_error_loudly_instead_of_falling_back() {
        let dir = temp_model_dir("corrupt-bpe");
        seed_dummy_kws_files(&dir);
        fs::write(dir.join(KWS_BPE_MODEL_FILENAME), [0x80_u8; 11]).expect("write corrupt bpe");

        let phrases =
            DefaultPhrases::from_raw(["hey softwake"], Vec::<&str>::new(), Vec::<&str>::new())
                .expect("valid phrase");
        let err = SherpaKwsDetector::try_new(&dir, phrases, KwsThresholds::default())
            .expect_err("corrupt bpe.model must fail loudly");
        assert!(matches!(err, KwsError::InvalidBpeModel { .. }));

        let _ = fs::remove_dir_all(&dir);
    }
}
