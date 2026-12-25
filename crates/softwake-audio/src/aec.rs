//! Pure-Rust WebRTC AEC3 acoustic echo cancellation and full-duplex DSP processor.
//!
//! Wraps [`aec3`] configured at Softwake's canonical 16 kHz mono 10 ms frame
//! geometry ([`FRAME_SAMPLES`] = 160 samples) with pre-allocated scratch
//! buffers so steady-state frame processing performs zero heap allocations.

use aec3::api::config::EchoCanceller3Config;
use aec3::api::control::EchoControl;
use aec3::audio_processing::aec3::echo_canceller3::EchoCanceller3;
use aec3::audio_processing::audio_buffer::AudioBuffer;
use aec3::audio_processing::stream_config::StreamConfig;

use crate::{AudioDuplex, CapturedFrame, FRAME_SAMPLES, SAMPLE_RATE_HZ};

/// Diagnostic metrics reported by [`EchoCanceller`] after processing a frame.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AecMetrics {
    /// Echo Return Loss (ERL) in dB (far-end to near-end acoustic coupling).
    pub echo_return_loss_db: f64,
    /// Echo Return Loss Enhancement (ERLE) in dB (suppression achieved by AEC3).
    pub echo_return_loss_enhancement_db: f64,
    /// Estimated acoustic render-to-capture delay in milliseconds.
    pub delay_ms: i32,
    /// Whether AEC3 is actively processing and modifying the capture signal.
    pub active_processing: bool,
}

/// Pure-Rust WebRTC AEC3 wrapper operating on canonical 16 kHz mono 10 ms frames.
pub struct EchoCanceller {
    aec: EchoCanceller3,
    stream_config: StreamConfig,
    render_buf: AudioBuffer,
    capture_buf: AudioBuffer,
    initial_delay_ms: Option<i32>,
}

impl std::fmt::Debug for EchoCanceller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EchoCanceller")
            .field("sample_rate_hz", &SAMPLE_RATE_HZ)
            .field("frame_samples", &FRAME_SAMPLES)
            .field("initial_delay_ms", &self.initial_delay_ms)
            .finish_non_exhaustive()
    }
}

impl Default for EchoCanceller {
    fn default() -> Self {
        Self::new()
    }
}

impl EchoCanceller {
    /// Create an AEC3 instance for canonical 16 kHz mono 10 ms frames.
    #[must_use]
    pub fn new() -> Self {
        Self::build(None)
    }

    /// Create an AEC3 instance seeded with an external render-to-capture delay
    /// estimate in milliseconds.
    #[must_use]
    pub fn with_initial_delay_ms(delay_ms: i32) -> Self {
        Self::build(Some(delay_ms))
    }

    fn build(initial_delay_ms: Option<i32>) -> Self {
        let rate = SAMPLE_RATE_HZ as usize;
        let stream_config = StreamConfig::new(rate, 1, false);
        let render_buf = AudioBuffer::from_sample_rates(rate, 1, rate, 1, rate);
        let capture_buf = AudioBuffer::from_sample_rates(rate, 1, rate, 1, rate);
        let aec = build_aec3(initial_delay_ms);

        Self {
            aec,
            stream_config,
            render_buf,
            capture_buf,
            initial_delay_ms,
        }
    }

    /// Update the external render-to-capture audio buffer delay estimate in ms.
    pub fn set_delay_ms(&mut self, delay_ms: i32) {
        self.initial_delay_ms = Some(delay_ms);
        self.aec.set_audio_buffer_delay(delay_ms);
    }

    /// Feed one 10 ms (`160`-sample) 16 kHz mono far-end speaker reference frame.
    ///
    /// Samples are normalized `f32` in `[-1.0, 1.0]`.
    pub fn feed_render_frame(&mut self, far_end: &[f32; FRAME_SAMPLES]) {
        let input = [far_end.as_slice()];
        self.render_buf.copy_from(&input, &self.stream_config);
        self.aec.analyze_render(&mut self.render_buf);
    }

