//! Cross-platform native full-duplex audio backend built on `cpal` and lock-free `ringbuf`.
//!
//! Compiled unconditionally on Windows (WASAPI) and macOS (`CoreAudio`), and on
//! Linux/BSD when Cargo feature `cpal-native` is enabled.
//!
//! Real-time callback guarantees:
//! - **Zero heap allocations** inside both input and output audio callbacks.
//! - **Zero mutex locks** inside audio callbacks (strictly SPSC lock-free ring
//!   buffers + atomics).
//! - Arbitrary device rates/channels (e.g. 48 kHz / 44.1 kHz stereo) convert
//!   transparently to/from canonical 16 kHz mono 10 ms frames.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, ErrorKind, FromSample, Host, InputCallbackInfo, OutputCallbackInfo, Sample,
    SampleFormat, SizedSample, Stream, StreamConfig,
};

use crate::resampler::{
    StreamingResampler, downmix_interleaved_to_mono, resample_mono, upmix_mono_to_interleaved,
};
use crate::ring::{
    CaptureConsumer, CaptureProducer, DEFAULT_CAPTURE_RING_FRAMES, DEFAULT_PLAYBACK_RING_FRAMES,
    DEFAULT_RENDER_REF_RING_FRAMES, DuplexState, PlaybackConsumer, PlaybackControl,
    PlaybackProducer, RenderRefConsumer, RenderRefProducer, capture_ring, playback_ring,
    render_ref_ring,
};
use crate::{
    AudioCapture, AudioDuplex, AudioError, AudioFormat, AudioFrame, AudioPlayback, CapturedFrame,
    FRAME_SAMPLES, SAMPLE_RATE_HZ,
};

const CALLBACK_MONO_SCRATCH_CAP: usize = 4096;

/// Configuration for opening a [`CpalDuplex`] native audio session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpalConfig {
    /// Optional input device ID string (`None` selects the host default input).
    pub input_device_id: Option<String>,
    /// Optional output device ID string (`None` selects the host default output).
    pub output_device_id: Option<String>,
    /// Capture ring capacity in 10 ms frames (minimum 200 recommended).
    pub capture_ring_frames: usize,
    /// Playback ring capacity in 10 ms frames.
    pub playback_ring_frames: usize,
    /// Far-end AEC reference ring capacity in 10 ms frames.
    pub render_ref_ring_frames: usize,
}

impl Default for CpalConfig {
    fn default() -> Self {
        Self {
            input_device_id: None,
            output_device_id: None,
            capture_ring_frames: DEFAULT_CAPTURE_RING_FRAMES,
            playback_ring_frames: DEFAULT_PLAYBACK_RING_FRAMES,
            render_ref_ring_frames: DEFAULT_RENDER_REF_RING_FRAMES,
        }
    }
}

/// Native full-duplex audio stream backed by `cpal` (WASAPI / `CoreAudio` / ALSA)
/// and lock-free `ringbuf` SPSC queues.
pub struct CpalDuplex {
    input_stream: Stream,
    output_stream: Stream,
    input_format: AudioFormat,
    output_format: AudioFormat,
    running: Arc<AtomicBool>,
    state: Arc<DuplexState>,
    capture_cons: CaptureConsumer,
    playback_prod: PlaybackProducer,
    render_ref_cons: RenderRefConsumer,
}

impl std::fmt::Debug for CpalDuplex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpalDuplex")
            .field("input_format", &self.input_format)
            .field("output_format", &self.output_format)
            .field("running", &self.is_running())
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

impl CpalDuplex {
    /// Open native full-duplex input and output streams in a stopped state.
    ///
    /// Call [`AudioDuplex::start`] (or [`AudioCapture::start`]) to begin streaming.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError`] if no matching device is available, the device
    /// sample format is unsupported, or stream creation fails.
    pub fn open(config: &CpalConfig) -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let input_device = resolve_input_device(&host, config.input_device_id.as_deref())?;
        let output_device = resolve_output_device(&host, config.output_device_id.as_deref())?;

