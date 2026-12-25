//! Pure-Rust, zero-unsafe streaming polyphase windowed-sinc resampler and channel helpers.
//!
//! Designed for real-time audio callbacks: after [`StreamingResampler::new`]
//! precomputes the polyphase FIR table and allocates its fixed history buffer,
//! [`StreamingResampler::process`] performs **zero heap allocations** and uses
//! exact rational phase stepping (`src_rate / dst_rate`) so continuous streams
//! accumulate zero timing drift.

use std::f64::consts::PI;

use crate::AudioError;

const NUM_PHASES: usize = 64;
const INTERNAL_CHUNK_CAP: usize = 1024;
const MIN_HALF_WIDTH: u16 = 8;
const MAX_HALF_WIDTH: u16 = 24;

/// Stateful polyphase windowed-sinc mono resampler with zero runtime allocations.
#[derive(Debug, Clone)]
pub struct StreamingResampler {
    src_rate_hz: u32,
    dst_rate_hz: u32,
    step_num: u64,
    step_den: u64,
    num_taps: usize,
    /// Flat polyphase table: `(NUM_PHASES + 1)` rows of `num_taps` normalized weights.
    table: Vec<f32>,
    /// Fixed-capacity sliding input buffer (`num_taps - 1` history + up to `INTERNAL_CHUNK_CAP`).
    buf: Vec<f32>,
    buf_len: usize,
    whole: usize,
    frac_num: u64,
}

