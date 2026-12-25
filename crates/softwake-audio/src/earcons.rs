//! Procedural local earcon chimes synthesized purely in Rust.
//!
//! All earcons are rendered at [`SAMPLE_RATE_HZ`] (16 kHz) mono `f32` using
//! smooth sine oscillators shaped by raised-cosine attack/release envelopes so
//! they start and end silently with zero clicks and require no external files
//! or media-player subprocesses.

use std::f32::consts::PI;

use crate::{FRAME_SAMPLES, SAMPLE_RATE_HZ, f32_slice_to_i16};

/// Bundled procedural audio cues for voice state transitions and errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Earcon {
    /// Rising two-tone pleasant chime (523 Hz -> 659 Hz, 160 ms).
    Wake,
    /// Gentle falling two-tone chime (587 Hz -> 440 Hz, 180 ms).
    Sleep,
    /// Low soft descending triad (392 Hz -> 330 Hz -> 262 Hz, 220 ms).
    Hibernate,
    /// Brief muted double-pulse (330 Hz -> 277 Hz, 150 ms).
    Error,
}

#[derive(Clone, Copy)]
struct ToneSegment {
    freq_hz: f32,
    start_ms: u32,
    duration_ms: u32,
    attack_ms: u32,
    release_ms: u32,
    gain: f32,
}

impl Earcon {
    /// Total duration of this earcon in milliseconds.
    #[must_use]
    pub const fn duration_ms(self) -> u32 {
        match self {
            Self::Wake => 160,
            Self::Sleep => 180,
            Self::Hibernate => 220,
            Self::Error => 150,
        }
    }

    /// Synthesize this earcon as 16 kHz mono `f32` samples in `[-0.5, 0.5]`.
    ///
    /// Length is always an exact multiple of [`FRAME_SAMPLES`] (10 ms).
    #[must_use]
    pub fn synthesize(self) -> Vec<f32> {
        let total_samples = ms_to_samples(self.duration_ms());
        debug_assert_eq!(total_samples % FRAME_SAMPLES, 0);
        let mut pcm = vec![0.0_f32; total_samples];

        let segments: &[ToneSegment] = match self {
            Self::Wake => &[
                ToneSegment {
                    freq_hz: 523.25,
                    start_ms: 0,
                    duration_ms: 85,
                    attack_ms: 12,
                    release_ms: 25,
                    gain: 0.28,
                },
                ToneSegment {
                    freq_hz: 659.25,
                    start_ms: 65,
                    duration_ms: 95,
                    attack_ms: 12,
                    release_ms: 35,
                    gain: 0.30,
                },
            ],
            Self::Sleep => &[
                ToneSegment {
                    freq_hz: 587.33,
                    start_ms: 0,
                    duration_ms: 95,
                    attack_ms: 14,
                    release_ms: 30,
                    gain: 0.24,
                },
                ToneSegment {
                    freq_hz: 440.00,
                    start_ms: 75,
                    duration_ms: 105,
                    attack_ms: 14,
                    release_ms: 40,
                    gain: 0.22,
                },
            ],
            Self::Hibernate => &[
                ToneSegment {
                    freq_hz: 392.00,
                    start_ms: 0,
                    duration_ms: 80,
                    attack_ms: 14,
                    release_ms: 24,
                    gain: 0.22,
                },
                ToneSegment {
                    freq_hz: 329.63,
                    start_ms: 65,
                    duration_ms: 80,
                    attack_ms: 14,
                    release_ms: 24,
                    gain: 0.20,
                },
                ToneSegment {
                    freq_hz: 261.63,
                    start_ms: 130,
                    duration_ms: 90,
                    attack_ms: 14,
                    release_ms: 36,
                    gain: 0.18,
                },
            ],
            Self::Error => &[
                ToneSegment {
                    freq_hz: 330.00,
                    start_ms: 0,
                    duration_ms: 60,
                    attack_ms: 10,
                    release_ms: 18,
                    gain: 0.24,
                },
                ToneSegment {
                    freq_hz: 277.18,
                    start_ms: 85,
                    duration_ms: 65,
                    attack_ms: 10,
                    release_ms: 20,
                    gain: 0.22,
                },
            ],
        };

        for &segment in segments {
            mix_tone(&mut pcm, segment);
        }

        // Enforce soft ceiling <= 0.5 and zero endpoints for click-free playback.
        for sample in &mut pcm {
            *sample = sample.clamp(-0.48, 0.48);
        }
        if let Some(first) = pcm.first_mut() {
            *first = 0.0;
        }
        if let Some(last) = pcm.last_mut() {
            *last = 0.0;
        }

        pcm
    }

