//! Local speech-to-text boundary (`SttEngine`), CI-safe [`MockStt`], and
//! `sherpa-onnx` Moonshine / Parakeet TDT implementation (`sherpa-local`).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use crate::traits::{CancelToken, VoiceError};

/// Speech-to-text engine operating on one finalized awake utterance (`16 kHz` mono `f32`).
pub trait SttEngine {
    /// Transcribe `pcm_16khz` into trimmed text, honoring `cancel`.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::Cancelled`] if `cancel` triggers, or [`VoiceError::Stt`]
    /// on decoder failure.
    fn transcribe(&mut self, pcm_16khz: &[f32], cancel: &CancelToken)
    -> Result<String, VoiceError>;
}

/// Supported local `sherpa-onnx` offline STT model architectures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttModelKind {
    /// Moonshine v1 (4-file) or Moonshine v2 (2-file) int8 ONNX — fast CPU default (~100-200 ms).
    Moonshine {
        /// Optional preprocessor ONNX (Moonshine v1).
        preprocessor: Option<PathBuf>,
        /// Encoder ONNX file.
        encoder: PathBuf,
        /// Optional uncached decoder ONNX (Moonshine v1).
        uncached_decoder: Option<PathBuf>,
        /// Optional cached decoder ONNX (Moonshine v1).
        cached_decoder: Option<PathBuf>,
        /// Optional merged decoder ONNX (Moonshine v2).
        merged_decoder: Option<PathBuf>,
        /// Token vocabulary file (`tokens.txt`).
        tokens: PathBuf,
    },
    /// NVIDIA Parakeet TDT int8 `NeMo` transducer — SOTA English CPU accuracy.
    ParakeetTdt {
        /// Encoder ONNX file (`encoder.int8.onnx`).
        encoder: PathBuf,
        /// Decoder ONNX file (`decoder.int8.onnx`).
        decoder: PathBuf,
        /// Joiner ONNX file (`joiner.int8.onnx`).
        joiner: PathBuf,
        /// Token vocabulary file (`tokens.txt`).
        tokens: PathBuf,
    },
}

impl SttModelKind {
    /// Standard Moonshine v1 (Tiny or Base int8) layout inside `model_dir`.
    #[must_use]
    pub fn moonshine_v1_in_dir(model_dir: &Path) -> Self {
        Self::Moonshine {
            preprocessor: Some(model_dir.join("preprocess.onnx")),
            encoder: model_dir.join("encode.int8.onnx"),
            uncached_decoder: Some(model_dir.join("uncached_decode.int8.onnx")),
            cached_decoder: Some(model_dir.join("cached_decode.int8.onnx")),
            merged_decoder: None,
            tokens: model_dir.join("tokens.txt"),
        }
    }

    /// Standard Moonshine v2 (2-file encoder + merged decoder) layout inside `model_dir`.
    #[must_use]
    pub fn moonshine_v2_in_dir(model_dir: &Path) -> Self {
        Self::Moonshine {
            preprocessor: None,
            encoder: model_dir.join("encoder_model.ort"),
            uncached_decoder: None,
            cached_decoder: None,
            merged_decoder: Some(model_dir.join("decoder_model_merged.ort")),
            tokens: model_dir.join("tokens.txt"),
        }
    }

    /// Standard Parakeet TDT int8 layout inside `model_dir`.
    #[must_use]
    pub fn parakeet_tdt_in_dir(model_dir: &Path) -> Self {
        Self::ParakeetTdt {
            encoder: model_dir.join("encoder.int8.onnx"),
            decoder: model_dir.join("decoder.int8.onnx"),
            joiner: model_dir.join("joiner.int8.onnx"),
            tokens: model_dir.join("tokens.txt"),
        }
    }

