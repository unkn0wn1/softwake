//! Capture energy helpers for HUD / status telemetry and DSP diagnostics.
//!
//! [`rms_level`] and [`rms_level_f32`] map a PCM window to `0.0..=1.0` so the
//! daemon can publish a single level scalar without shipping raw audio.

/// Peak-normalized RMS of `i16` `samples`, clamped to `0.0..=1.0`.
///
/// Empty input is `0.0`. The scale is full-scale `i16` (`1.0` ≈ rail-to-rail).
#[must_use]
pub fn rms_level(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0_f32;
    for sample in samples {
        let x = f32::from(*sample) / f32::from(i16::MAX);
        sum_sq += x * x;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "frame length fits comfortably in f32 mantissa for wake windows"
    )]
    let mean = sum_sq / samples.len() as f32;
    mean.sqrt().clamp(0.0, 1.0)
}

/// Peak-normalized RMS of `f32` `samples` in `[-1.0, 1.0]`, clamped to `0.0..=1.0`.
///
/// Empty input is `0.0`. Non-finite values are treated as silence.
#[must_use]
pub fn rms_level_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0_f64;
    for &sample in samples {
        if sample.is_finite() {
            let x = f64::from(sample);
            sum_sq += x * x;
        }
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "frame length fits exactly in f64 mantissa"
    )]
    let mean = sum_sq / samples.len() as f64;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "RMS in 0.0..=1.0 loses no meaningful precision in f32"
    )]
    {
        (mean.sqrt() as f32).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{rms_level, rms_level_f32};

    #[test]
    fn silence_and_empty_are_zero() {
        assert!((rms_level(&[]) - 0.0).abs() < f32::EPSILON);
        assert!((rms_level(&[0, 0, 0, 0]) - 0.0).abs() < f32::EPSILON);
        assert!((rms_level_f32(&[]) - 0.0).abs() < f32::EPSILON);
        assert!((rms_level_f32(&[0.0; 16]) - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn full_scale_square_is_near_one() {
        let samples = [i16::MAX, i16::MIN, i16::MAX, i16::MIN];
        let level = rms_level(&samples);
        assert!(level > 0.99, "{level}");
        assert!(level <= 1.0, "{level}");

        let f_level = rms_level_f32(&[1.0, -1.0, 1.0, -1.0]);
        assert!((f_level - 1.0).abs() < 1e-6, "{f_level}");
    }

    #[test]
    fn quieter_tone_is_between_zero_and_one() {
        let mut samples = [0_i16; 160];
        let mut f_samples = [0.0_f32; 160];
        for i in 0..160 {
            #[allow(clippy::cast_precision_loss, reason = "index 0..160 is exact in f32")]
            let phase = (i as f32) * 2.0 * std::f32::consts::PI * 440.0 / 16_000.0;
            let value = 0.25 * phase.sin();
            f_samples[i] = value;
            #[allow(
                clippy::cast_possible_truncation,
                reason = "intentional PCM quantization"
            )]
            {
                samples[i] = (value * f32::from(i16::MAX)) as i16;
            }
        }
        let level = rms_level(&samples);
        let f_level = rms_level_f32(&f_samples);
        assert!(level > 0.1 && level < 0.5, "{level}");
        assert!((level - f_level).abs() < 1e-3, "{level} vs {f_level}");
    }
}
