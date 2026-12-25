//! Local streaming text-to-speech boundary (`TtsEngine`), pure-Rust 16 kHz
//! resampler, CI-safe [`MockTts`], and `sherpa-onnx` Kokoro-82M implementation
//! (`sherpa-local`).

use std::f32::consts::PI;
use std::path::{Path, PathBuf};

use crate::traits::{CancelToken, VOICE_SAMPLE_RATE_HZ, VoiceError};

/// Target mono PCM sample rate emitted by [`TtsEngine`] (16 kHz).
pub const TTS_OUTPUT_SAMPLE_RATE_HZ: u32 = VOICE_SAMPLE_RATE_HZ;

/// Streaming text-to-speech engine emitting 16 kHz mono `f32` PCM chunks.
pub trait TtsEngine {
    /// Synthesize `text` into 16 kHz mono `f32` PCM chunks, invoking `on_chunk`
    /// incrementally and aborting immediately if `cancel` is triggered.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::Cancelled`] on cancellation, [`VoiceError::Tts`] on
    /// synthesis failure, or any error propagated from `on_chunk`.
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError>;
}

/// Configuration for local Kokoro-82M TTS via `sherpa-onnx` (`SherpaKokoroTts`).
#[derive(Debug, Clone, PartialEq)]
pub struct KokoroTtsConfig {
    /// Kokoro ONNX model (`model.onnx`).
    pub model: PathBuf,
    /// Speaker embeddings binary (`voices.bin`).
    pub voices: PathBuf,
    /// Phoneme/token vocabulary (`tokens.txt`).
    pub tokens: PathBuf,
    /// `espeak-ng-data` directory.
    pub data_dir: PathBuf,
    /// Optional jieba/multilingual dictionary directory (`dict`).
    pub dict_dir: Option<PathBuf>,
    /// Optional pronunciation lexicon file.
    pub lexicon: Option<PathBuf>,
    /// Optional language code (e.g. `"en"`).
    pub lang: Option<String>,
    /// Kokoro speaker ID (default `0`).
    pub speaker_id: i32,
    /// Speech rate multiplier (default `1.0`).
    pub speed: f32,
    /// ONNX Runtime CPU thread count (default `2`).
    pub num_threads: i32,
    /// ONNX Runtime execution provider (default `"cpu"`).
    pub provider: String,
    /// Number of 16 kHz samples delivered per `on_chunk` callback (default `1_600` = 100 ms).
    pub chunk_samples_16khz: usize,
}

impl KokoroTtsConfig {
    /// Standard `kokoro-en-v0_19` layout inside `model_dir`.
    #[must_use]
    pub fn en_v0_19_in_dir(model_dir: &Path) -> Self {
        Self {
            model: model_dir.join("model.onnx"),
            voices: model_dir.join("voices.bin"),
            tokens: model_dir.join("tokens.txt"),
            data_dir: model_dir.join("espeak-ng-data"),
            dict_dir: None,
            lexicon: None,
            lang: None,
            speaker_id: 0,
            speed: 1.0,
            num_threads: 2,
            provider: "cpu".to_owned(),
            chunk_samples_16khz: 1_600,
        }
    }

    /// Standard `kokoro-multi-lang-v1_0` layout inside `model_dir`.
    #[must_use]
    pub fn multi_lang_in_dir(model_dir: &Path) -> Self {
        let dict = model_dir.join("dict");
        Self {
            model: model_dir.join("model.onnx"),
            voices: model_dir.join("voices.bin"),
            tokens: model_dir.join("tokens.txt"),
            data_dir: model_dir.join("espeak-ng-data"),
            dict_dir: dict.is_dir().then_some(dict),
            lexicon: None,
            lang: Some("en".to_owned()),
            speaker_id: 0,
            speed: 1.0,
            num_threads: 2,
            provider: "cpu".to_owned(),
            chunk_samples_16khz: 1_600,
        }
    }

    /// Validate that all required Kokoro assets exist on disk.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::ModelMissing`] for the first absent required asset.
    pub fn validate_files(&self) -> Result<(), VoiceError> {
        for (label, path, is_dir) in [
            ("Kokoro model", self.model.as_path(), false),
            ("Kokoro voices", self.voices.as_path(), false),
            ("Kokoro tokens", self.tokens.as_path(), false),
            ("Kokoro espeak-ng-data", self.data_dir.as_path(), true),
        ] {
            let exists = if is_dir {
                path.is_dir()
            } else {
                path.is_file()
            };
            if !exists {
                return Err(VoiceError::ModelMissing {
                    path: path.to_path_buf(),
                    detail: format!("{label} not found"),
                });
            }
        }
        Ok(())
    }
}

