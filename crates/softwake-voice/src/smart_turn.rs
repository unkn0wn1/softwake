//! Pipecat Smart Turn v3.2 Whisper 80-bin log-mel feature extractor and
//! optional ONNX Runtime (`ort`) end-of-turn detector.
//!
//! The pure-Rust feature extractor is always compiled (zero `unsafe`, zero
//! native dependencies) and computes the exact `[1, 80, 800]` (`64_000` `f32`)
//! Whisper log-mel spectrogram over the trailing 8 seconds (`128_000` samples
//! at 16 kHz), front-zero-padding shorter utterances and front-truncating
//! longer ones.
//!
//! Enabling the optional `smart-turn` feature exposes [`SmartTurnOnnx`] backed
//! by `ort` (CPU execution provider, `intra_threads = 1`).

use std::f32::consts::PI;
use std::path::{Path, PathBuf};

/// Required ONNX Runtime release version matching `ort = "=2.0.0-rc.10"` (`ORT_API_VERSION = 22`).
pub const ORT_REQUIRED_VERSION: &str = "1.22.0";

/// Platform shared library filename for dynamically loaded ONNX Runtime.
#[must_use]
pub const fn ort_dylib_filename() -> &'static str {
    if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else if cfg!(target_os = "windows") {
        "onnxruntime.dll"
    } else {
        "libonnxruntime.so"
    }
}

/// Canonical Softwake-managed path for the ONNX Runtime v1.22.0 shared library.
#[must_use]
pub fn managed_ort_dylib_path(data_dir: &Path) -> PathBuf {
    data_dir.join("lib").join(ort_dylib_filename())
}

/// Locate a usable ONNX Runtime shared library in strict priority order:
///
/// 1. `ORT_DYLIB_PATH` environment variable (if non-empty and an existing file).
/// 2. `<data_dir>/lib/<filename>` (Softwake-managed v1.22.0 install; takes
///    precedence over older system/distro libraries).
/// 3. `<data_dir>/turn/<filename>`.
/// 4. `<exe_dir>/<filename>` and `<exe_dir>/lib/<filename>` (packaged releases).
#[must_use]
pub fn discover_ort_dylib(data_dir: &Path) -> Option<PathBuf> {
    let env_override = std::env::var("ORT_DYLIB_PATH").ok();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    discover_ort_dylib_with(data_dir, env_override.as_deref(), exe_dir.as_deref())
}