impl StreamingResampler {
    /// Create a streaming mono resampler from `src_rate_hz` to `dst_rate_hz`.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::InvalidSampleRate`] if either rate is zero.
    pub fn new(src_rate_hz: u32, dst_rate_hz: u32) -> Result<Self, AudioError> {
        if src_rate_hz == 0 {
            return Err(AudioError::InvalidSampleRate(src_rate_hz));
        }
        if dst_rate_hz == 0 {
            return Err(AudioError::InvalidSampleRate(dst_rate_hz));
        }

        let g = gcd_u64(u64::from(src_rate_hz), u64::from(dst_rate_hz));
        let step_num = u64::from(src_rate_hz) / g;
        let step_den = u64::from(dst_rate_hz) / g;

        if src_rate_hz == dst_rate_hz {
            return Ok(Self {
                src_rate_hz,
                dst_rate_hz,
                step_num,
                step_den,
                num_taps: 1,
                table: Vec::new(),
                buf: Vec::new(),
                buf_len: 0,
                whole: 0,
                frac_num: 0,
            });
        }

        let ratio = f64::from(src_rate_hz) / f64::from(dst_rate_hz);
        let cutoff = if ratio > 1.0 { 0.45 / ratio } else { 0.45 };
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped positive tap half-width fits in usize"
        )]
        let half_width = (f64::from(MIN_HALF_WIDTH) * ratio.max(1.0))
            .ceil()
            .clamp(f64::from(MIN_HALF_WIDTH), f64::from(MAX_HALF_WIDTH))
            as usize;
        let num_taps = half_width * 2;

        let table = build_polyphase_table(num_taps, half_width, cutoff);
        let history = num_taps - 1;
        let buf = vec![0.0_f32; history + INTERNAL_CHUNK_CAP];

        Ok(Self {
            src_rate_hz,
            dst_rate_hz,
            step_num,
            step_den,
            num_taps,
            table,
            buf,
            buf_len: history,
            whole: 0,
            frac_num: 0,
        })
    }

    /// Input sample rate in Hz.
    #[must_use]
    pub const fn src_rate_hz(&self) -> u32 {
        self.src_rate_hz
    }

    /// Output sample rate in Hz.
    #[must_use]
    pub const fn dst_rate_hz(&self) -> u32 {
        self.dst_rate_hz
    }

    /// Upper bound on output samples produced for `input_len` input samples.
    #[must_use]
    pub const fn max_output_len(&self, input_len: usize) -> usize {
        if self.src_rate_hz == self.dst_rate_hz {
            return input_len;
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "audio chunk lengths fit comfortably in usize"
        )]
        let scaled =
            ((input_len as u64) * (self.dst_rate_hz as u64) / (self.src_rate_hz as u64)) as usize;
        scaled + 2
    }

    /// Reset internal history and phase to silence (e.g. on stream restart or barge-in flush).
    pub fn reset(&mut self) {
        self.whole = 0;
        self.frac_num = 0;
        if self.src_rate_hz == self.dst_rate_hz {
            self.buf_len = 0;
            return;
        }
        let history = self.num_taps - 1;
        self.buf[..history].fill(0.0);
        self.buf_len = history;
    }

    /// Resample `input` into `output` without allocating.
    ///
    /// Callers should size `output` to at least [`Self::max_output_len`]`(input.len())`.
    /// Returns the number of output samples written.
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) -> usize {
        if input.is_empty() || output.is_empty() {
            return 0;
        }
        if self.src_rate_hz == self.dst_rate_hz {
            let count = input.len().min(output.len());
            output[..count].copy_from_slice(&input[..count]);
            return count;
        }

        let mut written = 0usize;
        let max_chunk = self.buf.len().saturating_sub(self.num_taps - 1).max(1);

        for chunk in input.chunks(max_chunk) {
            if written >= output.len() {
                break;
            }
            let space = self.buf.len() - self.buf_len;
            let to_copy = chunk.len().min(space);
            self.buf[self.buf_len..self.buf_len + to_copy].copy_from_slice(&chunk[..to_copy]);
            self.buf_len += to_copy;

            written += self.drain_available(&mut output[written..]);
            self.compact();
        }

        written
    }

    /// Convenience allocating resampler for non-callback paths (e.g. TTS enqueue).
    #[must_use]
    pub fn process_vec(&mut self, input: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0_f32; self.max_output_len(input.len())];
        let written = self.process(input, &mut out);
        out.truncate(written);
        out
    }

    fn drain_available(&mut self, output: &mut [f32]) -> usize {
        let mut written = 0usize;
        let num_taps = self.num_taps;
        #[allow(
            clippy::cast_precision_loss,
            reason = "sample rate denominator fits accurately in f64"
        )]
        let inv_den = 1.0_f64 / (self.step_den as f64);

        while written < output.len() && self.whole + num_taps <= self.buf_len {
            #[allow(
                clippy::cast_precision_loss,
                reason = "fractional numerator is smaller than sample rate"
            )]
            let frac = (self.frac_num as f64) * inv_den;
            #[allow(clippy::cast_precision_loss, reason = "NUM_PHASES is a small constant")]
            let scaled = frac * (NUM_PHASES as f64);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "scaled is in 0.0..NUM_PHASES"
            )]
            let phase = (scaled.floor() as usize).min(NUM_PHASES - 1);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_precision_loss,
                reason = "interpolation alpha is in 0.0..=1.0"
            )]
            let alpha = (scaled - (phase as f64)) as f32;

            let row0 = &self.table[phase * num_taps..(phase + 1) * num_taps];
            let row1 = &self.table[(phase + 1) * num_taps..(phase + 2) * num_taps];
            let window = &self.buf[self.whole..self.whole + num_taps];

            let mut acc0 = 0.0_f32;
            let mut acc1 = 0.0_f32;
            for ((&s, &w0), &w1) in window.iter().zip(row0.iter()).zip(row1.iter()) {
                acc0 += s * w0;
                acc1 += s * w1;
            }
            output[written] = acc0 + alpha * (acc1 - acc0);
            written += 1;

            self.frac_num += self.step_num;
            #[allow(
                clippy::cast_possible_truncation,
                reason = "step advance per output sample is small"
            )]
            let step_whole = (self.frac_num / self.step_den) as usize;
            self.whole += step_whole;
            self.frac_num %= self.step_den;
        }

        written
    }

    fn compact(&mut self) {
        let history = self.num_taps - 1;
        let max_drop = self.buf_len.saturating_sub(history);
        let drop_count = self.whole.min(max_drop);
        if drop_count > 0 {
            self.buf.copy_within(drop_count..self.buf_len, 0);
            self.buf_len -= drop_count;
            self.whole -= drop_count;
        }
    }
}

