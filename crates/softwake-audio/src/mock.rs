//! Deterministic in-memory audio backends for tests, CI, and offline verification.
//!
//! - [`MockAudioDuplex`] implements [`AudioDuplex`], [`AudioPlayback`], and
//!   [`AudioCapture`] on top of the exact same lock-free [`crate::ring`] queues
//!   and atomic barge-in generation counters used by native `cpal` audio.
//! - [`MockAudioCapture`] is retained as a minimal capture-only stand-in for
//!   existing daemon skeleton tests.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::resampler::resample_mono;
use crate::ring::{
    CaptureConsumer, CaptureProducer, DEFAULT_CAPTURE_RING_FRAMES, DEFAULT_PLAYBACK_RING_FRAMES,
    DEFAULT_RENDER_REF_RING_FRAMES, DuplexState, PlaybackConsumer, PlaybackControl,
    PlaybackProducer, RenderRefConsumer, RenderRefProducer, capture_ring, playback_ring,
    render_ref_ring,
};
use crate::{
    AudioCapture, AudioDuplex, AudioError, AudioFormat, AudioFrame, AudioPlayback, CapturedFrame,
    FRAME_SAMPLES, SAMPLE_RATE_HZ, i16_slice_to_f32,
};

/// Deterministic full-duplex audio stand-in backed by lock-free `ringbuf` queues.
///
/// Starts stopped. Call [`AudioDuplex::start`] before injecting capture frames.
#[allow(clippy::module_name_repetitions)]
pub struct MockAudioDuplex {
    running: bool,
    state: Arc<DuplexState>,
    capture_prod: CaptureProducer,
    capture_cons: CaptureConsumer,
    playback_prod: PlaybackProducer,
    playback_cons: PlaybackConsumer,
    render_ref_prod: RenderRefProducer,
    render_ref_cons: RenderRefConsumer,
    render_ref_accum: [f32; FRAME_SAMPLES],
    render_ref_accum_len: usize,
}

impl std::fmt::Debug for MockAudioDuplex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockAudioDuplex")
            .field("running", &self.running)
            .field("generation", &self.generation())
            .field("is_playing", &self.is_playing())
            .field("dropped_capture_frames", &self.dropped_capture_frames())
            .field("dropped_render_frames", &self.dropped_render_frames())
            .finish_non_exhaustive()
    }
}

impl Default for MockAudioDuplex {
    fn default() -> Self {
        Self::new()
    }
}

