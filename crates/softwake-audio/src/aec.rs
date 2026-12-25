//! Pure-Rust WebRTC AEC3 acoustic echo cancellation and full-duplex DSP processor.
//!
//! Wraps [`aec3`] configured at Softwake's canonical 16 kHz mono 10 ms frame
//! geometry ([`FRAME_SAMPLES`] = 160 samples) with pre-allocated scratch
//! buffers so steady-state frame processing performs zero heap allocations.

use aec3::api::config::EchoCanceller3Config;
use aec3::api::control::EchoControl;
use aec3::audio_processing::aec3::echo_canceller3::EchoCanceller3;
use aec3::audio_processing::audio_buffer::AudioBuffer;
use aec3::audio_processing::high_pass_filter::HighPassFilter;
use aec3::audio_processing::stream_config::StreamConfig;

use crate::{AudioDuplex, CapturedFrame, FRAME_SAMPLES, SAMPLE_RATE_HZ, rms_level_f32};

/// Maximum render backlog frames kept before dropping stale overflow frames.
const MAX_RENDER_BACKLOG_FRAMES: usize = 6;

/// Maximum far-end reference frames fed into `analyze_render` per capture tick.
const MAX_RENDER_FRAMES_PER_CAPTURE_TICK: usize = 2;

/// Minimum change in live OS stream delay (ms) before updating AEC3's delay hint.
const AUTO_DELAY_UPDATE_HYSTERESIS_MS: i32 = 10;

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
    /// Minimum consecutive render calls between capture calls.
    pub render_jitter_min: i32,
    /// Maximum consecutive render calls between capture calls.
    pub render_jitter_max: i32,
    /// Minimum consecutive capture calls between render calls.
    pub capture_jitter_min: i32,
    /// Maximum consecutive capture calls between render calls.
    pub capture_jitter_max: i32,
}

/// Pure-Rust WebRTC AEC3 wrapper operating on canonical 16 kHz mono 10 ms frames.
pub struct EchoCanceller {
    aec: EchoCanceller3,
    hpf: HighPassFilter,
    hpf_scratch: Vec<Vec<f32>>,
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
        #[allow(clippy::cast_possible_wrap, reason = "16_000 Hz fits cleanly in i32")]
        let hpf = HighPassFilter::new(SAMPLE_RATE_HZ as i32, 1);
        let hpf_scratch = vec![vec![0.0_f32; FRAME_SAMPLES]];

        Self {
            aec,
            hpf,
            hpf_scratch,
            stream_config,
            render_buf,
            capture_buf,
            initial_delay_ms,
        }
    }

    /// Configured external delay hint in milliseconds, if set.
    #[must_use]
    pub const fn initial_delay_ms(&self) -> Option<i32> {
        self.initial_delay_ms
    }

    /// Update the external render-to-capture audio buffer delay estimate in ms.
    pub fn set_delay_ms(&mut self, delay_ms: i32) {
        self.initial_delay_ms = Some(delay_ms);
        self.aec.set_audio_buffer_delay(delay_ms);
    }

    /// Clear any manual external delay override so automatic delay estimation resumes.
    pub fn clear_delay_ms(&mut self) {
        self.initial_delay_ms = None;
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
        // Apply WebRTC 16 kHz DC/sub-sonic high-pass filter using pre-allocated scratch.
        self.hpf_scratch[0].copy_from_slice(near_end);
        self.hpf.process(&mut self.hpf_scratch);

        let input = [self.hpf_scratch[0].as_slice()];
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
            render_jitter_min: raw.render_jitter_min,
            render_jitter_max: raw.render_jitter_max,
            capture_jitter_min: raw.capture_jitter_min,
            capture_jitter_max: raw.capture_jitter_max,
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
        self.hpf.reset();
        self.hpf_scratch[0].fill(0.0);
        self.render_buf.channel_mut(0).fill(0.0);
        self.capture_buf.channel_mut(0).fill(0.0);
    }
}