/// Resample mono `f32` PCM from `src_sample_rate` (e.g. Kokoro's native 24 kHz)
/// to 16 kHz mono using a pure-Rust Lanczos-4 windowed-sinc filter.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]
pub fn resample_to_16khz(samples: &[f32], src_sample_rate: u32) -> Vec<f32> {
    const KERNEL_RADIUS: isize = 4;

    if samples.is_empty() || src_sample_rate == 0 {
        return Vec::new();
    }
    if src_sample_rate == TTS_OUTPUT_SAMPLE_RATE_HZ {
        return samples.to_vec();
    }

    let ratio = f64::from(TTS_OUTPUT_SAMPLE_RATE_HZ) / f64::from(src_sample_rate);
    let out_len = ((samples.len() as f64) * ratio).round().max(1.0) as usize;
    let mut output = Vec::with_capacity(out_len);

    // Anti-aliasing lowpass cutoff when downsampling (e.g. 24 kHz -> 16 kHz).
    let cutoff = ratio.min(1.0);
    let inv_ratio = 1.0 / ratio;
    let src_len = samples.len() as isize;

    for out_idx in 0..out_len {
        let src_pos = (out_idx as f64) * inv_ratio;
        let center = src_pos.floor() as isize;

        let mut acc = 0.0f64;
        let mut weight_sum = 0.0f64;

        for offset in -KERNEL_RADIUS..=KERNEL_RADIUS {
            let src_idx = center + offset;
            if src_idx < 0 || src_idx >= src_len {
                continue;
            }
            let x = (src_pos - (src_idx as f64)) * cutoff;
            let w = lanczos_kernel(x, KERNEL_RADIUS as f64);
            acc += f64::from(samples[src_idx as usize]) * w;
            weight_sum += w;
        }

        let sample = if weight_sum.abs() > 1e-12 {
            (acc / weight_sum) as f32
        } else {
            0.0
        };
        output.push(sample.clamp(-1.0, 1.0));
    }

    output
}

fn lanczos_kernel(x: f64, radius: f64) -> f64 {
    let abs_x = x.abs();
    if abs_x >= radius {
        return 0.0;
    }
    if abs_x < 1e-12 {
        return 1.0;
    }
    let pi_x = f64::from(PI) * x;
    let sinc_x = pi_x.sin() / pi_x;
    let pi_x_over_a = pi_x / radius;
    let window = pi_x_over_a.sin() / pi_x_over_a;
    sinc_x * window
}

/// Strip interior NUL (`\0`) bytes and trim surrounding whitespace before
/// passing text to C-FFI TTS backends (`sherpa-onnx` uses `CString::new().unwrap()`).
#[must_use]
pub(crate) fn sanitize_tts_text(text: &str) -> String {
    if text.contains('\0') {
        text.replace('\0', "").trim().to_owned()
    } else {
        text.trim().to_owned()
    }
}

/// CI-safe mock [`TtsEngine`] that records spoken text chunks and emits deterministic 16 kHz PCM.
#[derive(Debug, Clone)]
pub struct MockTts {
    spoken: Vec<String>,
    chunks_per_utterance: usize,
    chunk_samples: usize,
}

impl Default for MockTts {
    fn default() -> Self {
        Self::new(2, 160)
    }
}

impl MockTts {
    /// Create a mock TTS emitting `chunks_per_utterance` chunks of `chunk_samples` each.
    #[must_use]
    pub const fn new(chunks_per_utterance: usize, chunk_samples: usize) -> Self {
        Self {
            spoken: Vec::new(),
            chunks_per_utterance,
            chunk_samples,
        }
    }

    /// Text utterances passed to [`TtsEngine::synthesize_16khz`], in order.
    #[must_use]
    pub fn spoken(&self) -> &[String] {
        &self.spoken
    }

    /// Clear recorded utterances.
    pub fn clear(&mut self) {
        self.spoken.clear();
    }
}

impl TtsEngine for MockTts {
    #[allow(clippy::cast_precision_loss)]
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        cancel.check()?;
        let cleaned = sanitize_tts_text(text);
        if cleaned.is_empty() {
            return Ok(());
        }
        self.spoken.push(cleaned);