/// One-shot mono resampler helper for non-streaming chunks.
///
/// # Errors
///
/// Returns [`AudioError::InvalidSampleRate`] if either sample rate is zero.
pub fn resample_mono(
    samples: &[f32],
    src_rate_hz: u32,
    dst_rate_hz: u32,
) -> Result<Vec<f32>, AudioError> {
    let mut resampler = StreamingResampler::new(src_rate_hz, dst_rate_hz)?;
    Ok(resampler.process_vec(samples))
}

/// Downmix interleaved multi-channel PCM into mono by channel averaging.
///
/// Writes `min(interleaved.len() / channels, out.len())` mono samples and
/// returns the count written. Zero-allocation for real-time callbacks.
pub fn downmix_interleaved_to_mono(interleaved: &[f32], channels: usize, out: &mut [f32]) -> usize {
    if channels == 0 || interleaved.is_empty() || out.is_empty() {
        return 0;
    }
    if channels == 1 {
        let count = interleaved.len().min(out.len());
        out[..count].copy_from_slice(&interleaved[..count]);
        return count;
    }

    let frames = (interleaved.len() / channels).min(out.len());
    #[allow(
        clippy::cast_precision_loss,
        reason = "audio channel count is small and exact in f32"
    )]
    let inv_ch = 1.0_f32 / (channels as f32);

    for (frame_idx, dst) in out[..frames].iter_mut().enumerate() {
        let base = frame_idx * channels;
        let mut sum = 0.0_f32;
        for sample in &interleaved[base..base + channels] {
            sum += *sample;
        }
        *dst = sum * inv_ch;
    }
    frames
}

/// Upmix mono PCM into interleaved multi-channel PCM by replicating across channels.
///
/// Writes `min(mono.len(), out.len() / channels)` frames and returns the number
/// of interleaved samples written. Zero-allocation for real-time callbacks.
pub fn upmix_mono_to_interleaved(mono: &[f32], channels: usize, out: &mut [f32]) -> usize {
    if channels == 0 || mono.is_empty() || out.is_empty() {
        return 0;
    }
    if channels == 1 {
        let count = mono.len().min(out.len());
        out[..count].copy_from_slice(&mono[..count]);
        return count;
    }

    let frames = mono.len().min(out.len() / channels);
    for (frame_idx, &sample) in mono[..frames].iter().enumerate() {
        let base = frame_idx * channels;
        out[base..base + channels].fill(sample);
    }
    frames * channels
}