    /// Verify all configured model files exist on disk before initializing `sherpa-onnx`.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::ModelMissing`] for the first missing required file.
    pub fn validate_files(&self) -> Result<(), VoiceError> {
        let mut required: Vec<(&str, &Path)> = Vec::new();
        match self {
            Self::Moonshine {
                preprocessor,
                encoder,
                uncached_decoder,
                cached_decoder,
                merged_decoder,
                tokens,
            } => {
                required.push(("Moonshine encoder", encoder));
                required.push(("Moonshine tokens", tokens));
                if let Some(p) = preprocessor {
                    required.push(("Moonshine preprocessor", p));
                }
                if let Some(p) = uncached_decoder {
                    required.push(("Moonshine uncached decoder", p));
                }
                if let Some(p) = cached_decoder {
                    required.push(("Moonshine cached decoder", p));
                }
                if let Some(p) = merged_decoder {
                    required.push(("Moonshine merged decoder", p));
                }
            }
            Self::ParakeetTdt {
                encoder,
                decoder,
                joiner,
                tokens,
            } => {
                required.push(("Parakeet TDT encoder", encoder));
                required.push(("Parakeet TDT decoder", decoder));
                required.push(("Parakeet TDT joiner", joiner));
                required.push(("Parakeet TDT tokens", tokens));
            }
        }

        for (label, path) in required {
            if !path.is_file() {
                return Err(VoiceError::ModelMissing {
                    path: path.to_path_buf(),
                    detail: format!("{label} file not found"),
                });
            }
        }
        Ok(())
    }
}

/// Configuration for local `sherpa-onnx` STT (`SherpaStt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SherpaSttConfig {
    /// Model architecture and weight file paths.
    pub model: SttModelKind,
    /// ONNX Runtime execution provider (default `"cpu"`).
    pub provider: String,
    /// CPU thread count (default `2`).
    pub num_threads: i32,
}

impl SherpaSttConfig {
    /// Create a CPU-default (`provider = "cpu"`, `num_threads = 2`) config for `model`.
    #[must_use]
    pub fn new(model: SttModelKind) -> Self {
        Self {
            model,
            provider: "cpu".to_owned(),
            num_threads: 2,
        }
    }
}

/// CI-safe mock [`SttEngine`] returning scripted transcripts without touching hardware or ONNX.
#[derive(Debug, Default, Clone)]
pub struct MockStt {
    queued: VecDeque<String>,
    fallback: Option<String>,
    received_lengths: Vec<usize>,
}

impl MockStt {
    /// Create a mock returning a single fixed transcript on every call.
    #[must_use]
    pub fn with_fixed(transcript: impl Into<String>) -> Self {
        Self {
            queued: VecDeque::new(),
            fallback: Some(transcript.into()),
            received_lengths: Vec::new(),
        }
    }

    /// Create a mock yielding a sequence of scripted transcripts in FIFO order.
    #[must_use]
    pub fn from_transcripts<I, S>(transcripts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            queued: transcripts.into_iter().map(Into::into).collect(),
            fallback: None,
            received_lengths: Vec::new(),
        }
    }

    /// Enqueue an additional transcript to return on a future call.
    pub fn push_transcript(&mut self, transcript: impl Into<String>) {
        self.queued.push_back(transcript.into());
    }

    /// Sample counts passed to each [`SttEngine::transcribe`] invocation.
    #[must_use]
    pub fn received_lengths(&self) -> &[usize] {
        &self.received_lengths
    }
}

impl SttEngine for MockStt {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        self.received_lengths.push(pcm_16khz.len());
        let raw = self
            .queued
            .pop_front()
            .or_else(|| self.fallback.clone())
            .unwrap_or_default();
        cancel.check()?;
        Ok(raw.trim().to_owned())
    }
}

#[cfg(feature = "sherpa-local")]
mod sherpa {
    use std::path::Path;

    use sherpa_onnx::{
        OfflineMoonshineModelConfig, OfflineRecognizer, OfflineRecognizerConfig,
        OfflineTransducerModelConfig,
    };

    use crate::stt::{SherpaSttConfig, SttEngine, SttModelKind};
    use crate::traits::{CancelToken, VOICE_SAMPLE_RATE_HZ, VoiceError};