fn build_aec3(initial_delay_ms: Option<i32>) -> EchoCanceller3 {
    let mut cfg = EchoCanceller3Config::default();
    cfg.echo_removal_control.has_clock_drift = true;
    cfg.filter.high_pass_filter_echo_reference = true;

    #[allow(clippy::cast_possible_wrap, reason = "16_000 Hz fits cleanly in i32")]
    let mut aec = EchoCanceller3::with_multichannel_config(cfg, None, SAMPLE_RATE_HZ as i32, 1, 1);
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
    /// Number of far-end reference frames fed before this capture frame.
    pub render_frames_fed: usize,
    /// RMS amplitude of the raw microphone capture frame before AEC3.
    pub raw_capture_rms: f32,
    /// RMS amplitude of the far-end render reference frame fed alongside this tick (`0.0` if none).
    pub render_ref_rms: f32,
    /// RMS amplitude of the echo-cancelled output frame.
    pub clean_rms: f32,
}

/// Full-duplex DSP front-end combining capture polling, capture-paced far-end
/// AEC reference feeding, and [`EchoCanceller`] processing in a single call.
#[derive(Debug, Default)]
pub struct FullDuplexProcessor {
    aec: EchoCanceller,
    manual_delay_override: bool,
    last_auto_delay_ms: Option<i32>,
}

impl FullDuplexProcessor {
    /// Construct a processor wrapping an [`EchoCanceller`].
    #[must_use]
    pub const fn new(aec: EchoCanceller) -> Self {
        let manual_delay_override = aec.initial_delay_ms.is_some();
        Self {
            aec,
            manual_delay_override,
            last_auto_delay_ms: None,
        }
    }

    /// Poll the next capture frame FIRST, then feed far-end reference audio
    /// paced 1:1 with capture (never draining `render_ref` when no capture frame
    /// is ready), and return the echo-cancelled [`ProcessedFrame`].
    ///
    /// # Errors
    ///
    /// Propagates any capture error returned by `duplex`.
    pub fn process_next<D: AudioDuplex>(
        &mut self,
        duplex: &mut D,
    ) -> Result<Option<ProcessedFrame>, D::Error> {
        // Pull capture FIRST so we never starve or burst-drain render_ref when idle.
        let Some(captured) = duplex.poll_capture_frame()? else {
            return Ok(None);
        };

        // Seed or update AEC3 delay hint from live OS stream timestamps unless overridden.
        if !self.manual_delay_override {
            if let Some(delay_ms) = duplex.estimated_delay_ms() {
                if delay_ms > 0 {
                    let should_update = self.last_auto_delay_ms.is_none_or(|prev| {
                        (delay_ms - prev).abs() >= AUTO_DELAY_UPDATE_HYSTERESIS_MS
                    });
                    if should_update {
                        self.aec.set_delay_ms(delay_ms);
                        self.last_auto_delay_ms = Some(delay_ms);
                    }
                }
            }
        }

        // Keep render feeding strictly paced 1:1 with capture. Compare render queue depth
        // against remaining capture queue depth so bursts where BOTH queues buffered frames
        // together stay 1:1 without dropping needed reference frames; only drop stale excess
        // if render ran ahead of capture by more than MAX_RENDER_BACKLOG_FRAMES.
        let buffered_render = duplex.buffered_render_frames();
        let expected_render = duplex.buffered_capture_frames().saturating_add(1);
        let max_allowed_render = expected_render.saturating_add(MAX_RENDER_BACKLOG_FRAMES);
        let target_feed = if buffered_render > max_allowed_render {
            let excess = buffered_render - max_allowed_render;
            for _ in 0..excess {
                if duplex.poll_render_reference().is_none() {
                    break;
                }
            }
            MAX_RENDER_FRAMES_PER_CAPTURE_TICK
        } else {
            1
        };

        let mut render_frames_fed = 0usize;
        let mut render_ref_rms = 0.0_f32;
        for _ in 0..target_feed {
            let Some(far_end) = duplex.poll_render_reference() else {
                break;
            };
            render_ref_rms = render_ref_rms.max(rms_level_f32(&far_end));
            self.aec.feed_render_frame(&far_end);
            render_frames_fed += 1;
        }

        let raw_capture_rms = rms_level_f32(&captured.samples);
        let mut clean = [0.0_f32; FRAME_SAMPLES];
        let metrics = self
            .aec
            .process_capture_frame(&captured.samples, &mut clean);
        let clean_rms = rms_level_f32(&clean);

        Ok(Some(ProcessedFrame {
            frame: CapturedFrame::new(captured.sequence, captured.timestamp_us, clean),
            metrics,
            render_frames_fed,
            raw_capture_rms,
            render_ref_rms,
            clean_rms,
        }))
    }