fn build_polyphase_table(num_taps: usize, half_width: usize, cutoff: f64) -> Vec<f32> {
    let mut table = vec![0.0_f32; (NUM_PHASES + 1) * num_taps];
    #[allow(
        clippy::cast_precision_loss,
        reason = "filter dimensions are small constants"
    )]
    let half_w = half_width as f64;
    #[allow(clippy::cast_precision_loss, reason = "NUM_PHASES is a small constant")]
    let num_phases_f = NUM_PHASES as f64;

    for phase in 0..=NUM_PHASES {
        #[allow(
            clippy::cast_precision_loss,
            reason = "phase index <= 64 is exact in f64"
        )]
        let frac = (phase as f64) / num_phases_f;
        let row = &mut table[phase * num_taps..(phase + 1) * num_taps];
        let mut sum = 0.0_f64;

        for (tap, slot) in row.iter_mut().enumerate() {
            #[allow(
                clippy::cast_precision_loss,
                reason = "tap index <= 48 is exact in f64"
            )]
            let x = (tap as f64) - (half_w - 1.0) - frac;
            let weight = if x.abs() >= half_w {
                0.0
            } else {
                let sinc_arg = 2.0 * cutoff * x;
                let sinc = if sinc_arg.abs() < 1e-9 {
                    1.0
                } else {
                    (PI * sinc_arg).sin() / (PI * sinc_arg)
                };
                // Hann window over [-half_w, +half_w].
                let window = f64::midpoint(1.0, (PI * x / half_w).cos());
                sinc * window
            };
            #[allow(
                clippy::cast_possible_truncation,
                reason = "FIR tap weights fit in f32"
            )]
            {
                *slot = weight as f32;
            }
            sum += weight;
        }

        if sum.abs() > 1e-12 {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "normalization inverse fits in f32"
            )]
            let inv = (1.0 / sum) as f32;
            for slot in row.iter_mut() {
                *slot *= inv;
            }
        }
    }

    table
}