fn discover_ort_dylib_with(
    data_dir: &Path,
    ort_env: Option<&str>,
    exe_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(raw) = ort_env {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let filename = ort_dylib_filename();
    let managed = data_dir.join("lib").join(filename);
    if managed.is_file() {
        return Some(managed);
    }

    let turn_local = data_dir.join("turn").join(filename);
    if turn_local.is_file() {
        return Some(turn_local);
    }

    if let Some(dir) = exe_dir {
        let beside_exe = dir.join(filename);
        if beside_exe.is_file() {
            return Some(beside_exe);
        }
        let exe_lib = dir.join("lib").join(filename);
        if exe_lib.is_file() {
            return Some(exe_lib);
        }
    }

    None
}

/// Sample rate expected by Smart Turn v3.2 (16 kHz mono).
pub const SMART_TURN_SAMPLE_RATE: usize = 16_000;
/// Audio context duration evaluated by Smart Turn v3.2 (8 seconds).
pub const SMART_TURN_WINDOW_SECS: usize = 8;
/// Number of PCM samples in the 8-second Smart Turn window (`128_000`).
pub const SMART_TURN_WINDOW_SAMPLES: usize = SMART_TURN_SAMPLE_RATE * SMART_TURN_WINDOW_SECS;

/// Whisper STFT window / FFT length (`25 ms` at 16 kHz).
pub const WHISPER_N_FFT: usize = 400;
/// Whisper STFT hop length (`10 ms` at 16 kHz).
pub const WHISPER_HOP_LENGTH: usize = 160;
/// Number of Whisper log-mel frequency bins.
pub const WHISPER_N_MELS: usize = 80;
/// Number of Whisper spectrogram time frames for an 8-second window (`128_000 / 160`).
pub const WHISPER_N_FRAMES: usize = SMART_TURN_WINDOW_SAMPLES / WHISPER_HOP_LENGTH;
/// Total flattened feature count for `[1, 80, 800]` (`64_000` `f32`s).
pub const SMART_TURN_FEATURE_LEN: usize = WHISPER_N_MELS * WHISPER_N_FRAMES;
/// Default completion probability threshold for Smart Turn v3.2.
pub const SMART_TURN_DEFAULT_THRESHOLD: f32 = 0.5;

const N_FREQ_BINS: usize = WHISPER_N_FFT / 2 + 1; // 201
const FFT_N1: usize = 16;
const FFT_N2: usize = 25; // 16 * 25 = 400

/// Configuration for [`SmartTurnOnnx`] (available with the `smart-turn` feature).
#[derive(Debug, Clone, PartialEq)]
pub struct SmartTurnConfig {
    /// Path to `smart-turn-v3.2-cpu.onnx`.
    pub model_path: PathBuf,
    /// Optional explicit path to the ONNX Runtime v1.22.x shared library.
    /// When `None`, [`discover_ort_dylib`] is queried before invoking `ort`.
    pub ort_dylib_path: Option<PathBuf>,
    /// Probability threshold at or above which a turn is complete (default `0.5`).
    pub threshold: f32,
    /// ONNX Runtime intra-op CPU thread count (default `1`).
    pub intra_threads: usize,
}

impl SmartTurnConfig {
    /// Create a default configuration pointing at `model_path`.
    #[must_use]
    pub fn new(model_path: impl Into<PathBuf>) -> Self {
        Self {
            model_path: model_path.into(),
            ort_dylib_path: None,
            threshold: SMART_TURN_DEFAULT_THRESHOLD,
            intra_threads: 1,
        }
    }
}

/// Normalize arbitrary-length 16 kHz PCM into the exact 8-second Smart Turn
/// window (`128_000` samples):
///
/// - Shorter than 8 s: **front-zero-padded** so speech sits at the trailing end.
/// - Longer than 8 s: **front-truncated** so the newest 8 seconds are kept.
/// - Non-finite samples (`NaN` / `inf`) are sanitized to `0.0`.
#[must_use]
pub fn prepare_smart_turn_window(pcm_16khz: &[f32]) -> Vec<f32> {
    let mut window = vec![0.0f32; SMART_TURN_WINDOW_SAMPLES];
    if pcm_16khz.len() >= SMART_TURN_WINDOW_SAMPLES {
        let start = pcm_16khz.len() - SMART_TURN_WINDOW_SAMPLES;
        for (dst, &src) in window.iter_mut().zip(&pcm_16khz[start..]) {
            *dst = if src.is_finite() { src } else { 0.0 };
        }
    } else {
        let pad = SMART_TURN_WINDOW_SAMPLES - pcm_16khz.len();
        for (dst, &src) in window[pad..].iter_mut().zip(pcm_16khz) {
            *dst = if src.is_finite() { src } else { 0.0 };
        }
    }
    window
}

/// Reusable pure-Rust Whisper 80-bin log-mel spectrogram extractor.
///
/// Precomputes the periodic Hann window, 400-point mixed-radix FFT twiddle
/// tables, and Slaney-normalized 80-bin mel filterbank once.
#[derive(Debug, Clone)]
pub struct WhisperLogMelExtractor {
    hann_window: [f32; WHISPER_N_FFT],
    mel_filters: Vec<f32>, // [WHISPER_N_MELS * N_FREQ_BINS]
    twiddle_400_re: [[f32; FFT_N1]; FFT_N2],
    twiddle_400_im: [[f32; FFT_N1]; FFT_N2],
    dft25_re: [[f32; FFT_N2]; FFT_N2],
    dft25_im: [[f32; FFT_N2]; FFT_N2],
}

impl Default for WhisperLogMelExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl WhisperLogMelExtractor {
    /// Construct a new extractor with precomputed window, FFT, and mel tables.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn new() -> Self {
        let mut hann_window = [0.0f32; WHISPER_N_FFT];
        for (n, slot) in hann_window.iter_mut().enumerate() {
            // Periodic Hann window matching `torch.hann_window(400)`.
            *slot = 0.5 * (1.0 - (2.0 * PI * (n as f32) / (WHISPER_N_FFT as f32)).cos());
        }

        let mel_filters = build_whisper_mel_filterbank();

        let mut twiddle_400_re = [[0.0f32; FFT_N1]; FFT_N2];
        let mut twiddle_400_im = [[0.0f32; FFT_N1]; FFT_N2];
        for n2 in 0..FFT_N2 {
            for k1 in 0..FFT_N1 {
                let angle = -2.0 * PI * ((k1 * n2) as f32) / (WHISPER_N_FFT as f32);
                twiddle_400_re[n2][k1] = angle.cos();
                twiddle_400_im[n2][k1] = angle.sin();
            }
        }

        let mut dft25_re = [[0.0f32; FFT_N2]; FFT_N2];
        let mut dft25_im = [[0.0f32; FFT_N2]; FFT_N2];
        for k2 in 0..FFT_N2 {
            for n2 in 0..FFT_N2 {
                let angle = -2.0 * PI * ((k2 * n2) as f32) / (FFT_N2 as f32);
                dft25_re[k2][n2] = angle.cos();
                dft25_im[k2][n2] = angle.sin();
            }
        }

        Self {
            hann_window,
            mel_filters,
            twiddle_400_re,
            twiddle_400_im,
            dft25_re,
            dft25_im,
        }
    }

    /// Compute the flattened `[1, 80, 800]` Whisper log-mel spectrogram for
    /// `pcm_16khz` (row-major: `output[mel_bin * 800 + frame_idx]`).
    #[must_use]
    pub fn extract(&self, pcm_16khz: &[f32]) -> Vec<f32> {
        let window = prepare_smart_turn_window(pcm_16khz);
        let pad = WHISPER_N_FFT / 2; // 200 samples reflect-padded on each side

        let mut output = vec![0.0f32; SMART_TURN_FEATURE_LEN];
        let mut frame = [0.0f32; WHISPER_N_FFT];
        let mut power = [0.0f32; N_FREQ_BINS];

        let mut global_max = f32::NEG_INFINITY;

        for frame_idx in 0..WHISPER_N_FRAMES {
            let center_start = frame_idx * WHISPER_HOP_LENGTH;
            for (i, slot) in frame.iter_mut().enumerate() {
                let src_idx = reflect_index(center_start + i, pad, window.len());
                *slot = window[src_idx] * self.hann_window[i];
            }

            self.rfft_400_power(&frame, &mut power);

            for mel_bin in 0..WHISPER_N_MELS {
                let filter_row =
                    &self.mel_filters[mel_bin * N_FREQ_BINS..(mel_bin + 1) * N_FREQ_BINS];
                let mut energy = 0.0f32;
                for (w, p) in filter_row.iter().zip(power.iter()) {
                    energy += w * p;
                }
                let log_val = energy.max(1e-10).log10();
                if log_val > global_max {
                    global_max = log_val;
                }
                output[mel_bin * WHISPER_N_FRAMES + frame_idx] = log_val;
            }
        }

        let floor = global_max - 8.0;
        for val in &mut output {
            *val = (val.max(floor) + 4.0) / 4.0;
        }
        output
    }

    /// Exact 400-point real-to-complex power spectrum (`|X[k]|^2` for `k = 0..=200`)
    /// using Cooley-Tukey `400 = 16 * 25`.
    fn rfft_400_power(&self, input: &[f32; WHISPER_N_FFT], power_out: &mut [f32; N_FREQ_BINS]) {
        // Stage 1: 25 radix-2 FFTs of length 16, multiplied by 400-point twiddles.
        let mut stage1_re = [[0.0f32; FFT_N1]; FFT_N2];
        let mut stage1_im = [[0.0f32; FFT_N1]; FFT_N2];

        for n2 in 0..FFT_N2 {
            let mut re16 = [0.0f32; FFT_N1];
            let mut im16 = [0.0f32; FFT_N1];
            for n1 in 0..FFT_N1 {
                re16[n1] = input[n1 * FFT_N2 + n2];
            }
            fft16_in_place(&mut re16, &mut im16);

            for k1 in 0..FFT_N1 {
                let wr = self.twiddle_400_re[n2][k1];
                let wi = self.twiddle_400_im[n2][k1];
                let a = re16[k1];
                let b = im16[k1];
                stage1_re[n2][k1] = a * wr - b * wi;
                stage1_im[n2][k1] = a * wi + b * wr;
            }
        }

        // Stage 2: 25-point DFT along n2 for each needed output bin k = k2 * 16 + k1 <= 200.
        for (k, out_slot) in power_out.iter_mut().enumerate() {
            let k2 = k / FFT_N1;
            let k1 = k % FFT_N1;
            let mut sum_re = 0.0f32;
            let mut sum_im = 0.0f32;
            for n2 in 0..FFT_N2 {
                let ur = stage1_re[n2][k1];
                let ui = stage1_im[n2][k1];
                let wr = self.dft25_re[k2][n2];
                let wi = self.dft25_im[k2][n2];
                sum_re += ur * wr - ui * wi;
                sum_im += ur * wi + ui * wr;
            }
            *out_slot = sum_re * sum_re + sum_im * sum_im;
        }
    }
}

