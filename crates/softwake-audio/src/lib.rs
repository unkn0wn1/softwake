//! Audio capture boundary.
//!
//! Callers depend on [`AudioCapture`]. [`MockAudioCapture`] is the in-memory
//! backend for tests and the Phase-1 skeleton. Native full-duplex `cpal` I/O,
//! ring buffers, WebRTC `aec3`, and earcons land in PR 2 (see ADR-0054).
//!
//! [`AudioFormat::WAKE`] is 16 kHz mono `i16` with 10 ms frames
//! ([`FRAME_SAMPLES`] = 160 samples). [`rms_level`] maps a frame to `0.0..=1.0`
//! for HUD / status telemetry without shipping raw PCM.

mod frame;
mod level;
mod mock;
mod traits;

pub use frame::{
    AudioFormat, AudioFrame, CHANNELS, FRAME_DURATION_MS, FRAME_SAMPLES, SAMPLE_RATE_HZ,
};
pub use level::rms_level;
pub use mock::MockAudioCapture;
pub use traits::AudioCapture;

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