    /// Synthesize this earcon as 16 kHz mono `i16` PCM samples.
    #[must_use]
    pub fn synthesize_i16(self) -> Vec<i16> {
        let f32_pcm = self.synthesize();
        let mut out = vec![0_i16; f32_pcm.len()];
        f32_slice_to_i16(&f32_pcm, &mut out);
        out
    }
}

const fn ms_to_samples(ms: u32) -> usize {
    (ms as usize * SAMPLE_RATE_HZ as usize) / 1000
}

fn mix_tone(buf: &mut [f32], seg: ToneSegment) {
    let start = ms_to_samples(seg.start_ms);
    let len = ms_to_samples(seg.duration_ms);
    let attack = ms_to_samples(seg.attack_ms).max(1);
    let release = ms_to_samples(seg.release_ms).max(1);

    let end = (start + len).min(buf.len());
    #[allow(
        clippy::cast_precision_loss,
        reason = "16 kHz is represented exactly in f32"
    )]
    let rate = SAMPLE_RATE_HZ as f32;

    for (offset, dst) in buf[start..end].iter_mut().enumerate() {
        let env = cosine_envelope(offset, len, attack, release);
        #[allow(
            clippy::cast_precision_loss,
            reason = "earcon sample indices <= 4000 are exact in f32"
        )]
        let t = offset as f32 / rate;
        // Blend fundamental with a gentle second harmonic for warmth.
        let fundamental = (2.0 * PI * seg.freq_hz * t).sin();
        let harmonic = 0.12 * (4.0 * PI * seg.freq_hz * t).sin();
        *dst += seg.gain * env * (fundamental + harmonic);
    }
}

fn cosine_envelope(index: usize, len: usize, attack: usize, release: usize) -> f32 {
    if len == 0 {
        return 0.0;
    }
    let fade_in = if index < attack {
        #[allow(
            clippy::cast_precision_loss,
            reason = "short earcon attack length is exact in f32"
        )]
        let x = index as f32 / attack as f32;
        0.5 * (1.0 - (PI * x).cos())
    } else {
        1.0
    };

    let remaining = len.saturating_sub(1).saturating_sub(index);
    let fade_out = if remaining < release {
        #[allow(
            clippy::cast_precision_loss,
            reason = "short earcon release length is exact in f32"
        )]
        let x = remaining as f32 / release as f32;
        0.5 * (1.0 - (PI * x).cos())
    } else {
        1.0
    };

    fade_in * fade_out
}

#[cfg(test)]
mod tests {
    use super::Earcon;
    use crate::{FRAME_SAMPLES, rms_level_f32};

    #[test]
    fn all_earcons_are_non_empty_finite_click_free_and_bounded() {
        let all = [
            Earcon::Wake,
            Earcon::Sleep,
            Earcon::Hibernate,
            Earcon::Error,
        ];

        for earcon in all {
            let pcm = earcon.synthesize();
            assert!(!pcm.is_empty(), "{earcon:?} must be non-empty");
            assert_eq!(
                pcm.len() % FRAME_SAMPLES,
                0,
                "{earcon:?} should align to 10 ms frames"
            );
            assert!(
                pcm.iter().all(|s| s.is_finite()),
                "{earcon:?} produced non-finite sample"
            );

            let peak = pcm.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
            assert!(peak > 0.05, "{earcon:?} too quiet: peak={peak}");
            assert!(peak <= 0.5, "{earcon:?} exceeds peak ceiling: peak={peak}");

            let first = pcm[0].abs();
            let last = pcm[pcm.len() - 1].abs();
            assert!(first < 1e-4, "{earcon:?} non-zero start click: {first}");
            assert!(last < 1e-4, "{earcon:?} non-zero end click: {last}");

            // Check no single-sample jump indicates a hard step click.
            let max_step = pcm
                .windows(2)
                .fold(0.0_f32, |acc, w| acc.max((w[1] - w[0]).abs()));
            assert!(
                max_step < 0.25,
                "{earcon:?} step jump too sharp: {max_step}"
            );

            let rms = rms_level_f32(&pcm);
            assert!(rms > 0.02, "{earcon:?} RMS too low: {rms}");

            let i16_pcm = earcon.synthesize_i16();
            assert_eq!(i16_pcm.len(), pcm.len());
        }
    }
}