        let in_supported = input_device
            .default_input_config()
            .map_err(|err| AudioError::StreamBuild(format!("default input config: {err}")))?;
        let out_supported = output_device
            .default_output_config()
            .map_err(|err| AudioError::StreamBuild(format!("default output config: {err}")))?;

        let in_sample_format = in_supported.sample_format();
        let out_sample_format = out_supported.sample_format();
        let in_cfg: StreamConfig = in_supported.into();
        let out_cfg: StreamConfig = out_supported.into();

        let input_format = AudioFormat::new(in_cfg.sample_rate, in_cfg.channels);
        let output_format = AudioFormat::new(out_cfg.sample_rate, out_cfg.channels);

        let state = DuplexState::new();
        let running = Arc::new(AtomicBool::new(false));
        let (capture_prod, capture_cons) =
            capture_ring(config.capture_ring_frames, Arc::clone(&state));
        let (playback_prod, playback_cons) =
            playback_ring(config.playback_ring_frames, Arc::clone(&state));
        let (render_ref_prod, render_ref_cons) =
            render_ref_ring(config.render_ref_ring_frames, Arc::clone(&state));

        let input_stream = build_input_stream(
            &input_device,
            in_cfg,
            in_sample_format,
            capture_prod,
            Arc::clone(&running),
        )?;
        let output_stream = build_output_stream(
            &output_device,
            out_cfg,
            out_sample_format,
            playback_cons,
            render_ref_prod,
            Arc::clone(&running),
        )?;

        tracing::info!(
            input_rate_hz = input_format.sample_rate_hz(),
            input_channels = input_format.channels(),
            output_rate_hz = output_format.sample_rate_hz(),
            output_channels = output_format.channels(),
            "opened native cpal full-duplex streams"
        );

        Ok(Self {
            input_stream,
            output_stream,
            input_format,
            output_format,
            running,
            state,
            capture_cons,
            playback_prod,
            render_ref_cons,
        })
    }

    /// Native hardware input format before resampling to 16 kHz mono.
    #[must_use]
    pub const fn native_input_format(&self) -> AudioFormat {
        self.input_format
    }

    /// Native hardware output format after resampling from 16 kHz mono.
    #[must_use]
    pub const fn native_output_format(&self) -> AudioFormat {
        self.output_format
    }

    /// Cloneable lock-free handle for inspecting playback state or issuing
    /// barge-in flushes from another thread.
    #[must_use]
    pub fn playback_control(&self) -> PlaybackControl {
        PlaybackControl::new(Arc::clone(&self.state))
    }
}

impl AudioPlayback for CpalDuplex {
    type Error = AudioError;

    fn enqueue_16k(&mut self, samples: &[f32], generation: u64) -> Result<usize, Self::Error> {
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
        self.state.flush()
    }

    fn is_playing(&self) -> bool {
        self.state.is_playing()
    }

    fn generation(&self) -> u64 {
        self.state.generation()
    }
}

