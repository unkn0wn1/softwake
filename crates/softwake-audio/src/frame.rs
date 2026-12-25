//! Canonical PCM frames and sample conversion helpers.
//!
//! [`AudioFormat::WAKE`] is 16 kHz mono with 10 ms frames ([`FRAME_SAMPLES`] = 160).
//! Internal DSP stages (AEC3, resampling, earcons, playback mixing) operate on
//! normalized `f32` samples in `[-1.0, 1.0]` carried by [`CapturedFrame`], while
//! [`AudioFrame`] preserves the `i16` boundary used by wake/KWS consumers.

/// Canonical Phase-1 audio sample rate in Hz.
pub const SAMPLE_RATE_HZ: u32 = 16_000;

/// Canonical Phase-1 channel count (mono).
pub const CHANNELS: u16 = 1;

/// Canonical Phase-1 frame duration in milliseconds.
pub const FRAME_DURATION_MS: u32 = 10;

/// Canonical Phase-1 frame duration in microseconds.
pub const FRAME_DURATION_US: u64 = 10_000;

/// Canonical Phase-1 frame length in samples (10 ms at 16 kHz mono).
pub const FRAME_SAMPLES: usize = 160;

const I16_FULL_SCALE: f32 = 32_768.0;

/// Layout of the samples inside an [`AudioFrame`].
///
/// Backends that capture another rate or channel count resample before a frame
/// is queued. Callers of [`crate::AudioCapture::poll_frame`] can treat every
/// frame as this format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    sample_rate_hz: u32,
    channels: u16,
}

impl AudioFormat {
    /// 16 kHz, one channel. Consumed by AEC, VAD, KWS, and STT.
    pub const WAKE: Self = Self {
        sample_rate_hz: SAMPLE_RATE_HZ,
        channels: CHANNELS,
    };

    /// Construct an arbitrary PCM format descriptor.
    #[must_use]
    pub const fn new(sample_rate_hz: u32, channels: u16) -> Self {
        Self {
            sample_rate_hz,
            channels,
        }
    }

    /// Samples per second.
    #[must_use]
    pub const fn sample_rate_hz(self) -> u32 {
        self.sample_rate_hz
    }

    /// Interleaved channel count. `1` is mono.
    #[must_use]
    pub const fn channels(self) -> u16 {
        self.channels
    }

    /// Samples in one 10 ms frame for this format.
    #[must_use]
    pub const fn frame_samples(self) -> usize {
        ((self.sample_rate_hz as usize) * (FRAME_DURATION_MS as usize) / 1000)
            * (self.channels as usize)
    }
}

/// Convert one signed 16-bit PCM sample into normalized `f32` in `[-1.0, 1.0]`.
#[inline]
#[must_use]
pub fn i16_to_f32(sample: i16) -> f32 {
    (f32::from(sample) / I16_FULL_SCALE).clamp(-1.0, 1.0)
}

/// Convert one normalized `f32` sample in `[-1.0, 1.0]` into `i16` with saturation.
#[inline]
#[must_use]
pub fn f32_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let scaled = (sample.clamp(-1.0, 1.0) * I16_FULL_SCALE)
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX));
    #[allow(
        clippy::cast_possible_truncation,
        reason = "value is explicitly clamped to i16::MIN..=i16::MAX"
    )]
    {
        scaled as i16
    }
}

/// Convert a slice of `i16` samples into normalized `f32` samples.
///
/// Converts `src.len().min(dst.len())` samples and returns the count written.
pub fn i16_slice_to_f32(src: &[i16], dst: &mut [f32]) -> usize {
    let count = src.len().min(dst.len());
    for (s, d) in src[..count].iter().zip(dst[..count].iter_mut()) {
        *d = i16_to_f32(*s);
    }
    count
}

/// Convert a slice of normalized `f32` samples into `i16` samples.
///
/// Converts `src.len().min(dst.len())` samples and returns the count written.
pub fn f32_slice_to_i16(src: &[f32], dst: &mut [i16]) -> usize {
    let count = src.len().min(dst.len());
    for (s, d) in src[..count].iter().zip(dst[..count].iter_mut()) {
        *d = f32_to_i16(*s);
    }
    count
}

/// One captured 10 ms canonical DSP frame (16 kHz mono `f32` in `[-1.0, 1.0]`).
///
/// Fixed-size and `Copy` so it travels across lock-free `ringbuf` queues with
/// zero heap allocation inside OS audio callbacks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapturedFrame {
    /// Monotonic frame sequence number assigned at capture time.
    pub sequence: u64,
    /// Capture timestamp in microseconds relative to stream start.
    pub timestamp_us: u64,
    /// Exactly 10 ms (`160` samples) of 16 kHz mono `f32` PCM in `[-1.0, 1.0]`.
    pub samples: [f32; FRAME_SAMPLES],
}

impl CapturedFrame {
    /// Construct a new captured frame.
    #[must_use]
    pub const fn new(sequence: u64, timestamp_us: u64, samples: [f32; FRAME_SAMPLES]) -> Self {
        Self {
            sequence,
            timestamp_us,
            samples,
        }
    }