/// Convenience function computing the flattened `[1, 80, 800]` Whisper log-mel
/// spectrogram for `pcm_16khz`.
#[must_use]
pub fn extract_whisper_log_mel_80x800(pcm_16khz: &[f32]) -> Vec<f32> {
    WhisperLogMelExtractor::new().extract(pcm_16khz)
}

/// Reflect-padding index mapping matching `torch.stft(..., center=True, pad_mode="reflect")`.
fn reflect_index(padded_pos: usize, pad: usize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    if padded_pos < pad {
        pad - padded_pos
    } else {
        let shifted = padded_pos - pad;
        if shifted < len {
            shifted
        } else {
            let over = shifted - (len - 1);
            (len - 1).saturating_sub(over)
        }
    }
}

/// In-place 16-point radix-2 Cooley-Tukey FFT.
#[allow(clippy::cast_precision_loss)]
fn fft16_in_place(re: &mut [f32; FFT_N1], im: &mut [f32; FFT_N1]) {
    // Bit-reversal permutation for N = 16.
    const BIT_REV_16: [usize; 16] = [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15];
    let orig_re = *re;
    let orig_im = *im;
    for i in 0..FFT_N1 {
        re[i] = orig_re[BIT_REV_16[i]];
        im[i] = orig_im[BIT_REV_16[i]];
    }

    let mut size = 2;
    while size <= FFT_N1 {
        let half = size / 2;
        let step_angle = -2.0 * PI / (size as f32);
        let mut start = 0;
        while start < FFT_N1 {
            for j in 0..half {
                let angle = step_angle * (j as f32);
                let wr = angle.cos();
                let wi = angle.sin();

                let idx_a = start + j;
                let idx_b = idx_a + half;
                let tr = re[idx_b] * wr - im[idx_b] * wi;
                let ti = re[idx_b] * wi + im[idx_b] * wr;

                re[idx_b] = re[idx_a] - tr;
                im[idx_b] = im[idx_a] - ti;
                re[idx_a] += tr;
                im[idx_a] += ti;
            }
            start += size;
        }
        size *= 2;
    }
}