impl MockAudioDuplex {
    /// Construct a mock full-duplex device with default ring capacities
    /// (`256` capture frames = `2.56 s`, `512` playback frames, `256` ref frames).
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacities(
            DEFAULT_CAPTURE_RING_FRAMES,
            DEFAULT_PLAYBACK_RING_FRAMES,
            DEFAULT_RENDER_REF_RING_FRAMES,
        )
    }

    /// Construct a mock full-duplex device with explicit ring capacities in 10 ms frames.
    #[must_use]
    pub fn with_capacities(
        capture_frames: usize,
        playback_frames: usize,
        render_ref_frames: usize,
    ) -> Self {
        let state = DuplexState::new();
        let (capture_prod, capture_cons) = capture_ring(capture_frames, Arc::clone(&state));
        let (playback_prod, playback_cons) = playback_ring(playback_frames, Arc::clone(&state));
        let (render_ref_prod, render_ref_cons) =
            render_ref_ring(render_ref_frames, Arc::clone(&state));

        Self {
            running: false,
            state,
            capture_prod,
            capture_cons,
            playback_prod,
            playback_cons,
            render_ref_prod,
            render_ref_cons,
            render_ref_accum: [0.0_f32; FRAME_SAMPLES],
            render_ref_accum_len: 0,
        }
    }

    /// Pack played 16 kHz mono samples into exact 160-sample far-end reference
    /// frames without inserting trailing zeros on partial playback chunks.
    fn push_render_ref_samples(&mut self, samples: &[f32]) {
        let mut cursor = 0usize;
        while cursor < samples.len() {
            let need = FRAME_SAMPLES - self.render_ref_accum_len;
            let take = need.min(samples.len() - cursor);
            self.render_ref_accum[self.render_ref_accum_len..self.render_ref_accum_len + take]
                .copy_from_slice(&samples[cursor..cursor + take]);
            self.render_ref_accum_len += take;
            cursor += take;

            if self.render_ref_accum_len == FRAME_SAMPLES {
                let _ = self.render_ref_prod.push_frame(self.render_ref_accum);
                self.render_ref_accum_len = 0;
            }
        }
    }

    /// Inject simulated OS stream delay timestamps (for testing AEC3 auto-delay wiring).
    pub fn set_simulated_delays_ms(&self, input_ms: Option<i32>, output_ms: Option<i32>) {
        if let Some(in_ms) = input_ms {
            self.state.record_input_delay_ms(in_ms);
        }
        if let Some(out_ms) = output_ms {
            self.state.record_output_delay_ms(out_ms);
        }
    }

    /// Cloneable lock-free handle for inspecting playback state or triggering
    /// atomic barge-in flushes from another thread.
    #[must_use]
    pub fn playback_control(&self) -> PlaybackControl {
        PlaybackControl::new(Arc::clone(&self.state))
    }

    /// Inject one canonical 10 ms (`160`-sample) 16 kHz mono `f32` capture frame.
    ///
    /// Returns `false` if stopped or if the capture ring buffer is full (in which
    /// case `dropped_capture_frames()` increments without blocking or panicking).
    pub fn inject_capture_frame(&mut self, samples: &[f32; FRAME_SAMPLES]) -> bool {
        if !self.running {
            return false;
        }
        self.capture_prod.push_samples(*samples)
    }

    /// Inject one canonical 10 ms (`160`-sample) 16 kHz mono `i16` capture frame.
    pub fn inject_capture_i16(&mut self, samples: &[i16; FRAME_SAMPLES]) -> bool {
        let mut f32_samples = [0.0_f32; FRAME_SAMPLES];
        i16_slice_to_f32(samples, &mut f32_samples);
        self.inject_capture_frame(&f32_samples)
    }

    /// Simulate one 10 ms OS speaker callback tick: pops the next valid playback
    /// frame (or silence if idle/flushed), mirrors its valid played samples into
    /// the far-end AEC reference ring buffer via the sample-exact accumulator,
    /// and returns the rendered 16 kHz mono frame.
    pub fn step_render_frame(&mut self) -> [f32; FRAME_SAMPLES] {
        if let Some(frame) = self.playback_cons.pop_valid_frame() {
            self.push_render_ref_samples(frame.valid_samples());
            frame.samples
        } else {
            let silence = [0.0_f32; FRAME_SAMPLES];
            self.push_render_ref_samples(&silence);
            silence
        }
    }

    /// Drain all currently queued valid playback frames into a flat `Vec<f32>`,
    /// mirroring their valid played samples continuously into the far-end AEC
    /// reference ring buffer without inserting partial-frame zero gaps.
    pub fn drain_playback_to_vec(&mut self) -> Vec<f32> {
        let mut out = Vec::new();
        while let Some(frame) = self.playback_cons.pop_valid_frame() {
            let valid = frame.valid_samples();
            self.push_render_ref_samples(valid);
            out.extend_from_slice(valid);
        }
        out
    }

    /// Number of playback frames physically sitting in the playback ring buffer.
    #[must_use]
    pub fn buffered_playback_frames(&self) -> usize {
        self.playback_cons.raw_len()
    }

    /// Number of capture frames currently waiting in the capture ring buffer.
    #[must_use]
    pub fn buffered_capture_frames(&self) -> usize {
        self.capture_cons.len()
    }

    /// Cumulative playback frames dropped due to playback ring overflow.
    #[must_use]
    pub fn dropped_playback_frames(&self) -> u64 {
        self.state.dropped_playback_frames()
    }
}

impl AudioPlayback for MockAudioDuplex {
    type Error = AudioError;

    fn enqueue_16k(&mut self, samples: &[f32], generation: u64) -> Result<usize, Self::Error> {
        // Clear any stale frames from prior flushes before writing so tests can
        // immediately refill up to full ring capacity after a barge-in flush.
        let _ = self.playback_cons.drain_stale();
        Ok(self.playback_prod.enqueue_16k(samples, generation))
    }

    fn enqueue_pcm(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        generation: u64,
    ) -> Result<usize, Self::Error> {
        if generation != self.state.generation() {
            return Ok(0);
        }
        if sample_rate_hz == SAMPLE_RATE_HZ {
            return self.enqueue_16k(samples, generation);
        }
        let resampled = resample_mono(samples, sample_rate_hz, SAMPLE_RATE_HZ)?;
        self.enqueue_16k(&resampled, generation)
    }

    fn flush(&mut self) -> u64 {
        let next = self.state.flush();
        self.playback_cons.clear();
        self.render_ref_accum_len = 0;
        next
    }

    fn is_playing(&self) -> bool {
        self.state.is_playing()
    }

    fn generation(&self) -> u64 {
        self.state.generation()
    }
}