    /// Process one 10 ms (`160`-sample) 16 kHz mono microphone frame, writing
    /// the echo-cancelled signal into `out` and returning current [`AecMetrics`].
    pub fn process_capture_frame(
        &mut self,
        near_end: &[f32; FRAME_SAMPLES],
        out: &mut [f32; FRAME_SAMPLES],
    ) -> AecMetrics {
        let input = [near_end.as_slice()];
        self.capture_buf.copy_from(&input, &self.stream_config);
        self.aec.analyze_capture(&mut self.capture_buf);
        self.aec.process_capture(&mut self.capture_buf, false);

        let mut output = [out.as_mut_slice()];
        self.capture_buf
            .copy_to_stream(&self.stream_config, &mut output);

        let raw = self.aec.metrics();
        AecMetrics {
            echo_return_loss_db: raw.echo_return_loss,
            echo_return_loss_enhancement_db: raw.echo_return_loss_enhancement,
            delay_ms: raw.delay_ms,
            active_processing: self.aec.active_processing(),
        }
    }

    /// Reset internal AEC3 adaptive filter and delay-estimator state (e.g. on
    /// audio stream restart or device change).
    pub fn reset(&mut self) {
        tracing::debug!(
            initial_delay_ms = ?self.initial_delay_ms,
            "resetting AEC3 state"
        );
        self.aec = build_aec3(self.initial_delay_ms);
        self.render_buf.channel_mut(0).fill(0.0);
        self.capture_buf.channel_mut(0).fill(0.0);
    }
}

fn build_aec3(initial_delay_ms: Option<i32>) -> EchoCanceller3 {
    #[allow(clippy::cast_possible_wrap, reason = "16_000 Hz fits cleanly in i32")]
    let mut aec = EchoCanceller3::with_multichannel_config(
        EchoCanceller3Config::default(),
        None,
        SAMPLE_RATE_HZ as i32,
        1,
        1,
    );
    if let Some(delay_ms) = initial_delay_ms {
        aec.set_audio_buffer_delay(delay_ms);
    }
    aec
}

/// Echo-cancelled capture frame together with AEC metrics for the DSP thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcessedFrame {
    /// Echo-cancelled 16 kHz mono 10 ms frame (preserving sequence & timestamp).
    pub frame: CapturedFrame,
    /// Snapshot of AEC3 metrics after processing this frame.
    pub metrics: AecMetrics,
    /// Number of far-end reference frames drained before this capture frame.
    pub render_frames_fed: usize,
}

/// Full-duplex DSP front-end combining capture polling, far-end AEC reference
/// draining, and [`EchoCanceller`] processing in a single call.
#[derive(Debug, Default)]
pub struct FullDuplexProcessor {
    aec: EchoCanceller,
}

impl FullDuplexProcessor {
    /// Construct a processor wrapping an [`EchoCanceller`].
    #[must_use]
    pub const fn new(aec: EchoCanceller) -> Self {
        Self { aec }
    }

    /// Drain all pending far-end reference frames from `duplex` into AEC3,
    /// then pull and echo-cancel the next capture frame if available.
    ///
    /// # Errors
    ///
    /// Propagates any capture error returned by `duplex`.
    pub fn process_next<D: AudioDuplex>(
        &mut self,
        duplex: &mut D,
    ) -> Result<Option<ProcessedFrame>, D::Error> {
        let mut render_frames_fed = 0usize;
        while let Some(far_end) = duplex.poll_render_reference() {
            self.aec.feed_render_frame(&far_end);
            render_frames_fed += 1;
        }

        let Some(captured) = duplex.poll_capture_frame()? else {
            return Ok(None);
        };

        let mut clean = [0.0_f32; FRAME_SAMPLES];
        let metrics = self
            .aec
            .process_capture_frame(&captured.samples, &mut clean);

        Ok(Some(ProcessedFrame {
            frame: CapturedFrame::new(captured.sequence, captured.timestamp_us, clean),
            metrics,
            render_frames_fed,
        }))
    }