        let total_chunks = self.chunks_per_utterance.max(1);
        let chunk_len = self.chunk_samples.max(1);

        for chunk_idx in 0..total_chunks {
            cancel.check()?;
            let mut pcm = Vec::with_capacity(chunk_len);
            for i in 0..chunk_len {
                let sample_idx = (chunk_idx * chunk_len + i) as f32;
                let s = 0.25 * (2.0 * PI * 440.0 * sample_idx / 16_000.0).sin();
                pcm.push(s);
            }
            on_chunk(&pcm)?;
        }
        Ok(())
    }
}

#[cfg(feature = "sherpa-local")]
mod sherpa {
    use std::path::Path;

    use sherpa_onnx::{
        GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsKokoroModelConfig,
        OfflineTtsModelConfig,
    };

    use crate::traits::{CancelToken, VoiceError};
    use crate::tts::{KokoroTtsConfig, TtsEngine, resample_to_16khz, sanitize_tts_text};

    fn path_string(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    /// Local Kokoro-82M streaming TTS powered by `sherpa-onnx` on CPU.
    ///
    /// Resamples Kokoro's native sample rate (typically 24 kHz) down to 16 kHz
    /// mono PCM and streams chunks into the caller's callback while checking
    /// cancellation between chunks.
    pub struct SherpaKokoroTts {
        tts: OfflineTts,
        config: KokoroTtsConfig,
        native_sample_rate: u32,
    }

    impl SherpaKokoroTts {
        /// Load Kokoro-82M weights from `config`.
        ///
        /// # Errors
        ///
        /// Returns [`VoiceError::ModelMissing`] if required assets are absent, or
        /// [`VoiceError::Tts`] if `sherpa-onnx` fails to initialize.
        pub fn new(config: KokoroTtsConfig) -> Result<Self, VoiceError> {
            config.validate_files()?;

            let tts_cfg = OfflineTtsConfig {
                model: OfflineTtsModelConfig {
                    kokoro: OfflineTtsKokoroModelConfig {
                        model: Some(path_string(&config.model)),
                        voices: Some(path_string(&config.voices)),
                        tokens: Some(path_string(&config.tokens)),
                        data_dir: Some(path_string(&config.data_dir)),
                        length_scale: 1.0,
                        dict_dir: config.dict_dir.as_deref().map(path_string),
                        lexicon: config.lexicon.as_deref().map(path_string),
                        lang: config.lang.clone(),
                    },
                    num_threads: config.num_threads.max(1),
                    debug: false,
                    provider: Some(config.provider.clone()),
                    ..OfflineTtsModelConfig::default()
                },
                max_num_sentences: 1,
                silence_scale: 0.2,
                ..OfflineTtsConfig::default()
            };

            let tts = OfflineTts::create(&tts_cfg).ok_or_else(|| {
                VoiceError::Tts("sherpa-onnx failed to initialize Kokoro-82M TTS".to_owned())
            })?;
            let native_sample_rate = u32::try_from(tts.sample_rate()).unwrap_or(24_000);

            Ok(Self {
                tts,
                config,
                native_sample_rate,
            })
        }

        /// Native output sample rate reported by the loaded Kokoro model (typically 24 kHz).
        #[must_use]
        pub const fn native_sample_rate(&self) -> u32 {
            self.native_sample_rate
        }
    }

    impl TtsEngine for SherpaKokoroTts {
        fn synthesize_16khz(
            &mut self,
            text: &str,
            cancel: &CancelToken,
            on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
        ) -> Result<(), VoiceError> {
            cancel.check()?;
            let cleaned = sanitize_tts_text(text);
            if cleaned.is_empty() {
                return Ok(());
            }

            let gen_cfg = GenerationConfig {
                sid: self.config.speaker_id,
                speed: self.config.speed,
                ..GenerationConfig::default()
            };

            let cancel_cb = cancel.clone();
            let audio = self
                .tts
                .generate_with_config(
                    &cleaned,
                    &gen_cfg,
                    Some(move |_samples: &[f32], _progress: f32| !cancel_cb.is_cancelled()),
                )
                .ok_or_else(|| {
                    if cancel.is_cancelled() {
                        VoiceError::Cancelled
                    } else {
                        VoiceError::Tts("Kokoro-82M synthesis returned no audio".to_owned())
                    }
                })?;

            cancel.check()?;

            let sample_rate = u32::try_from(audio.sample_rate()).unwrap_or(self.native_sample_rate);
            let pcm_16k = resample_to_16khz(audio.samples(), sample_rate);
            let chunk_size = self.config.chunk_samples_16khz.max(160);

            for slice in pcm_16k.chunks(chunk_size) {
                cancel.check()?;
                on_chunk(slice)?;
            }

            Ok(())
        }
    }
}

#[cfg(feature = "sherpa-local")]
pub use sherpa::SherpaKokoroTts;

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;
    use std::ffi::CString;
    use std::path::Path;