    fn path_string(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    /// Local CPU speech-to-text powered by `sherpa-onnx` (Moonshine or Parakeet TDT).
    pub struct SherpaStt {
        recognizer: OfflineRecognizer,
    }

    impl SherpaStt {
        /// Create a new `sherpa-onnx` offline recognizer from `config`.
        ///
        /// # Errors
        ///
        /// Returns [`VoiceError::ModelMissing`] if any weight file is absent, or
        /// [`VoiceError::Stt`] if `sherpa-onnx` fails to initialize.
        pub fn new(config: &SherpaSttConfig) -> Result<Self, VoiceError> {
            config.model.validate_files()?;

            let mut rec_cfg = OfflineRecognizerConfig::default();
            rec_cfg.feat_config.sample_rate = i32::try_from(VOICE_SAMPLE_RATE_HZ).unwrap_or(16_000);
            rec_cfg.feat_config.feature_dim = 80;
            rec_cfg.model_config.provider = Some(config.provider.clone());
            rec_cfg.model_config.num_threads = config.num_threads.max(1);
            rec_cfg.decoding_method = Some("greedy_search".to_owned());

            match &config.model {
                SttModelKind::Moonshine {
                    preprocessor,
                    encoder,
                    uncached_decoder,
                    cached_decoder,
                    merged_decoder,
                    tokens,
                } => {
                    rec_cfg.model_config.moonshine = OfflineMoonshineModelConfig {
                        preprocessor: preprocessor.as_deref().map(path_string),
                        encoder: Some(path_string(encoder)),
                        uncached_decoder: uncached_decoder.as_deref().map(path_string),
                        cached_decoder: cached_decoder.as_deref().map(path_string),
                        merged_decoder: merged_decoder.as_deref().map(path_string),
                    };
                    rec_cfg.model_config.tokens = Some(path_string(tokens));
                }
                SttModelKind::ParakeetTdt {
                    encoder,
                    decoder,
                    joiner,
                    tokens,
                } => {
                    rec_cfg.model_config.transducer = OfflineTransducerModelConfig {
                        encoder: Some(path_string(encoder)),
                        decoder: Some(path_string(decoder)),
                        joiner: Some(path_string(joiner)),
                    };
                    rec_cfg.model_config.tokens = Some(path_string(tokens));
                    rec_cfg.model_config.model_type = Some("nemo_transducer".to_owned());
                }
            }

            let recognizer = OfflineRecognizer::create(&rec_cfg).ok_or_else(|| {
                VoiceError::Stt(
                    "sherpa-onnx failed to initialize offline STT recognizer".to_owned(),
                )
            })?;
            Ok(Self { recognizer })
        }
    }

    impl SttEngine for SherpaStt {
        fn transcribe(
            &mut self,
            pcm_16khz: &[f32],
            cancel: &CancelToken,
        ) -> Result<String, VoiceError> {
            cancel.check()?;
            if pcm_16khz.is_empty() {
                return Ok(String::new());
            }

            let stream = self.recognizer.create_stream();
            let sample_rate = i32::try_from(VOICE_SAMPLE_RATE_HZ).unwrap_or(16_000);
            stream.accept_waveform(sample_rate, pcm_16khz);
            self.recognizer.decode(&stream);

            cancel.check()?;

            let text = stream
                .get_result()
                .map(|result| result.text.trim().to_owned())
                .unwrap_or_default();
            Ok(text)
        }
    }
}

#[cfg(feature = "sherpa-local")]
pub use sherpa::SherpaStt;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{MockStt, SherpaSttConfig, SttEngine, SttModelKind};
    use crate::traits::{CancelToken, VoiceError};

    #[test]
    fn mock_stt_trims_and_honors_cancellation() {
        let mut stt = MockStt::from_transcripts(["  hello softwake  ", "second turn"]);
        let cancel = CancelToken::new();

        let first = stt.transcribe(&[0.0; 320], &cancel).expect("first");
        assert_eq!(first, "hello softwake");
        assert_eq!(stt.received_lengths(), &[320]);

        cancel.cancel();
        let err = stt.transcribe(&[0.0; 160], &cancel).expect_err("cancelled");
        assert!(matches!(err, VoiceError::Cancelled));
    }

    #[test]
    fn stt_config_defaults_and_file_validation() {
        let missing = SttModelKind::moonshine_v1_in_dir(Path::new("/nonexistent/softwake-asr"));
        let cfg = SherpaSttConfig::new(missing);
        assert_eq!(cfg.provider, "cpu");
        assert_eq!(cfg.num_threads, 2);
        assert!(matches!(
            cfg.model.validate_files(),
            Err(VoiceError::ModelMissing { .. })
        ));

        let parakeet =
            SttModelKind::parakeet_tdt_in_dir(Path::new("/nonexistent/softwake-parakeet"));
        assert!(matches!(
            parakeet.validate_files(),
            Err(VoiceError::ModelMissing { .. })
        ));
    }
}