    /// Reset internal AEC3 adaptive filter state.
    pub fn reset(&mut self) {
        self.aec.reset();
        if !self.manual_delay_override {
            self.last_auto_delay_ms = None;
        }
    }

    /// Update or clear the manual AEC3 render-to-capture delay override in ms.
    pub fn set_manual_delay_ms(&mut self, delay_ms: Option<i32>) {
        if let Some(ms) = delay_ms {
            self.manual_delay_override = true;
            self.aec.set_delay_ms(ms);
        } else {
            self.manual_delay_override = false;
            self.last_auto_delay_ms = None;
            self.aec.clear_delay_ms();
        }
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

    use super::{EchoCanceller, FullDuplexProcessor};
    use crate::{AudioDuplex, AudioPlayback, FRAME_SAMPLES, MockAudioDuplex, rms_level_f32};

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

    #[test]
    fn processor_does_not_drain_render_ref_when_no_capture_frame_ready() {
        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");
        let gen0 = duplex.generation();
        duplex
            .enqueue_16k(&[0.25_f32; FRAME_SAMPLES * 4], gen0)
            .expect("enqueue");
        for _ in 0..4 {
            let _ = duplex.step_render_frame();
        }
        assert_eq!(duplex.buffered_render_frames(), 4);

        let mut processor = FullDuplexProcessor::new(EchoCanceller::new());
        // No capture frame injected -> process_next MUST return None without touching render_ref.
        assert!(processor.process_next(&mut duplex).expect("poll").is_none());
        assert_eq!(
            duplex.buffered_render_frames(),
            4,
            "render_ref must remain intact when capture queue is empty"
        );
    }

    #[test]
    fn processor_paces_render_ref_one_to_one_and_bounds_backlog_overflow() {
        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");
        let gen0 = duplex.generation();

        // Buffer 5 render frames (<= 6 backlog cap) with distinct amplitudes.
        for i in 1..=5_u8 {
            let amp = f32::from(i) * 0.1;
            duplex
                .enqueue_16k(&[amp; FRAME_SAMPLES], gen0)
                .expect("enqueue");
            let _ = duplex.step_render_frame();
        }
        assert_eq!(duplex.buffered_render_frames(), 5);

        let mut processor = FullDuplexProcessor::new(EchoCanceller::new());
        for expected_idx in 1..=5_u8 {
            assert!(duplex.inject_capture_frame(&[0.05_f32; FRAME_SAMPLES]));
            let processed = processor
                .process_next(&mut duplex)
                .expect("process")
                .expect("frame");
            assert_eq!(
                processed.render_frames_fed, 1,
                "must feed exactly 1 render frame per capture tick"
            );
            let expected_rms = f32::from(expected_idx) * 0.1;
            assert!(
                (processed.render_ref_rms - expected_rms).abs() < 1e-4,
                "tick {expected_idx}: got render_ref_rms={}, want {expected_rms}",
                processed.render_ref_rms
            );
        }
        assert_eq!(duplex.buffered_render_frames(), 0);

        // If BOTH capture and render buffer 10 frames together (e.g. brief DSP stall),
        // render is NOT ahead of capture, so all 10 pairs process strictly 1:1 with zero drops.
        duplex
            .enqueue_16k(&[0.25_f32; FRAME_SAMPLES * 10], gen0)
            .expect("enqueue paired burst");
        for _ in 0..10 {
            let _ = duplex.step_render_frame();
            assert!(duplex.inject_capture_frame(&[0.05_f32; FRAME_SAMPLES]));
        }
        for _ in 0..10 {
            let paired = processor
                .process_next(&mut duplex)
                .expect("paired process")
                .expect("paired frame");
            assert_eq!(paired.render_frames_fed, 1);
        }
        assert_eq!(duplex.buffered_render_frames(), 0);

        // Now simulate a 20-frame render overflow burst (20 render vs 1 capture):
        // must NOT dump 20 frames into analyze_render!
        duplex
            .enqueue_16k(&[0.3_f32; FRAME_SAMPLES * 20], gen0)
            .expect("enqueue burst");
        for _ in 0..20 {
            let _ = duplex.step_render_frame();
        }
        assert_eq!(duplex.buffered_render_frames(), 20);
        assert!(duplex.inject_capture_frame(&[0.05_f32; FRAME_SAMPLES]));
        let overflow_tick = processor
            .process_next(&mut duplex)
            .expect("overflow process")
            .expect("frame");
        assert!(
            overflow_tick.render_frames_fed <= 2,
            "must never dump burst into analyze_render (fed {})",
            overflow_tick.render_frames_fed
        );
        assert!(
            duplex.buffered_render_frames() <= 6,
            "stale render backlog must be bounded"
        );
    }

    #[test]
    fn aec3_with_clock_drift_and_hpf_achieves_positive_erle_and_auto_delay() {
        const TOTAL_FRAMES: usize = 240;
        const DELAY_SAMPLES: usize = 480; // 30 ms acoustic delay at 16 kHz
        const ECHO_GAIN: f32 = 0.5;

        let far_end = generate_colored_speech_like_signal(TOTAL_FRAMES * FRAME_SAMPLES);
        let mut delay_line: VecDeque<f32> = VecDeque::from(vec![0.0_f32; DELAY_SAMPLES]);

        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");
        duplex.set_simulated_delays_ms(Some(12), Some(18)); // 30 ms combined delay
        let gen0 = duplex.generation();

        let mut processor = FullDuplexProcessor::new(EchoCanceller::new());
        let mut max_erle_db = f64::NEG_INFINITY;
        let mut last_metrics = None;

        for frame_idx in 0..TOTAL_FRAMES {
            let offset = frame_idx * FRAME_SAMPLES;
            let mut render_frame = [0.0_f32; FRAME_SAMPLES];
            render_frame.copy_from_slice(&far_end[offset..offset + FRAME_SAMPLES]);

            let mut near_end = [0.0_f32; FRAME_SAMPLES];
            for (dst, &r) in near_end.iter_mut().zip(render_frame.iter()) {
                delay_line.push_back(r);
                let delayed = delay_line.pop_front().unwrap_or(0.0);
                // Add small DC offset to exercise the persistent HighPassFilter.
                *dst = (delayed * ECHO_GAIN + 0.04).clamp(-1.0, 1.0);
            }

            duplex.enqueue_16k(&render_frame, gen0).expect("enqueue");
            let _ = duplex.step_render_frame();
            assert!(duplex.inject_capture_frame(&near_end));

            let processed = processor
                .process_next(&mut duplex)
                .expect("process")
                .expect("frame");
            assert_eq!(processed.render_frames_fed, 1);
            if frame_idx >= 120 {
                max_erle_db = max_erle_db.max(processed.metrics.echo_return_loss_enhancement_db);
                last_metrics = Some(processed.metrics);
            }
        }

        assert_eq!(processor.aec().initial_delay_ms(), Some(30));
        assert!(
            max_erle_db > 3.0,
            "expected positive ERLE with clock_drift + HPF, got {max_erle_db:.2} dB (last={last_metrics:?})"
        );
    }
}