/// Slaney-scale Hz to mel conversion (matching `librosa` / Whisper `mel_filters`).
fn hz_to_mel_slaney(hz: f64) -> f64 {
    const F_SP: f64 = 200.0 / 3.0;
    const MIN_LOG_HZ: f64 = 1000.0;
    const MIN_LOG_MEL: f64 = MIN_LOG_HZ / F_SP; // 15.0
    if hz < MIN_LOG_HZ {
        hz / F_SP
    } else {
        let logstep = 6.4f64.ln() / 27.0;
        MIN_LOG_MEL + (hz / MIN_LOG_HZ).ln() / logstep
    }
}

/// Slaney-scale mel to Hz conversion.
fn mel_to_hz_slaney(mel: f64) -> f64 {
    const F_SP: f64 = 200.0 / 3.0;
    const MIN_LOG_HZ: f64 = 1000.0;
    const MIN_LOG_MEL: f64 = MIN_LOG_HZ / F_SP;
    if mel < MIN_LOG_MEL {
        mel * F_SP
    } else {
        let logstep = 6.4f64.ln() / 27.0;
        MIN_LOG_HZ * ((mel - MIN_LOG_MEL) * logstep).exp()
    }
}

/// Build the `[80, 201]` Slaney-normalized Whisper mel filterbank (`0..8000 Hz`).
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn build_whisper_mel_filterbank() -> Vec<f32> {
    let f_min = 0.0f64;
    let f_max = (SMART_TURN_SAMPLE_RATE as f64) / 2.0; // 8000 Hz
    let mel_min = hz_to_mel_slaney(f_min);
    let mel_max = hz_to_mel_slaney(f_max);

    let n_points = WHISPER_N_MELS + 2;
    let mut mel_hz = Vec::with_capacity(n_points);
    for i in 0..n_points {
        let mel = mel_min + (mel_max - mel_min) * (i as f64) / ((n_points - 1) as f64);
        mel_hz.push(mel_to_hz_slaney(mel));
    }

    let mut fft_freqs = Vec::with_capacity(N_FREQ_BINS);
    for k in 0..N_FREQ_BINS {
        fft_freqs.push((k as f64) * (SMART_TURN_SAMPLE_RATE as f64) / (WHISPER_N_FFT as f64));
    }

    let mut weights = vec![0.0f32; WHISPER_N_MELS * N_FREQ_BINS];
    for m in 0..WHISPER_N_MELS {
        let f_left = mel_hz[m];
        let f_center = mel_hz[m + 1];
        let f_right = mel_hz[m + 2];
        let enorm = 2.0 / (f_right - f_left).max(f64::EPSILON);

        for (k, &freq) in fft_freqs.iter().enumerate() {
            let lower = (freq - f_left) / (f_center - f_left).max(f64::EPSILON);
            let upper = (f_right - freq) / (f_right - f_center).max(f64::EPSILON);
            let tri = lower.min(upper).max(0.0);
            weights[m * N_FREQ_BINS + k] = (tri * enorm) as f32;
        }
    }
    weights
}