impl AudioDuplex for MockAudioDuplex {
    fn start(&mut self) -> Result<(), AudioError> {
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), AudioError> {
        self.running = false;
        let _ = self.flush();
        self.capture_cons.clear();
        self.render_ref_cons.clear();
        self.render_ref_accum_len = 0;
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running
    }

    fn poll_capture_frame(&mut self) -> Result<Option<CapturedFrame>, AudioError> {
        if !self.running {
            self.capture_cons.clear();
            return Ok(None);
        }
        Ok(self.capture_cons.pop_frame())
    }

    fn poll_render_reference(&mut self) -> Option<[f32; FRAME_SAMPLES]> {
        self.render_ref_cons.pop_frame()
    }

    fn dropped_capture_frames(&self) -> u64 {
        self.state.dropped_capture_frames()
    }

    fn dropped_render_frames(&self) -> u64 {
        self.state.dropped_render_frames()
    }

    fn estimated_delay_ms(&self) -> Option<i32> {
        self.state.estimated_delay_ms()
    }

    fn ring_drop_counts(&self) -> (u64, u64, u64) {
        self.state.ring_drop_counts()
    }

    fn buffered_render_frames(&self) -> usize {
        self.render_ref_cons.len()
    }

    fn buffered_capture_frames(&self) -> usize {
        self.capture_cons.len()
    }
}

impl AudioCapture for MockAudioDuplex {
    type Error = AudioError;

    fn start(&mut self) -> Result<(), Self::Error> {
        AudioDuplex::start(self)
    }

    fn stop(&mut self) -> Result<(), Self::Error> {
        AudioDuplex::stop(self)
    }

    fn poll_frame(&mut self) -> Result<Option<AudioFrame>, Self::Error> {
        Ok(AudioDuplex::poll_capture_frame(self)?.map(|frame| frame.to_i16_frame()))
    }

    fn format(&self) -> AudioFormat {
        AudioFormat::WAKE
    }

    fn dropped_frames(&self) -> u64 {
        AudioDuplex::dropped_capture_frames(self)
    }
}

/// Minimal microphone stand-in retained for capture-only callers. Starts stopped.
///
/// `start` and `stop` cannot fail. The [`AudioCapture::Error`] type is
/// [`std::convert::Infallible`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[allow(clippy::module_name_repetitions)]
pub struct MockAudioCapture {
    running: bool,
    pending: VecDeque<AudioFrame>,
}

impl MockAudioCapture {
    /// Whether `start` was called and `stop` has not.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.running
    }

    /// Queue one frame while running.
    ///
    /// Returns `false` and keeps the queue unchanged when capture is stopped.
    #[must_use]
    pub fn push_frame(&mut self, samples: &[i16]) -> bool {
        if !self.running {
            return false;
        }
        self.pending
            .push_back(AudioFrame::from_samples(samples.to_vec()));
        true
    }

    /// Queue one short listening tone while running (16 kHz mono).
    ///
    /// Amplitude breathes with `phase_secs` so a `GetStatus` poll can feed HUD
    /// particles from real PCM without a microphone. Returns `false` when
    /// capture is stopped.
    #[must_use]
    pub fn push_listening_tone(&mut self, phase_secs: f32) -> bool {
        const RATE: f32 = 16_000.0;
        const HZ: f32 = 440.0;
        const N: usize = 160; // 10 ms
        let breath = 0.18 + 0.42 * (0.5 + 0.5 * (phase_secs * 1.7).sin());
        let mut samples = [0_i16; N];
        for (i, sample) in samples.iter_mut().enumerate() {
            #[allow(
                clippy::cast_precision_loss,
                reason = "tone index 0..160 is exact in f32"
            )]
            let phase = (i as f32) * 2.0 * std::f32::consts::PI * HZ / RATE;
            #[allow(
                clippy::cast_possible_truncation,
                reason = "intentional PCM quantization for the mock tone"
            )]
            {
                *sample = (breath * phase.sin() * f32::from(i16::MAX)) as i16;
            }
        }
        self.push_frame(&samples)
    }

    /// Next queued frame, and only while running.
    ///
    /// After `stop`, this returns [`None`] and the queue stays empty.
    #[must_use]
    pub fn poll_frame(&mut self) -> Option<AudioFrame> {
        if !self.running {
            self.pending.clear();
            return None;
        }
        self.pending.pop_front()
    }
}

impl AudioCapture for MockAudioCapture {
    type Error = std::convert::Infallible;