    use super::{KokoroTtsConfig, MockTts, TtsEngine, resample_to_16khz, sanitize_tts_text};
    use crate::traits::{CancelToken, VoiceError};

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn resample_24khz_to_16khz_preserves_duration_and_signal_integrity() {
        // 0.25 seconds of 440 Hz sine at 24 kHz (6_000 samples) -> 4_000 samples at 16 kHz.
        let src: Vec<f32> = (0..6_000)
            .map(|i| 0.5 * (2.0 * PI * 440.0 * (i as f32) / 24_000.0).sin())
            .collect();
        let dst = resample_to_16khz(&src, 24_000);
        assert_eq!(dst.len(), 4_000);
        assert!(dst.iter().all(|s| s.is_finite() && s.abs() <= 1.0));

        // Verify interior samples match a reference 440 Hz sine at 16 kHz closely.
        let max_err = (200..3_800)
            .map(|i| {
                let expected = 0.5 * (2.0 * PI * 440.0 * (i as f32) / 16_000.0).sin();
                (dst[i] - expected).abs()
            })
            .fold(0.0f32, f32::max);
        assert!(max_err < 0.02, "unexpected resampling error: {max_err}");
    }

    #[test]
    fn mock_tts_streams_chunks_and_aborts_mid_utterance_on_cancel() {
        let mut tts = MockTts::new(4, 160);
        let cancel = CancelToken::new();
        let cancel_in_cb = cancel.clone();
        let mut chunks_seen = 0usize;

        let err = tts
            .synthesize_16khz("Testing barge-in.", &cancel, &mut |pcm| {
                assert_eq!(pcm.len(), 160);
                chunks_seen += 1;
                if chunks_seen == 2 {
                    cancel_in_cb.cancel();
                }
                Ok(())
            })
            .expect_err("should cancel mid-TTS");

        assert!(matches!(err, VoiceError::Cancelled));
        assert_eq!(chunks_seen, 2);
        assert_eq!(tts.spoken(), &["Testing barge-in.".to_owned()]);
    }

    #[test]
    fn sanitize_tts_text_strips_nul_bytes_for_ffi_safety() {
        let cleaned = sanitize_tts_text("  Hello\0, soft\0wake!\0  ");
        assert_eq!(cleaned, "Hello, softwake!");
        assert!(CString::new(cleaned).is_ok());

        assert_eq!(sanitize_tts_text("\0 \0"), "");

        let mut tts = MockTts::new(1, 160);
        let cancel = CancelToken::new();
        let mut chunks = 0usize;
        tts.synthesize_16khz("\0\0  ", &cancel, &mut |_| {
            chunks += 1;
            Ok(())
        })
        .expect("nul-only input is skipped");
        assert_eq!(chunks, 0);
        assert_eq!(tts.spoken(), Vec::<String>::new());

        tts.synthesize_16khz("Hi\0 there", &cancel, &mut |_| {
            chunks += 1;
            Ok(())
        })
        .expect("embedded nul stripped");
        assert_eq!(chunks, 1);
        assert_eq!(tts.spoken(), &["Hi there".to_owned()]);
    }

    #[test]
    fn kokoro_config_defaults_and_validation() {
        let cfg = KokoroTtsConfig::en_v0_19_in_dir(Path::new("/nonexistent/kokoro"));
        assert_eq!(cfg.provider, "cpu");
        assert_eq!(cfg.num_threads, 2);
        assert_eq!(cfg.speaker_id, 0);
        assert!((cfg.speed - 1.0).abs() < f32::EPSILON);
        assert!(matches!(
            cfg.validate_files(),
            Err(VoiceError::ModelMissing { .. })
        ));
    }
}