impl AudioDuplex for CpalDuplex {
    fn start(&mut self) -> Result<(), AudioError> {
        self.running.store(true, Ordering::Release);
        if let Err(err) = self.input_stream.play() {
            self.running.store(false, Ordering::Release);
            return Err(AudioError::StreamControl(format!("start input: {err}")));
        }
        if let Err(err) = self.output_stream.play() {
            self.running.store(false, Ordering::Release);
            let _ = self.input_stream.pause();
            return Err(AudioError::StreamControl(format!("start output: {err}")));
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), AudioError> {
        self.running.store(false, Ordering::Release);
        let _ = self.state.flush();
        pause_stream_ignoring_unsupported(&self.input_stream, "pause input")?;
        pause_stream_ignoring_unsupported(&self.output_stream, "pause output")?;
        self.capture_cons.clear();
        self.render_ref_cons.clear();
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    fn poll_capture_frame(&mut self) -> Result<Option<CapturedFrame>, AudioError> {
        if !self.is_running() {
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

impl AudioCapture for CpalDuplex {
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

fn pause_stream_ignoring_unsupported(stream: &Stream, label: &str) -> Result<(), AudioError> {
    match stream.pause() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::UnsupportedOperation => Ok(()),
        Err(err) => Err(AudioError::StreamControl(format!("{label}: {err}"))),
    }
}

fn resolve_input_device(host: &Host, id: Option<&str>) -> Result<Device, AudioError> {
    if let Some(target) = id {
        let parsed = target
            .parse()
            .map_err(|err| AudioError::DeviceUnavailable(format!("invalid input id: {err}")))?;
        host.device_by_id(&parsed)
            .ok_or_else(|| AudioError::DeviceUnavailable(format!("input device `{target}`")))
    } else {
        host.default_input_device()
            .ok_or_else(|| AudioError::DeviceUnavailable("no default input device".to_owned()))
    }
}

fn resolve_output_device(host: &Host, id: Option<&str>) -> Result<Device, AudioError> {
    if let Some(target) = id {
        let parsed = target
            .parse()
            .map_err(|err| AudioError::DeviceUnavailable(format!("invalid output id: {err}")))?;
        host.device_by_id(&parsed)
            .ok_or_else(|| AudioError::DeviceUnavailable(format!("output device `{target}`")))
    } else {
        host.default_output_device()
            .ok_or_else(|| AudioError::DeviceUnavailable("no default output device".to_owned()))
    }
}

struct InputCallbackState {
    channels: usize,
    running: Arc<AtomicBool>,
    producer: CaptureProducer,
    resampler: StreamingResampler,
    interleaved_scratch: Vec<f32>,
    mono_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
    frame_accum: [f32; FRAME_SAMPLES],
    frame_accum_len: usize,
}

impl InputCallbackState {
    fn new(
        config: &StreamConfig,
        producer: CaptureProducer,
        running: Arc<AtomicBool>,
    ) -> Result<Self, AudioError> {
        let channels = usize::from(config.channels.max(1));
        let resampler = StreamingResampler::new(config.sample_rate, SAMPLE_RATE_HZ)?;
        let resampled_cap = resampler
            .max_output_len(CALLBACK_MONO_SCRATCH_CAP)
            .max(FRAME_SAMPLES);
        Ok(Self {
            channels,
            running,
            producer,
            resampler,
            interleaved_scratch: vec![0.0_f32; CALLBACK_MONO_SCRATCH_CAP * channels],
            mono_scratch: vec![0.0_f32; CALLBACK_MONO_SCRATCH_CAP],
            resampled_scratch: vec![0.0_f32; resampled_cap],
            frame_accum: [0.0_f32; FRAME_SAMPLES],
            frame_accum_len: 0,
        })
    }

    /// Real-time input callback: zero heap allocations, zero mutexes.
    fn on_data<T>(&mut self, data: &[T])
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        if !self.running.load(Ordering::Acquire) {
            self.frame_accum_len = 0;
            return;
        }

        let max_interleaved = self.interleaved_scratch.len();
        let stride = max_interleaved - (max_interleaved % self.channels);
        if stride == 0 {
            return;
        }

        for chunk in data.chunks(stride) {
            let valid_samples = chunk.len() - (chunk.len() % self.channels);
            for (dst, &src) in self.interleaved_scratch[..valid_samples]
                .iter_mut()
                .zip(chunk[..valid_samples].iter())
            {
                *dst = f32::from_sample(src);
            }

            let mono_count = downmix_interleaved_to_mono(
                &self.interleaved_scratch[..valid_samples],
                self.channels,
                &mut self.mono_scratch,
            );
            let out_count = self.resampler.process(
                &self.mono_scratch[..mono_count],
                &mut self.resampled_scratch,
            );

            self.pack_and_push_frames(out_count);
        }
    }

    fn pack_and_push_frames(&mut self, out_count: usize) {
        let mut cursor = 0usize;
        while cursor < out_count {
            let need = FRAME_SAMPLES - self.frame_accum_len;
            let take = need.min(out_count - cursor);
            self.frame_accum[self.frame_accum_len..self.frame_accum_len + take]
                .copy_from_slice(&self.resampled_scratch[cursor..cursor + take]);
            self.frame_accum_len += take;
            cursor += take;

            if self.frame_accum_len == FRAME_SAMPLES {
                let _ = self.producer.push_samples(self.frame_accum);
                self.frame_accum_len = 0;
            }
        }
    }
}

struct OutputCallbackState {
    channels: usize,
    running: Arc<AtomicBool>,
    consumer: PlaybackConsumer,
    render_ref: RenderRefProducer,
    resampler: StreamingResampler,
    last_generation: u64,
    render_ref_accum: [f32; FRAME_SAMPLES],
    render_ref_accum_len: usize,
    mono_out_buf: Vec<f32>,
    mono_out_read: usize,
    mono_out_len: usize,
    interleaved_scratch: Vec<f32>,
}

impl OutputCallbackState {
    fn new(
        config: &StreamConfig,
        consumer: PlaybackConsumer,
        render_ref: RenderRefProducer,
        running: Arc<AtomicBool>,
    ) -> Result<Self, AudioError> {
        let channels = usize::from(config.channels.max(1));
        let resampler = StreamingResampler::new(SAMPLE_RATE_HZ, config.sample_rate)?;
        let out_cap = resampler.max_output_len(FRAME_SAMPLES).max(FRAME_SAMPLES);
        let last_generation = consumer.current_generation();
        Ok(Self {
            channels,
            running,
            consumer,
            render_ref,
            resampler,
            last_generation,
            render_ref_accum: [0.0_f32; FRAME_SAMPLES],
            render_ref_accum_len: 0,
            mono_out_buf: vec![0.0_f32; out_cap],
            mono_out_read: 0,
            mono_out_len: 0,
            interleaved_scratch: vec![0.0_f32; out_cap * channels],
        })
    }

    /// Real-time output callback: zero heap allocations, zero mutexes.
    fn on_data<T>(&mut self, data: &mut [T])
    where
        T: SizedSample + FromSample<f32>,
    {
        if !self.running.load(Ordering::Acquire) {
            self.render_ref_accum_len = 0;
            data.fill(T::EQUILIBRIUM);
            return;
        }

        // Immediately discard residual buffered resampler audio on barge-in flush.
        let current_gen = self.consumer.current_generation();
        if current_gen != self.last_generation {
            self.last_generation = current_gen;
            self.mono_out_read = 0;
            self.mono_out_len = 0;
            self.render_ref_accum_len = 0;
            self.resampler.reset();
        }

        let mut offset = 0usize;
        let total = data.len() - (data.len() % self.channels);

        while offset < total {
            if self.mono_out_read >= self.mono_out_len {
                self.refill_one_10ms_block();
            }

            let available_mono = self.mono_out_len - self.mono_out_read;
            let remaining_frames = (total - offset) / self.channels;
            let take_frames = available_mono.min(remaining_frames);
            if take_frames == 0 {
                break;
            }

            let written_interleaved = upmix_mono_to_interleaved(
                &self.mono_out_buf[self.mono_out_read..self.mono_out_read + take_frames],
                self.channels,
                &mut self.interleaved_scratch[..take_frames * self.channels],
            );

            for (dst, &src) in data[offset..offset + written_interleaved]
                .iter_mut()
                .zip(self.interleaved_scratch[..written_interleaved].iter())
            {
                *dst = T::from_sample(src.clamp(-1.0, 1.0));
            }

            self.mono_out_read += take_frames;
            offset += written_interleaved;
        }

        if offset < data.len() {
            data[offset..].fill(T::EQUILIBRIUM);
        }
    }

    /// Pack played 16 kHz mono samples into exact 160-sample far-end reference
    /// frames without inserting trailing zero gaps on partial playback blocks.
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
                let _ = self.render_ref.push_frame(self.render_ref_accum);
                self.render_ref_accum_len = 0;
            }
        }
    }

    fn refill_one_10ms_block(&mut self) {
        self.mono_out_read = 0;
        if let Some(frame) = self.consumer.pop_valid_frame() {
            let valid = frame.valid_samples();
            self.push_render_ref_samples(valid);
            self.mono_out_len = self.resampler.process(valid, &mut self.mono_out_buf);
        } else {
            let silence = [0.0_f32; FRAME_SAMPLES];
            self.push_render_ref_samples(&silence);
            self.mono_out_len = self.resampler.process(&silence, &mut self.mono_out_buf);
        }
    }
}

fn duration_to_clamped_delay_ms(duration: std::time::Duration) -> i32 {
    i32::try_from(duration.as_millis().min(500)).unwrap_or(500)
}

fn build_input_stream(
    device: &Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    producer: CaptureProducer,
    running: Arc<AtomicBool>,
) -> Result<Stream, AudioError> {
    let state = InputCallbackState::new(&config, producer, running)?;
    match sample_format {
        SampleFormat::F32 => build_typed_input_stream::<f32>(device, config, state),
        SampleFormat::I16 => build_typed_input_stream::<i16>(device, config, state),
        SampleFormat::U16 => build_typed_input_stream::<u16>(device, config, state),
        SampleFormat::I32 => build_typed_input_stream::<i32>(device, config, state),
        SampleFormat::F64 => build_typed_input_stream::<f64>(device, config, state),
        other => Err(AudioError::UnsupportedFormat(format!(
            "unsupported input sample format {other}"
        ))),
    }
}

fn build_typed_input_stream<T>(
    device: &Device,
    config: StreamConfig,
    mut state: InputCallbackState,
) -> Result<Stream, AudioError>
where
    T: SizedSample + 'static,
    f32: FromSample<T>,
{
    device
        .build_input_stream(
            config,
            move |data: &[T], info: &InputCallbackInfo| {
                let ts = info.timestamp();
                let delay_ms = duration_to_clamped_delay_ms(ts.callback.duration_since(ts.capture));
                state.producer.record_input_delay_ms(delay_ms);
                state.on_data(data);
            },
            |err| tracing::warn!(error = %err, "cpal input stream error"),
            None,
        )
        .map_err(|err| AudioError::StreamBuild(format!("input stream: {err}")))
}

fn build_output_stream(
    device: &Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    consumer: PlaybackConsumer,
    render_ref: RenderRefProducer,
    running: Arc<AtomicBool>,
) -> Result<Stream, AudioError> {
    let state = OutputCallbackState::new(&config, consumer, render_ref, running)?;
    match sample_format {
        SampleFormat::F32 => build_typed_output_stream::<f32>(device, config, state),
        SampleFormat::I16 => build_typed_output_stream::<i16>(device, config, state),
        SampleFormat::U16 => build_typed_output_stream::<u16>(device, config, state),
        SampleFormat::I32 => build_typed_output_stream::<i32>(device, config, state),
        SampleFormat::F64 => build_typed_output_stream::<f64>(device, config, state),
        other => Err(AudioError::UnsupportedFormat(format!(
            "unsupported output sample format {other}"
        ))),
    }
}

fn build_typed_output_stream<T>(
    device: &Device,
    config: StreamConfig,
    mut state: OutputCallbackState,
) -> Result<Stream, AudioError>
where
    T: SizedSample + FromSample<f32> + 'static,
{
    device
        .build_output_stream(
            config,
            move |data: &mut [T], info: &OutputCallbackInfo| {
                let ts = info.timestamp();
                let delay_ms =
                    duration_to_clamped_delay_ms(ts.playback.duration_since(ts.callback));
                state.consumer.record_output_delay_ms(delay_ms);
                state.on_data(data);
            },
            |err| tracing::warn!(error = %err, "cpal output stream error"),
            None,
        )
        .map_err(|err| AudioError::StreamBuild(format!("output stream: {err}")))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use cpal::{BufferSize, StreamConfig};

    use super::OutputCallbackState;
    use crate::ring::{DuplexState, playback_ring, render_ref_ring};
    use crate::{FRAME_SAMPLES, SAMPLE_RATE_HZ};

    #[test]
    fn output_callback_packs_partial_chunks_into_gapless_render_ref_and_resets_on_flush() {
        const CHUNK_COUNT: usize = 20;
        const CHUNK_LEN: usize = 1_365; // Non-multiple of 160 (simulates resampled S2S deltas)

        let state = DuplexState::new();
        let (mut pb_prod, pb_cons) = playback_ring(512, Arc::clone(&state));
        let (rr_prod, mut rr_cons) = render_ref_ring(512, Arc::clone(&state));
        let running = Arc::new(AtomicBool::new(true));

        let cfg = StreamConfig {
            channels: 1,
            sample_rate: SAMPLE_RATE_HZ,
            buffer_size: BufferSize::Default,
        };
        let mut out_state = OutputCallbackState::new(&cfg, pb_cons, rr_prod, running)
            .expect("init OutputCallbackState");

        let gen0 = state.generation();
        let mut expected = Vec::with_capacity(CHUNK_COUNT * CHUNK_LEN);
        for c in 0..CHUNK_COUNT {
            let mut chunk = Vec::with_capacity(CHUNK_LEN);
            for i in 0..CHUNK_LEN {
                let idx = c * CHUNK_LEN + i;
                // Distinct non-zero waveform values in [-0.8, 0.8] so any inserted 0.0 is obvious.
                #[allow(clippy::cast_precision_loss, reason = "deterministic test ramp")]
                let val = 0.1 + ((idx % 700) as f32) * 0.001;
                chunk.push(val);
            }
            expected.extend_from_slice(&chunk);
            assert_eq!(pb_prod.enqueue_16k(&chunk, gen0), CHUNK_LEN);
        }

        // Pull exact number of played samples through on_data (in arbitrary callback buffer sizes).
        let mut played = Vec::with_capacity(expected.len());
        let mut cb_buf = [0.0_f32; 256];
        while played.len() < expected.len() {
            let remaining = expected.len() - played.len();
            let slice_len = remaining.min(cb_buf.len());
            out_state.on_data(&mut cb_buf[..slice_len]);
            played.extend_from_slice(&cb_buf[..slice_len]);
        }

        let mut render_ref_samples = Vec::new();
        while let Some(frame) = rr_cons.pop_frame() {
            render_ref_samples.extend_from_slice(&frame);
        }

        let expected_full_samples = (expected.len() / FRAME_SAMPLES) * FRAME_SAMPLES;
        assert_eq!(
            render_ref_samples.len(),
            expected_full_samples,
            "render_ref must pack exact 160-sample blocks with 1:1 played sample count"
        );
        assert_eq!(
            out_state.render_ref_accum_len,
            expected.len() % FRAME_SAMPLES,
            "remainder stays buffered in render_ref_accum"
        );

        for (i, (&got, &want)) in render_ref_samples
            .iter()
            .zip(expected[..expected_full_samples].iter())
            .enumerate()
        {
            assert!(
                (got - want).abs() < 1e-6,
                "sample mismatch at {i}: got {got}, want {want}"
            );
        }
        assert!(
            render_ref_samples.iter().all(|&s| s >= 0.09),
            "no zero gaps may be inserted into render_ref"
        );

        // Generation flush must reset render_ref_accum_len immediately.
        assert!(out_state.render_ref_accum_len > 0);
        let _ = state.flush();
        let mut flush_buf = [0.0_f32; 64];
        out_state.on_data(&mut flush_buf);
        // After flush + 1 silence block (160 samples), accum_len returns to 0 cleanly.
        assert_eq!(out_state.render_ref_accum_len, 0);

        // Verify direct partial-accum reset right on generation change (with empty buffer).
        out_state.push_render_ref_samples(&[0.5_f32; 45]);
        assert_eq!(out_state.render_ref_accum_len, 45);
        let _ = state.flush();
        out_state.on_data::<f32>(&mut []);
        assert_eq!(
            out_state.render_ref_accum_len, 0,
            "generation change must reset render_ref_accum_len"
        );
    }
}