    /// Construct a silent 10 ms frame with the given sequence and timestamp.
    #[must_use]
    pub const fn silence(sequence: u64, timestamp_us: u64) -> Self {
        Self {
            sequence,
            timestamp_us,
            samples: [0.0; FRAME_SAMPLES],
        }
    }

    /// Convert this canonical `f32` frame into an `i16` [`AudioFrame`].
    #[must_use]
    pub fn to_i16_frame(&self) -> AudioFrame {
        AudioFrame::from_f32(&self.samples)
    }

    /// Peak-normalized RMS energy of this frame in `0.0..=1.0`.
    #[must_use]
    pub fn rms_level(&self) -> f32 {
        crate::rms_level_f32(&self.samples)
    }
}

/// One captured window of interleaved 16-bit samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    samples: Vec<i16>,
}

impl AudioFrame {
    /// Construct a frame from owned PCM samples.
    #[must_use]
    pub const fn new(samples: Vec<i16>) -> Self {
        Self { samples }
    }

    /// Quantize normalized `f32` samples (`[-1.0, 1.0]`) into an `i16` frame.
    #[must_use]
    pub fn from_f32(samples: &[f32]) -> Self {
        let mut out = vec![0_i16; samples.len()];
        f32_slice_to_i16(samples, &mut out);
        Self { samples: out }
    }

    /// One canonical 10 ms silent frame (160 zero samples at 16 kHz mono).
    #[must_use]
    pub fn silence() -> Self {
        Self {
            samples: vec![0; FRAME_SAMPLES],
        }
    }

    pub(crate) const fn from_samples(samples: Vec<i16>) -> Self {
        Self { samples }
    }

    /// Samples in this window, interleaved when [`AudioFormat::channels`] is
    /// greater than one. [`AudioFormat::WAKE`] frames are mono, so the slice
    /// is the waveform.
    #[must_use]
    pub fn samples(&self) -> &[i16] {
        &self.samples
    }

    /// Convert samples to normalized `f32` values in `[-1.0, 1.0]`.
    #[must_use]
    pub fn to_f32_vec(&self) -> Vec<f32> {
        let mut out = vec![0.0_f32; self.samples.len()];
        i16_slice_to_f32(&self.samples, &mut out);
        out
    }

    /// Convert a canonical 160-sample frame into a fixed-size `f32` array.
    ///
    /// Returns `None` if `self.len() != FRAME_SAMPLES`.
    #[must_use]
    pub fn to_f32_array(&self) -> Option<[f32; FRAME_SAMPLES]> {
        if self.samples.len() != FRAME_SAMPLES {
            return None;
        }
        let mut out = [0.0_f32; FRAME_SAMPLES];
        i16_slice_to_f32(&self.samples, &mut out);
        Some(out)
    }

    /// Number of samples in this frame.
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Whether this frame contains zero samples.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AudioFormat, AudioFrame, CHANNELS, CapturedFrame, FRAME_SAMPLES, SAMPLE_RATE_HZ,
        f32_to_i16, i16_to_f32,
    };

    #[test]
    fn wake_format_is_16khz_mono_10ms() {
        assert_eq!(AudioFormat::WAKE.sample_rate_hz(), SAMPLE_RATE_HZ);
        assert_eq!(AudioFormat::WAKE.channels(), CHANNELS);
        assert_eq!(AudioFormat::WAKE.frame_samples(), FRAME_SAMPLES);
        assert_eq!(FRAME_SAMPLES, 160);
    }

    #[test]
    fn silence_frame_is_160_zero_samples() {
        let frame = AudioFrame::silence();
        assert_eq!(frame.len(), FRAME_SAMPLES);
        assert!(!frame.is_empty());
        assert!(frame.samples().iter().all(|&s| s == 0));
    }

    #[test]
    fn i16_f32_roundtrip_and_saturation() {
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), i16::MAX);
        assert_eq!(f32_to_i16(-1.0), i16::MIN);
        assert_eq!(f32_to_i16(2.5), i16::MAX);
        assert_eq!(f32_to_i16(-2.5), i16::MIN);
        assert_eq!(f32_to_i16(f32::NAN), 0);

        for sample in [-32_768_i16, -16_384, -1, 0, 1, 16_384, 32_767] {
            let f = i16_to_f32(sample);
            assert!((-1.0..=1.0).contains(&f));
            let back = f32_to_i16(f);
            assert!((i32::from(back) - i32::from(sample)).abs() <= 1);
        }
    }

    #[test]
    fn captured_frame_converts_to_and_from_audio_frame() {
        let mut samples = [0.0_f32; FRAME_SAMPLES];
        samples[0] = 0.5;
        samples[1] = -0.25;
        let captured = CapturedFrame::new(42, 420_000, samples);
        let i16_frame = captured.to_i16_frame();
        assert_eq!(i16_frame.len(), FRAME_SAMPLES);
        let roundtrip = i16_frame.to_f32_array().expect("canonical length");
        assert!((roundtrip[0] - 0.5).abs() < 1e-3);
        assert!((roundtrip[1] + 0.25).abs() < 1e-3);
    }
}
