//! PCM windows shared by every capture and processing stage.
//!
//! [`AudioFormat::WAKE`] is 16 kHz mono `i16`. The canonical Phase-1 processing
//! frame is 10 ms = [`FRAME_SAMPLES`] (160) samples, matching WebRTC AEC3 and
//! on-device wake / VAD pipelines.

/// Canonical Phase-1 audio sample rate in Hz.
pub const SAMPLE_RATE_HZ: u32 = 16_000;

/// Canonical Phase-1 channel count (mono).
pub const CHANNELS: u16 = 1;

/// Canonical Phase-1 frame duration in milliseconds.
pub const FRAME_DURATION_MS: u32 = 10;

/// Canonical Phase-1 frame length in samples (10 ms at 16 kHz mono).
pub const FRAME_SAMPLES: usize = 160;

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
    use super::{AudioFormat, AudioFrame, CHANNELS, FRAME_SAMPLES, SAMPLE_RATE_HZ};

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
}
