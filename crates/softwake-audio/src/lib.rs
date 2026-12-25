//! Cross-platform full-duplex audio, WebRTC AEC3, and procedural earcons.
//!
//! All internal DSP stages share Softwake's canonical format: **16 kHz mono,
//! 10 ms frames** ([`FRAME_SAMPLES`] = 160 samples, `f32` in `[-1.0, 1.0]` with
//! lossless conversion helpers to/from `i16` [`AudioFrame`]).
//!
//! - [`AudioCapture`], [`AudioPlayback`], and [`AudioDuplex`] define the
//!   lock-free audio boundary.
//! - [`CpalDuplex`] (compiled unconditionally on Windows/macOS and behind
//!   feature `cpal-native` on Linux/BSD) binds native OS audio via `cpal` +
//!   `ringbuf` with zero heap allocations or mutexes in audio callbacks.
//! - [`EchoCanceller`] and [`FullDuplexProcessor`] wrap pure-Rust WebRTC AEC3
//!   (`aec3`) to cancel speaker output from microphone capture during barge-in.
//! - [`Earcon`] synthesizes local click-free transition chimes without external
//!   media-player subprocesses.
//! - [`MockAudioDuplex`] provides a deterministic lock-free test double.

#[cfg(all(
    feature = "cpal-native",
    not(any(target_os = "windows", target_os = "macos"))
))]
extern crate cpal;
#[cfg(any(target_os = "windows", target_os = "macos"))]
extern crate cpal_platform as cpal;

mod aec;
#[cfg(any(feature = "cpal-native", target_os = "windows", target_os = "macos"))]
mod cpal_duplex;
mod device;
mod earcons;
mod error;
mod frame;
mod level;
mod mock;
mod resampler;
pub mod ring;
mod traits;

pub use aec::{AecMetrics, EchoCanceller, FullDuplexProcessor, ProcessedFrame};
#[cfg(any(feature = "cpal-native", target_os = "windows", target_os = "macos"))]
pub use cpal_duplex::{CpalConfig, CpalDuplex};
pub use device::{AudioDeviceDirection, AudioDeviceInfo, list_audio_devices};
pub use earcons::Earcon;
pub use error::AudioError;
pub use frame::{
    AudioFormat, AudioFrame, CHANNELS, CapturedFrame, FRAME_DURATION_MS, FRAME_DURATION_US,
    FRAME_SAMPLES, SAMPLE_RATE_HZ, f32_slice_to_i16, f32_to_i16, i16_slice_to_f32, i16_to_f32,
};
pub use level::{rms_level, rms_level_f32};
pub use mock::{MockAudioCapture, MockAudioDuplex};
pub use resampler::{
    StreamingResampler, downmix_interleaved_to_mono, resample_mono, upmix_mono_to_interleaved,
};
pub use ring::{
    DEFAULT_CAPTURE_RING_FRAMES, DEFAULT_PLAYBACK_RING_FRAMES, DEFAULT_RENDER_REF_RING_FRAMES,
    PlaybackControl, PlaybackFrame,
};
pub use traits::{AudioCapture, AudioDuplex, AudioPlayback};

#[cfg(test)]
mod tests {
    use super::{AudioCapture, AudioFormat, AudioFrame, FRAME_SAMPLES, MockAudioCapture};

    fn start_then_stop<C: AudioCapture>(capture: &mut C) -> Result<(), C::Error> {
        capture.start()?;
        capture.stop()
    }

    #[test]
    fn mock_implements_the_trait() {
        let mut mock = MockAudioCapture::default();
        assert_eq!(mock.format(), AudioFormat::WAKE);
        start_then_stop(&mut mock).expect("mock cannot fail");
        assert!(!mock.is_running());
        assert!(AudioCapture::poll_frame(&mut mock).expect("poll").is_none());

        mock.start().expect("restart");
        let silence = [0_i16; FRAME_SAMPLES];
        assert!(mock.push_frame(&silence));
        let frame: AudioFrame = AudioCapture::poll_frame(&mut mock)
            .expect("poll")
            .expect("frame");
        assert_eq!(frame.len(), FRAME_SAMPLES);
        assert_eq!(frame.samples(), &silence);
    }
}