#[cfg(feature = "smart-turn")]
mod onnx {
    use std::any::Any;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use ort::session::Session;
    use ort::value::Tensor;

    use crate::smart_turn::{
        ORT_REQUIRED_VERSION, SmartTurnConfig, WHISPER_N_FRAMES, WHISPER_N_MELS,
        WhisperLogMelExtractor, discover_ort_dylib, managed_ort_dylib_path, ort_dylib_filename,
    };
    use crate::traits::VoiceError;
    use crate::turn::{TurnDecision, TurnDetector};
    use crate::xdg::softwake_data_dir;

    fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
        if let Some(s) = payload.downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "unexpected panic inside ONNX Runtime".to_owned()
        }
    }

    /// Pipecat Smart Turn v3.2 end-of-turn detector powered by ONNX Runtime (`ort`, CPU EP).
    pub struct SmartTurnOnnx {
        session: Session,
        input_name: String,
        extractor: WhisperLogMelExtractor,
        threshold: f32,
    }

    impl SmartTurnOnnx {
        /// Load `smart-turn-v3.2-cpu.onnx` with CPU execution provider (`intra_threads = 1`).
        ///
        /// Resolves the ONNX Runtime v1.22.x shared library via `config.ort_dylib_path` or
        /// [`discover_ort_dylib`] before invoking `ort`, avoiding the process panic that
        /// `ort = "=2.0.0-rc.10"` triggers when no compatible dylib is available.
        ///
        /// # Errors
        ///
        /// Returns [`VoiceError::ModelMissing`] if `config.model_path` or the ONNX Runtime
        /// shared library is absent, or [`VoiceError::TurnDetection`] if ONNX Runtime fails
        /// to initialize or load the session (including version-mismatch panics caught by
        /// `catch_unwind`).
        pub fn load(config: &SmartTurnConfig) -> Result<Self, VoiceError> {
            if !config.model_path.is_file() {
                return Err(VoiceError::ModelMissing {
                    path: config.model_path.clone(),
                    detail: "Smart Turn v3.2 ONNX model not found".to_owned(),
                });
            }

            let dylib_path = if let Some(path) = &config.ort_dylib_path {
                if !path.is_file() {
                    return Err(VoiceError::ModelMissing {
                        path: path.clone(),
                        detail: format!(
                            "ONNX Runtime v{ORT_REQUIRED_VERSION} ({}) not found; run `softwaked setup`",
                            ort_dylib_filename()
                        ),
                    });
                }
                path.clone()
            } else {
                let data_dir = softwake_data_dir();
                discover_ort_dylib(&data_dir).ok_or_else(|| VoiceError::ModelMissing {
                    path: managed_ort_dylib_path(&data_dir),
                    detail: format!(
                        "ONNX Runtime v{ORT_REQUIRED_VERSION} ({}) not found; run `softwaked setup` or set ORT_DYLIB_PATH",
                        ort_dylib_filename()
                    ),
                })?
            };

            let dylib_str = dylib_path.to_string_lossy().into_owned();
            let init_res = catch_unwind(AssertUnwindSafe(|| ort::init_from(&dylib_str).commit()));
            match init_res {
                Ok(Ok(_)) => {
                    tracing::debug!(
                        ort_dylib = %dylib_path.display(),
                        "initialized ONNX Runtime for Smart Turn"
                    );
                }
                Ok(Err(err)) => {
                    return Err(VoiceError::TurnDetection(format!(
                        "ort init from {} failed: {err}",
                        dylib_path.display()
                    )));
                }
                Err(payload) => {
                    let msg = panic_payload_message(payload.as_ref());
                    return Err(VoiceError::TurnDetection(format!(
                        "ONNX Runtime v{ORT_REQUIRED_VERSION} failed to load from {}: {msg}",
                        dylib_path.display()
                    )));
                }
            }

            let threads = config.intra_threads.max(1);
            let model_path = &config.model_path;
            let session_res = catch_unwind(AssertUnwindSafe(|| -> Result<Session, VoiceError> {
                Session::builder()
                    .map_err(|err| VoiceError::TurnDetection(format!("ort builder failed: {err}")))?
                    .with_intra_threads(threads)
                    .map_err(|err| {
                        VoiceError::TurnDetection(format!("ort intra_threads failed: {err}"))
                    })?
                    .commit_from_file(model_path)
                    .map_err(|err| {
                        VoiceError::TurnDetection(format!(
                            "failed to load Smart Turn ONNX {}: {err}",
                            model_path.display()
                        ))
                    })
            }));
            let session = match session_res {
                Ok(res) => res?,
                Err(payload) => {
                    let msg = panic_payload_message(payload.as_ref());
                    return Err(VoiceError::TurnDetection(format!(
                        "ONNX Runtime panicked while loading {}: {msg}",
                        model_path.display()
                    )));
                }
            };

            let input_name = session
                .inputs
                .first()
                .map_or_else(|| "input_features".to_owned(), |i| i.name.clone());

            Ok(Self {
                session,
                input_name,
                extractor: WhisperLogMelExtractor::new(),
                threshold: config.threshold.clamp(0.0, 1.0),
            })
        }

        /// Run Smart Turn inference on 16 kHz mono PCM and return raw completion probability.
        ///
        /// # Errors
        ///
        /// Returns [`VoiceError::TurnDetection`] if tensor creation or inference fails.
        pub fn predict_probability(&mut self, pcm_16khz: &[f32]) -> Result<f32, VoiceError> {
            let features = self.extractor.extract(pcm_16khz);
            let tensor = Tensor::from_array(([1usize, WHISPER_N_MELS, WHISPER_N_FRAMES], features))
                .map_err(|err| {
                    VoiceError::TurnDetection(format!("failed to create input tensor: {err}"))
                })?;

            let outputs = self
                .session
                .run(ort::inputs![self.input_name.as_str() => tensor])
                .map_err(|err| {
                    VoiceError::TurnDetection(format!("Smart Turn inference failed: {err}"))
                })?;

            let first_output = outputs.values().next().ok_or_else(|| {
                VoiceError::TurnDetection("Smart Turn returned no outputs".to_owned())
            })?;
            let (_, data) = first_output.try_extract_tensor::<f32>().map_err(|err| {
                VoiceError::TurnDetection(format!("failed to extract output tensor: {err}"))
            })?;
            let raw = data.first().copied().ok_or_else(|| {
                VoiceError::TurnDetection("Smart Turn output tensor was empty".to_owned())
            })?;
            let prob = if raw.is_finite() {
                raw.clamp(0.0, 1.0)
            } else {
                0.0
            };
            Ok(prob)
        }
    }

    impl TurnDetector for SmartTurnOnnx {
        fn is_turn_complete(
            &mut self,
            pcm_16khz: &[f32],
            _trailing_silence_ms: u32,
        ) -> Result<TurnDecision, VoiceError> {
            let probability = self.predict_probability(pcm_16khz)?;
            Ok(TurnDecision {
                complete: probability >= self.threshold,
                probability,
            })
        }
    }
}