const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::{
        StreamingResampler, downmix_interleaved_to_mono, resample_mono, upmix_mono_to_interleaved,
    };
    use crate::{FRAME_SAMPLES, SAMPLE_RATE_HZ, rms_level_f32};

    /// Goertzel single-bin DFT magnitude to check tone energy at a target frequency.
    fn tone_magnitude(samples: &[f32], sample_rate_hz: u32, target_hz: f32) -> f32 {
        #[allow(clippy::cast_precision_loss, reason = "test frame length")]
        let n = samples.len() as f32;
        #[allow(clippy::cast_precision_loss, reason = "test sample rate")]
        let omega = 2.0 * PI * target_hz / (sample_rate_hz as f32);
        let mut re = 0.0_f32;
        let mut im = 0.0_f32;
        for (i, &s) in samples.iter().enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "test index")]
            let angle = omega * (i as f32);
            re += s * angle.cos();
            im -= s * angle.sin();
        }
        (2.0 / n) * re.hypot(im)
    }

    #[test]
    fn roundtrip_48khz_stereo_to_16khz_mono_and_back_preserves_length_and_frequency() {
        const DEVICE_RATE: u32 = 48_000;
        const CHANNELS: usize = 2;
        const FRAMES_10MS_48K: usize = 480;
        const NUM_BLOCKS: usize = 50; // 500 ms
        const TONE_HZ: f32 = 1_000.0;

        let mut down = StreamingResampler::new(DEVICE_RATE, SAMPLE_RATE_HZ).expect("downsampler");
        let mut up = StreamingResampler::new(SAMPLE_RATE_HZ, DEVICE_RATE).expect("upsampler");

        let mut captured_16k = Vec::with_capacity(NUM_BLOCKS * FRAME_SAMPLES);
        let mut roundtrip_48k_stereo = Vec::with_capacity(NUM_BLOCKS * FRAMES_10MS_48K * CHANNELS);

        let mut mono_48k = [0.0_f32; FRAMES_10MS_48K];
        let mut mono_16k = [0.0_f32; FRAME_SAMPLES + 4];
        let mut back_48k_mono = [0.0_f32; FRAMES_10MS_48K + 4];
        let mut back_48k_stereo = [0.0_f32; (FRAMES_10MS_48K + 4) * CHANNELS];

        for block in 0..NUM_BLOCKS {
            let mut stereo_in = [0.0_f32; FRAMES_10MS_48K * CHANNELS];
            for i in 0..FRAMES_10MS_48K {
                #[allow(clippy::cast_precision_loss, reason = "test sample index")]
                let t = ((block * FRAMES_10MS_48K + i) as f32) / 48_000.0;
                let sample = 0.6 * (2.0 * PI * TONE_HZ * t).sin();
                stereo_in[i * 2] = sample;
                stereo_in[i * 2 + 1] = sample;
            }

            let mono_count = downmix_interleaved_to_mono(&stereo_in, CHANNELS, &mut mono_48k);
            assert_eq!(mono_count, FRAMES_10MS_48K);

            let n16 = down.process(&mono_48k, &mut mono_16k);
            assert_eq!(n16, FRAME_SAMPLES, "480 @ 48 kHz must yield 160 @ 16 kHz");
            captured_16k.extend_from_slice(&mono_16k[..n16]);

            let n48 = up.process(&mono_16k[..n16], &mut back_48k_mono);
            assert_eq!(n48, FRAMES_10MS_48K, "160 @ 16 kHz must yield 480 @ 48 kHz");

            let n_stereo =
                upmix_mono_to_interleaved(&back_48k_mono[..n48], CHANNELS, &mut back_48k_stereo);
            assert_eq!(n_stereo, FRAMES_10MS_48K * CHANNELS);
            roundtrip_48k_stereo.extend_from_slice(&back_48k_stereo[..n_stereo]);
        }

        assert_eq!(captured_16k.len(), NUM_BLOCKS * FRAME_SAMPLES);
        assert_eq!(
            roundtrip_48k_stereo.len(),
            NUM_BLOCKS * FRAMES_10MS_48K * CHANNELS
        );

        // Skip the initial filter warm-up (~5 ms) and verify the 1 kHz tone
        // survives both 48k -> 16k and 16k -> 48k cleanly with strong SNR.
        let steady_16k = &captured_16k[FRAME_SAMPLES..];
        let mag_1k_16k = tone_magnitude(steady_16k, SAMPLE_RATE_HZ, TONE_HZ);
        let mag_off_16k = tone_magnitude(steady_16k, SAMPLE_RATE_HZ, 2_500.0);
        assert!(
            (mag_1k_16k - 0.6).abs() < 0.05,
            "16 kHz 1 kHz tone magnitude drifted: {mag_1k_16k}"
        );
        assert!(
            mag_off_16k < 0.01,
            "unexpected off-bin energy: {mag_off_16k}"
        );

        let left_48k: Vec<f32> = roundtrip_48k_stereo
            .chunks_exact(2)
            .skip(FRAMES_10MS_48K)
            .map(|c| {
                assert!((c[0] - c[1]).abs() < 1e-6);
                c[0]
            })
            .collect();
        let mag_1k_48k = tone_magnitude(&left_48k, DEVICE_RATE, TONE_HZ);
        let mag_off_48k = tone_magnitude(&left_48k, DEVICE_RATE, 2_500.0);
        assert!(
            (mag_1k_48k - 0.6).abs() < 0.06,
            "round-trip 48 kHz 1 kHz tone magnitude drifted: {mag_1k_48k}"
        );
        assert!(
            mag_off_48k < 0.01,
            "unexpected round-trip spur: {mag_off_48k}"
        );
        assert!(rms_level_f32(&left_48k) > 0.35);
    }

    #[test]
    fn resample_44100_to_16000_maintains_exact_long_term_rate() {
        // 1 second at 44.1 kHz -> 1 second at 16 kHz.
        let input: Vec<f32> = (0..44_100)
            .map(|i| {
                #[allow(clippy::cast_precision_loss, reason = "test sample index")]
                let t = (i as f32) / 44_100.0;
                0.5 * (2.0 * PI * 440.0 * t).sin()
            })
            .collect();
        let out = resample_mono(&input, 44_100, 16_000).expect("resample");
        assert_eq!(out.len(), 16_000);
        let mag = tone_magnitude(&out[160..], 16_000, 440.0);
        assert!((mag - 0.5).abs() < 0.05, "440 Hz magnitude={mag}");
    }

    #[test]
    fn zero_sample_rate_is_rejected() {
        assert!(StreamingResampler::new(0, 16_000).is_err());
        assert!(StreamingResampler::new(16_000, 0).is_err());
    }
}