    /// Reset internal AEC3 adaptive filter state.
    pub fn reset(&mut self) {
        self.aec.reset();
    }

    /// Borrow the inner [`EchoCanceller`].
    #[must_use]
    pub const fn aec(&self) -> &EchoCanceller {
        &self.aec
    }

    /// Mutably borrow the inner [`EchoCanceller`].
    pub const fn aec_mut(&mut self) -> &mut EchoCanceller {
        &mut self.aec
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::EchoCanceller;
    use crate::{FRAME_SAMPLES, rms_level_f32};

    /// Deterministic xorshift64 PRNG -> colored speech-like noise (one-pole LPF).
    fn generate_colored_speech_like_signal(num_samples: usize) -> Vec<f32> {
        let mut state: u64 = 0x5EED_CAFE_BABE_1234;
        let mut out = Vec::with_capacity(num_samples);
        let mut lp1 = 0.0_f32;
        let mut lp2 = 0.0_f32;

        for i in 0..num_samples {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Uniform in [-1.0, 1.0].
            #[allow(clippy::cast_precision_loss, reason = "deterministic test PRNG")]
            let white = ((state >> 40) as f32 / ((1_u32 << 24) as f32)) * 2.0 - 1.0;

            // Two-stage low-pass + speech-like envelope modulation (3.5 Hz syllable cadence).
            lp1 = 0.72 * lp1 + 0.28 * white;
            lp2 = 0.65 * lp2 + 0.35 * lp1;
            #[allow(clippy::cast_precision_loss, reason = "test index")]
            let env =
                0.55 + 0.45 * (2.0 * std::f32::consts::PI * 3.5 * (i as f32) / 16_000.0).sin();
            out.push((lp2 * env * 1.4).clamp(-0.85, 0.85));
        }
        out
    }

    #[test]
    fn aec3_suppresses_delayed_attenuated_echo() {
        // 2.0 seconds of speech-like colored noise (200 frames of 10 ms).
        const TOTAL_FRAMES: usize = 200;
        const DELAY_SAMPLES: usize = 320; // 20 ms acoustic delay at 16 kHz
        const ECHO_GAIN: f32 = 0.5;

        let far_end = generate_colored_speech_like_signal(TOTAL_FRAMES * FRAME_SAMPLES);
        let mut delay_line: VecDeque<f32> = VecDeque::from(vec![0.0_f32; DELAY_SAMPLES]);

        let mut aec = EchoCanceller::with_initial_delay_ms(20);
        let mut raw_echo_tail = Vec::new();
        let mut clean_out_tail = Vec::new();
        let mut last_metrics = None;

        for frame_idx in 0..TOTAL_FRAMES {
            let offset = frame_idx * FRAME_SAMPLES;
            let mut render_frame = [0.0_f32; FRAME_SAMPLES];
            render_frame.copy_from_slice(&far_end[offset..offset + FRAME_SAMPLES]);

            let mut near_end = [0.0_f32; FRAME_SAMPLES];
            for (dst, &r) in near_end.iter_mut().zip(render_frame.iter()) {
                delay_line.push_back(r);
                let delayed = delay_line.pop_front().unwrap_or(0.0);
                *dst = delayed * ECHO_GAIN;
            }

            aec.feed_render_frame(&render_frame);
            let mut clean = [0.0_f32; FRAME_SAMPLES];
            let metrics = aec.process_capture_frame(&near_end, &mut clean);
            last_metrics = Some(metrics);

            // Measure steady-state echo suppression over the second half (1.0 s..2.0 s).
            if frame_idx >= 100 {
                raw_echo_tail.extend_from_slice(&near_end);
                clean_out_tail.extend_from_slice(&clean);
            }
        }

        let raw_rms = rms_level_f32(&raw_echo_tail);
        let clean_rms = rms_level_f32(&clean_out_tail);
        let attenuation_db = 20.0 * (raw_rms / clean_rms.max(1e-7)).log10();

        assert!(raw_rms > 0.05, "raw echo RMS unexpectedly tiny: {raw_rms}");
        assert!(
            clean_rms < raw_rms * 0.25,
            "AEC3 did not converge enough: raw_rms={raw_rms:.4}, clean_rms={clean_rms:.4}, attenuation_db={attenuation_db:.1} dB, metrics={last_metrics:?}"
        );
        assert!(
            attenuation_db >= 12.0,
            "expected >= 12 dB echo attenuation, got {attenuation_db:.1} dB (raw={raw_rms:.4}, clean={clean_rms:.4})"
        );

        // Verify reset() succeeds cleanly and subsequent silence stays finite.
        aec.reset();
        let silence = [0.0_f32; FRAME_SAMPLES];
        let mut out = [0.0_f32; FRAME_SAMPLES];
        aec.feed_render_frame(&silence);
        let _ = aec.process_capture_frame(&silence, &mut out);
        assert!(out.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn aec3_preserves_nearend_speech_during_barge_in_double_talk() {
        const TOTAL_FRAMES: usize = 220;
        const BARGE_START_FRAME: usize = 140;
        const DELAY_SAMPLES: usize = 320; // 20 ms
        const ECHO_GAIN: f32 = 0.45;

        let far_end = generate_colored_speech_like_signal(TOTAL_FRAMES * FRAME_SAMPLES);
        let mut delay_line: VecDeque<f32> = VecDeque::from(vec![0.0_f32; DELAY_SAMPLES]);
        let mut aec = EchoCanceller::with_initial_delay_ms(20);

        let mut quiet_tail = Vec::new();
        let mut barge_tail = Vec::new();

        for frame_idx in 0..TOTAL_FRAMES {
            let offset = frame_idx * FRAME_SAMPLES;
            let mut render_frame = [0.0_f32; FRAME_SAMPLES];
            render_frame.copy_from_slice(&far_end[offset..offset + FRAME_SAMPLES]);

            let mut near_end = [0.0_f32; FRAME_SAMPLES];
            for (i, (dst, &r)) in near_end.iter_mut().zip(render_frame.iter()).enumerate() {
                delay_line.push_back(r);
                let echo = delay_line.pop_front().unwrap_or(0.0) * ECHO_GAIN;
                let user_voice = if frame_idx >= BARGE_START_FRAME {
                    #[allow(clippy::cast_precision_loss, reason = "test sample index")]
                    let t = ((offset + i) as f32) / 16_000.0;
                    // Synthetic voiced fundamental + harmonics (barge-in speech).
                    0.22 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                        + 0.14 * (2.0 * std::f32::consts::PI * 660.0 * t).sin()
                } else {
                    0.0
                };
                *dst = (echo + user_voice).clamp(-1.0, 1.0);
            }

            aec.feed_render_frame(&render_frame);
            let mut clean = [0.0_f32; FRAME_SAMPLES];
            let _ = aec.process_capture_frame(&near_end, &mut clean);

            if (100..BARGE_START_FRAME).contains(&frame_idx) {
                quiet_tail.extend_from_slice(&clean);
            } else if frame_idx >= BARGE_START_FRAME + 10 {
                barge_tail.extend_from_slice(&clean);
            }
        }

        let quiet_rms = rms_level_f32(&quiet_tail);
        let barge_rms = rms_level_f32(&barge_tail);
        assert!(
            barge_rms > quiet_rms * 3.0 && barge_rms > 0.08,
            "barge-in near-end voice was over-suppressed: quiet_rms={quiet_rms:.4}, barge_rms={barge_rms:.4}"
        );
    }
}