#[cfg(feature = "smart-turn")]
pub use onnx::SmartTurnOnnx;

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        N_FREQ_BINS, ORT_REQUIRED_VERSION, SMART_TURN_FEATURE_LEN, SMART_TURN_WINDOW_SAMPLES,
        WHISPER_N_FFT, WHISPER_N_FRAMES, WHISPER_N_MELS, WhisperLogMelExtractor,
        discover_ort_dylib_with, extract_whisper_log_mel_80x800, managed_ort_dylib_path,
        ort_dylib_filename, prepare_smart_turn_window,
    };

    #[test]
    fn discover_ort_dylib_follows_strict_priority_order() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("softwake-ort-disc-{}-{n}", std::process::id()));
        let data_dir = root.join("data");
        let exe_dir = root.join("bin");
        let env_file = root.join("override").join(ort_dylib_filename());
        let lib_file = managed_ort_dylib_path(&data_dir);
        let turn_file = data_dir.join("turn").join(ort_dylib_filename());
        let exe_file = exe_dir.join(ort_dylib_filename());
        let exe_lib_file = exe_dir.join("lib").join(ort_dylib_filename());

        assert_eq!(ORT_REQUIRED_VERSION, "1.22.0");
        assert_eq!(
            discover_ort_dylib_with(&data_dir, None, Some(&exe_dir)),
            None
        );

        // 5. <exe_dir>/lib/<filename>
        fs::create_dir_all(exe_lib_file.parent().expect("parent")).expect("mkdir");
        fs::write(&exe_lib_file, b"exe-lib").expect("write");
        assert_eq!(
            discover_ort_dylib_with(&data_dir, None, Some(&exe_dir)),
            Some(exe_lib_file.clone())
        );

        // 4. <exe_dir>/<filename> beats <exe_dir>/lib/<filename>
        fs::write(&exe_file, b"exe").expect("write");
        assert_eq!(
            discover_ort_dylib_with(&data_dir, None, Some(&exe_dir)),
            Some(exe_file.clone())
        );

        // 3. <data_dir>/turn/<filename> beats <exe_dir>
        fs::create_dir_all(turn_file.parent().expect("parent")).expect("mkdir");
        fs::write(&turn_file, b"turn").expect("write");
        assert_eq!(
            discover_ort_dylib_with(&data_dir, None, Some(&exe_dir)),
            Some(turn_file.clone())
        );

        // 2. <data_dir>/lib/<filename> beats <data_dir>/turn/<filename>
        fs::create_dir_all(lib_file.parent().expect("parent")).expect("mkdir");
        fs::write(&lib_file, b"managed").expect("write");
        assert_eq!(
            discover_ort_dylib_with(&data_dir, None, Some(&exe_dir)),
            Some(lib_file.clone())
        );

        // Non-existent ORT_DYLIB_PATH falls through to <data_dir>/lib/<filename>
        let missing_env = root.join("does-not-exist.so");
        assert_eq!(
            discover_ort_dylib_with(&data_dir, missing_env.to_str(), Some(&exe_dir)),
            Some(lib_file.clone())
        );

        // 1. Existing ORT_DYLIB_PATH takes highest precedence
        fs::create_dir_all(env_file.parent().expect("parent")).expect("mkdir");
        fs::write(&env_file, b"env").expect("write");
        assert_eq!(
            discover_ort_dylib_with(&data_dir, env_file.to_str(), Some(&exe_dir)),
            Some(env_file)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(feature = "smart-turn")]
    #[test]
    fn smart_turn_load_returns_model_missing_without_panicking_when_dylib_absent() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("softwake-ort-missing-{}-{n}", std::process::id()));
        fs::create_dir_all(&root).expect("mkdir");
        let model_path = root.join("smart-turn-v3.2-cpu.onnx");
        fs::write(&model_path, b"dummy").expect("write model");

        let mut cfg = super::SmartTurnConfig::new(&model_path);
        cfg.ort_dylib_path = Some(root.join("missing").join(ort_dylib_filename()));

        let err = super::SmartTurnOnnx::load(&cfg)
            .err()
            .expect("missing dylib must return Err, not panic");
        assert!(matches!(
            err,
            crate::traits::VoiceError::ModelMissing { .. }
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prepare_window_front_pads_short_audio_and_front_truncates_long_audio() {
        // Short audio: front-zero-padded so samples land at the tail.
        let short = vec![0.5f32; 1_000];
        let padded = prepare_smart_turn_window(&short);
        assert_eq!(padded.len(), SMART_TURN_WINDOW_SAMPLES);
        assert!(
            padded[..SMART_TURN_WINDOW_SAMPLES - 1_000]
                .iter()
                .all(|&s| s == 0.0)
        );
        assert!(
            padded[SMART_TURN_WINDOW_SAMPLES - 1_000..]
                .iter()
                .all(|&s| (s - 0.5).abs() < f32::EPSILON)
        );

        // Long audio (10 seconds): front-truncated to keep trailing 8 seconds.
        #[allow(clippy::cast_precision_loss)]
        let long: Vec<f32> = (0..160_000).map(|i| i as f32).collect();
        let truncated = prepare_smart_turn_window(&long);
        assert_eq!(truncated.len(), SMART_TURN_WINDOW_SAMPLES);
        assert!((truncated[0] - 32_000.0).abs() < f32::EPSILON);
        assert!((truncated[SMART_TURN_WINDOW_SAMPLES - 1] - 159_999.0).abs() < f32::EPSILON);
    }

    #[test]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    fn rfft_400_matches_naive_dft() {
        let extractor = WhisperLogMelExtractor::new();
        let mut frame = [0.0f32; WHISPER_N_FFT];
        for (n, slot) in frame.iter_mut().enumerate() {
            let t = n as f32 / 16_000.0;
            *slot = 0.6 * (2.0 * PI * 440.0 * t).sin() + 0.3 * (2.0 * PI * 1_800.0 * t).cos();
        }

        let mut fast_power = [0.0f32; N_FREQ_BINS];
        extractor.rfft_400_power(&frame, &mut fast_power);

        for (k, &fast_val) in fast_power.iter().enumerate() {
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for (n, &x) in frame.iter().enumerate() {
                let angle = -2.0 * std::f64::consts::PI * ((k * n) as f64) / (WHISPER_N_FFT as f64);
                re += f64::from(x) * angle.cos();
                im += f64::from(x) * angle.sin();
            }
            let naive_power = (re * re + im * im) as f32;
            let tol = 1e-3 * naive_power.max(1.0);
            assert!(
                (fast_val - naive_power).abs() <= tol,
                "bin {k}: fast={fast_val}, naive={naive_power}"
            );
        }
    }

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn whisper_log_mel_outputs_exact_80x800_finite_tensor_for_short_and_long_audio() {
        // 1 second of 440 Hz tone (front zero-padded to 8 s).
        let short_tone: Vec<f32> = (0..16_000)
            .map(|i| 0.4 * (2.0 * PI * 440.0 * (i as f32) / 16_000.0).sin())
            .collect();
        let short_mel = extract_whisper_log_mel_80x800(&short_tone);
        assert_eq!(short_mel.len(), SMART_TURN_FEATURE_LEN);
        assert_eq!(short_mel.len(), WHISPER_N_MELS * WHISPER_N_FRAMES);
        assert!(short_mel.iter().all(|v| v.is_finite()));

        // Leading silent frames (first 7 s = 700 frames) must have strictly lower
        // peak energy than trailing active frames (last 1 s = frames 700..800).
        let mel_slice = short_mel.as_slice();
        let early_max = (0..WHISPER_N_MELS)
            .flat_map(|m| (0..650).map(move |t| mel_slice[m * WHISPER_N_FRAMES + t]))
            .fold(f32::NEG_INFINITY, f32::max);
        let late_max = (0..WHISPER_N_MELS)
            .flat_map(|m| (710..790).map(move |t| mel_slice[m * WHISPER_N_FRAMES + t]))
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(
            late_max > early_max + 0.5,
            "expected trailing speech energy ({late_max}) > front-padded silence ({early_max})"
        );

        // 10 seconds of audio (front-truncated to trailing 8 s) with non-finite sample sanitized.
        let mut long_audio = vec![0.1f32; 160_000];
        long_audio[150_000] = f32::NAN;
        let long_mel = extract_whisper_log_mel_80x800(&long_audio);
        assert_eq!(long_mel.len(), SMART_TURN_FEATURE_LEN);
        assert!(long_mel.iter().all(|v| v.is_finite()));
    }
}