    fn start(&mut self) -> Result<(), Self::Error> {
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Self::Error> {
        self.running = false;
        self.pending.clear();
        Ok(())
    }

    fn poll_frame(&mut self) -> Result<Option<AudioFrame>, Self::Error> {
        Ok(MockAudioCapture::poll_frame(self))
    }

    fn format(&self) -> AudioFormat {
        AudioFormat::WAKE
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::{MockAudioCapture, MockAudioDuplex};
    use crate::{
        AudioCapture, AudioDuplex, AudioPlayback, Earcon, EchoCanceller, FRAME_SAMPLES,
        FullDuplexProcessor, SAMPLE_RATE_HZ,
    };

    #[test]
    fn mock_capture_starts_stopped_and_enforces_hibernate_invariant() {
        let mut capture = MockAudioCapture::default();
        assert!(!capture.is_running());
        assert!(capture.poll_frame().is_none());

        capture.start().expect("mock start");
        assert!(capture.is_running());
        assert!(capture.push_frame(&[1, -1]));
        assert_eq!(capture.poll_frame().expect("first").samples(), &[1, -1]);

        assert!(capture.push_frame(&[2, 3]));
        capture.stop().expect("mock stop");
        assert!(!capture.is_running());
        assert!(capture.poll_frame().is_none());
        assert!(!capture.push_frame(&[4]));

        capture.start().expect("restart");
        assert!(capture.poll_frame().is_none(), "stop dropped queued frames");
    }

    #[test]
    fn duplex_capture_ring_roundtrip_and_overflow_drop_accounting() {
        let mut duplex = MockAudioDuplex::with_capacities(4, 16, 16);
        assert!(!duplex.is_running());

        let frame = [0.25_f32; FRAME_SAMPLES];
        assert!(
            !duplex.inject_capture_frame(&frame),
            "stopped duplex rejects capture"
        );

        AudioDuplex::start(&mut duplex).expect("start");
        for i in 0..7_u8 {
            let payload = [f32::from(i) * 0.1; FRAME_SAMPLES];
            let accepted = duplex.inject_capture_frame(&payload);
            if i < 4 {
                assert!(accepted, "frame {i} should fit in capacity 4");
            } else {
                assert!(!accepted, "frame {i} should overflow without blocking");
            }
        }
        assert_eq!(duplex.dropped_capture_frames(), 3);
        assert_eq!(duplex.buffered_capture_frames(), 4);

        for expected_seq in 0..4_u64 {
            let got = duplex
                .poll_capture_frame()
                .expect("poll")
                .expect("buffered frame");
            assert_eq!(got.sequence, expected_seq);
            assert_eq!(got.timestamp_us, expected_seq * 10_000);
        }
        assert!(duplex.poll_capture_frame().expect("empty").is_none());
    }

    #[test]
    fn barge_in_flush_clears_2s_buffer_under_5ms_and_drops_stale_generations() {
        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");

        let gen0 = duplex.generation();
        // Enqueue 2.0 seconds of audio (32,000 samples = 200 frames).
        let two_seconds = vec![0.3_f32; SAMPLE_RATE_HZ as usize * 2];
        let queued = duplex.enqueue_16k(&two_seconds, gen0).expect("enqueue 2s");
        assert_eq!(queued, two_seconds.len());
        assert!(duplex.is_playing());
        assert_eq!(duplex.buffered_playback_frames(), 200);

        // Measure barge-in flush latency.
        let started = Instant::now();
        let gen1 = duplex.flush();
        let elapsed = started.elapsed();

        assert_eq!(gen1, gen0 + 1);
        assert!(
            elapsed.as_millis() < 5,
            "barge-in flush exceeded 5 ms budget: {elapsed:?}"
        );
        assert!(!duplex.is_playing(), "flush must immediately clear playing");
        assert_eq!(
            duplex.buffered_playback_frames(),
            0,
            "playback buffer must be empty immediately after flush"
        );

        // Stale chunks stamped with gen0 must be dropped cleanly.
        let stale = vec![0.4_f32; FRAME_SAMPLES * 5];
        let stale_accepted = duplex.enqueue_16k(&stale, gen0).expect("stale enqueue");
        assert_eq!(stale_accepted, 0);
        assert!(!duplex.is_playing());
        assert_eq!(duplex.buffered_playback_frames(), 0);

        // Also test cross-thread atomic PlaybackControl flush semantics:
        let control = duplex.playback_control();
        let fresh = vec![0.5_f32; FRAME_SAMPLES * 3];
        assert_eq!(
            duplex.enqueue_16k(&fresh, gen1).expect("fresh"),
            fresh.len()
        );
        assert!(control.is_playing());

        let gen2 = control.flush();
        assert_eq!(gen2, gen1 + 1);
        assert!(!duplex.is_playing());
        // Consumer step skips stale gen1 blocks immediately and outputs silence!
        let rendered = duplex.step_render_frame();
        assert!(rendered.iter().all(|&s| s == 0.0));
        assert_eq!(duplex.buffered_playback_frames(), 0);
    }

    #[test]
    fn earcons_play_through_playback_and_mirror_into_aec_reference_ring() {
        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");

        let queued = duplex.play_earcon(Earcon::Wake).expect("play wake earcon");
        assert_eq!(queued, Earcon::Wake.synthesize().len());
        assert!(duplex.is_playing());

        let played = duplex.drain_playback_to_vec();
        assert_eq!(played.len(), queued);
        assert!(!duplex.is_playing());

        let mut ref_frames = 0usize;
        while let Some(ref_frame) = duplex.poll_render_reference() {
            assert_eq!(ref_frame.len(), FRAME_SAMPLES);
            ref_frames += 1;
        }
        assert_eq!(ref_frames, queued / FRAME_SAMPLES);
    }

    #[test]
    fn full_duplex_processor_drains_render_ref_and_processes_capture() {
        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");

        let mut processor = FullDuplexProcessor::new(EchoCanceller::new());
        let gen0 = duplex.generation();
        duplex
            .enqueue_16k(&[0.2_f32; FRAME_SAMPLES * 2], gen0)
            .expect("enqueue");
        let _ = duplex.step_render_frame();
        let _ = duplex.step_render_frame();

        assert!(duplex.inject_capture_frame(&[0.1_f32; FRAME_SAMPLES]));
        let processed = processor
            .process_next(&mut duplex)
            .expect("process")
            .expect("frame");
        // Capture-paced 1:1 feeding consumes 1 render frame per capture tick.
        assert_eq!(processed.render_frames_fed, 1);
        assert_eq!(processed.frame.sequence, 0);
        assert!(processed.render_ref_rms > 0.15);
        assert!(processed.raw_capture_rms > 0.05);
        assert!(processed.frame.samples.iter().all(|s| s.is_finite()));

        // Second capture tick consumes the second buffered render frame.
        assert!(duplex.inject_capture_frame(&[0.1_f32; FRAME_SAMPLES]));
        let second = processor
            .process_next(&mut duplex)
            .expect("process second")
            .expect("second frame");
        assert_eq!(second.render_frames_fed, 1);
        assert_eq!(second.frame.sequence, 1);
    }

    #[test]
    fn mock_duplex_packs_partial_chunks_into_gapless_render_ref_and_resets_on_flush() {
        const CHUNK_COUNT: usize = 20;
        const CHUNK_LEN: usize = 1_365;

        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");
        let gen0 = duplex.generation();

        let mut expected = Vec::with_capacity(CHUNK_COUNT * CHUNK_LEN);
        for c in 0..CHUNK_COUNT {
            let mut chunk = Vec::with_capacity(CHUNK_LEN);
            for i in 0..CHUNK_LEN {
                let idx = c * CHUNK_LEN + i;
                #[allow(clippy::cast_precision_loss, reason = "deterministic test ramp")]
                let val = 0.1 + ((idx % 700) as f32) * 0.001;
                chunk.push(val);
            }
            expected.extend_from_slice(&chunk);
            assert_eq!(
                duplex.enqueue_16k(&chunk, gen0).expect("enqueue"),
                CHUNK_LEN
            );
        }

        let played = duplex.drain_playback_to_vec();
        assert_eq!(played.len(), expected.len());

        let mut render_ref_samples = Vec::new();
        while let Some(frame) = duplex.poll_render_reference() {
            render_ref_samples.extend_from_slice(&frame);
        }
        let expected_full = (expected.len() / FRAME_SAMPLES) * FRAME_SAMPLES;
        assert_eq!(render_ref_samples.len(), expected_full);
        assert_eq!(duplex.render_ref_accum_len, expected.len() % FRAME_SAMPLES);
        assert!(render_ref_samples.iter().all(|&s| s >= 0.09));

        let _ = duplex.flush();
        assert_eq!(duplex.render_ref_accum_len, 0);
    }

    #[test]
    fn enqueue_pcm_resamples_24khz_tts_chunk_to_16khz() {
        let mut duplex = MockAudioDuplex::new();
        AudioDuplex::start(&mut duplex).expect("start");
        let gen0 = duplex.generation();

        // 100 ms at 24 kHz (Kokoro-82M TTS native rate) -> ~1,600 samples at 16 kHz.
        let chunk_24k = vec![0.25_f32; 2_400];
        let queued = duplex
            .enqueue_pcm(&chunk_24k, 24_000, gen0)
            .expect("resample 24k -> 16k");
        assert_eq!(queued, 1_600);
        assert!(duplex.is_playing());
    }
}
