//! Traits for audio capture, lock-free playback, and full-duplex streaming.
//!
//! Callers depend on [`AudioCapture`], [`AudioPlayback`], and [`AudioDuplex`]
//! so tests and CI run deterministically on [`crate::MockAudioDuplex`] while
//! production binaries bind native OS audio via `cpal`.

use crate::{AudioFormat, AudioFrame, CapturedFrame, Earcon, FRAME_SAMPLES};

/// Start and stop microphone capture, and pull `i16` PCM windows.
///
/// After [`AudioCapture::stop`] returns, the implementation must not deliver
/// further frames. Hibernate relies on that. [`AudioCapture::poll_frame`]
/// returns `Ok(None)` when capture is running and no window is waiting, and
/// also after `stop` (the queue is dropped). A backend that cannot read the
/// device returns `Err` instead of pretending the microphone is idle.
pub trait AudioCapture {
    /// Backend failure while opening, reading, or releasing the device.
    type Error: std::error::Error;

    /// Begin capture and allow frames to flow.
    ///
    /// # Errors
    ///
    /// Returns the backend error when the device cannot be opened.
    fn start(&mut self) -> Result<(), Self::Error>;

    /// Stop capture and release the device.
    ///
    /// # Errors
    ///
    /// Returns the backend error when the device cannot be released.
    fn stop(&mut self) -> Result<(), Self::Error>;

    /// Next window of PCM, and only while capture is running.
    ///
    /// `Ok(None)` means the backend is running and the queue is empty, or
    /// capture is stopped and any queued samples were dropped. `Err` means
    /// the backend cannot produce frames (for example when the audio device
    /// was disconnected or failed to start).
    ///
    /// # Errors
    ///
    /// Returns the backend error when a frame cannot be read.
    fn poll_frame(&mut self) -> Result<Option<AudioFrame>, Self::Error>;

    /// Layout of [`AudioFrame::samples`] for this backend.
    ///
    /// The wake path expects [`AudioFormat::WAKE`] (16 kHz, mono, `i16`).
    fn format(&self) -> AudioFormat;

    /// Cumulative capture frames dropped due to ring-buffer overflow.
    fn dropped_frames(&self) -> u64 {
        0
    }
}

/// Lock-free mono audio playback with atomic barge-in flush and generation isolation.
pub trait AudioPlayback {
    /// Backend failure while resampling or enqueueing audio.
    type Error: std::error::Error;

    /// Enqueue 16 kHz mono `f32` PCM (`[-1.0, 1.0]`) tagged with `generation`.
    ///
    /// Chunks whose `generation` does not match [`Self::generation`] are
    /// dropped immediately without queuing, returning `Ok(0)`. Otherwise
    /// returns the number of samples accepted into the playback ring buffer.
    ///
    /// # Errors
    ///
    /// Returns the backend error if enqueueing fails unexpectedly.
    fn enqueue_16k(&mut self, samples: &[f32], generation: u64) -> Result<usize, Self::Error>;

    /// Enqueue mono `f32` PCM at an arbitrary `sample_rate_hz`, resampling
    /// cleanly to the internal 16 kHz / output pipeline.
    ///
    /// Chunks whose `generation` does not match [`Self::generation`] are
    /// dropped immediately, returning `Ok(0)`.
    ///
    /// # Errors
    ///
    /// Returns the backend error when `sample_rate_hz` is invalid or resampling fails.
    fn enqueue_pcm(
        &mut self,
        samples: &[f32],
        sample_rate_hz: u32,
        generation: u64,
    ) -> Result<usize, Self::Error>;

    /// Immediately cancel active playback (barge-in flush).
    ///
    /// Atomically increments [`Self::generation`], clears pending playback audio
    /// without blocking the audio callback on a mutex, marks [`Self::is_playing`]
    /// as `false`, and returns the new generation counter.
    fn flush(&mut self) -> u64;

    /// Whether unplayed samples belonging to the current generation are queued.
    fn is_playing(&self) -> bool;

    /// Current playback generation counter.
    ///
    /// Every [`Self::flush`] increments this counter so stale chunks from an
    /// interrupted TTS turn are rejected cleanly.
    fn generation(&self) -> u64;

    /// Synthesize and enqueue a bundled procedural [`Earcon`] at the current generation.
    ///
    /// Playing earcons through [`AudioPlayback`] guarantees they are mirrored
    /// into the far-end AEC reference buffer and do not self-trigger wake/VAD.
    ///
    /// # Errors
    ///
    /// Propagates any error from [`Self::enqueue_16k`].
    fn play_earcon(&mut self, earcon: Earcon) -> Result<usize, Self::Error> {
        let pcm = earcon.synthesize();
        let generation = self.generation();
        self.enqueue_16k(&pcm, generation)
    }
}

/// Cross-platform full-duplex audio stream with lock-free capture, playback,
/// and far-end AEC reference tap.
pub trait AudioDuplex: AudioPlayback {
    /// Start capture and playback streams.
    ///
    /// # Errors
    ///
    /// Returns the backend error if the underlying audio streams cannot start.
    fn start(&mut self) -> Result<(), <Self as AudioPlayback>::Error>;

    /// Stop capture and playback streams and clear queued audio.
    ///
    /// # Errors
    ///
    /// Returns the backend error if the underlying audio streams cannot stop.
    fn stop(&mut self) -> Result<(), <Self as AudioPlayback>::Error>;

    /// Whether the full-duplex stream is currently running.
    fn is_running(&self) -> bool;

    /// Poll the next canonical 10 ms (`160`-sample) 16 kHz mono capture frame.
    ///
    /// # Errors
    ///
    /// Returns the backend error if capture has faulted.
    fn poll_capture_frame(
        &mut self,
    ) -> Result<Option<CapturedFrame>, <Self as AudioPlayback>::Error>;

    /// Poll the next 10 ms (`160`-sample) 16 kHz mono far-end speaker reference
    /// frame mirrored from the playback path for acoustic echo cancellation.
    fn poll_render_reference(&mut self) -> Option<[f32; FRAME_SAMPLES]>;

    /// Cumulative capture frames dropped due to capture ring overflow.
    fn dropped_capture_frames(&self) -> u64;

    /// Cumulative far-end reference frames dropped due to reference ring overflow.
    fn dropped_render_frames(&self) -> u64;

    /// Estimated total acoustic/buffer render-to-capture delay in milliseconds,
    /// when reported by live OS stream timestamps.
    fn estimated_delay_ms(&self) -> Option<i32> {
        None
    }

    /// Cumulative ring-buffer drop counts: `(capture, playback, render_ref)`.
    fn ring_drop_counts(&self) -> (u64, u64, u64) {
        (0, 0, 0)
    }

    /// Approximate number of far-end reference frames currently buffered.
    fn buffered_render_frames(&self) -> usize {
        0
    }

    /// Approximate number of capture frames currently buffered.
    fn buffered_capture_frames(&self) -> usize {
        0
    }
}
