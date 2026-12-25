//! Lock-free SPSC ring-buffer duplex queues shared by native (`cpal`) and mock backends.
//!
//! All audio-callback paths push/pop fixed-size `Copy` frames with zero heap
//! allocations and zero mutexes. Barge-in cancellation is driven by an atomic
//! `generation` counter so `flush()` completes in nanoseconds and guarantees
//! stale chunks from interrupted turns are dropped before reaching the speaker.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};

use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::{CapturedFrame, FRAME_DURATION_US, FRAME_SAMPLES};

/// Default capture ring capacity in 10 ms frames (`256` frames = `2.56 s`).
pub const DEFAULT_CAPTURE_RING_FRAMES: usize = 256;

/// Default playback ring capacity in 10 ms frames (`4096` frames = `40.96 s`, ~2.6 MB).
pub const DEFAULT_PLAYBACK_RING_FRAMES: usize = 4096;

/// Default far-end AEC reference ring capacity in 10 ms frames (`256` frames = `2.56 s`).
pub const DEFAULT_RENDER_REF_RING_FRAMES: usize = 256;

/// Sentinel value stored in atomic delay fields when OS stream latency is unknown.
const UNKNOWN_DELAY_MS: i32 = -1;

/// Maximum single-direction OS audio callback delay tracked in milliseconds.
const MAX_SINGLE_STREAM_DELAY_MS: i32 = 500;

/// Maximum combined render-to-capture delay reported to AEC3 in milliseconds.
const MAX_ESTIMATED_DELAY_MS: i32 = 600;

/// Fixed-size 10 ms playback frame stored in the lock-free playback ring buffer.
#[derive(Debug, Clone, Copy)]
pub struct PlaybackFrame {
    /// Generation stamped when this frame was enqueued.
    pub generation: u64,
    /// Number of valid leading samples in `samples` (`1..=FRAME_SAMPLES`).
    pub len: u16,
    /// Zero-padded 16 kHz mono `f32` PCM samples.
    pub samples: [f32; FRAME_SAMPLES],
}

impl PlaybackFrame {
    /// Build a playback frame from up to [`FRAME_SAMPLES`] samples.
    #[must_use]
    pub fn from_slice(generation: u64, slice: &[f32]) -> Self {
        let count = slice.len().min(FRAME_SAMPLES);
        let mut samples = [0.0_f32; FRAME_SAMPLES];
        samples[..count].copy_from_slice(&slice[..count]);
        #[allow(
            clippy::cast_possible_truncation,
            reason = "count is bounded by FRAME_SAMPLES (160)"
        )]
        let len = count as u16;
        Self {
            generation,
            len,
            samples,
        }
    }

    /// Valid samples slice within this 10 ms block.
    #[must_use]
    pub fn valid_samples(&self) -> &[f32] {
        &self.samples[..usize::from(self.len)]
    }
}

/// Shared lock-free atomic counters coordinating capture, playback, flush, and AEC tap.
#[derive(Debug)]
pub struct DuplexState {
    generation: AtomicU64,
    capture_seq: AtomicU64,
    dropped_capture_frames: AtomicU64,
    dropped_render_frames: AtomicU64,
    dropped_playback_frames: AtomicU64,
    active_playback_frames: AtomicUsize,
    input_delay_ms: AtomicI32,
    output_delay_ms: AtomicI32,
}

impl Default for DuplexState {
    fn default() -> Self {
        Self {
            generation: AtomicU64::new(0),
            capture_seq: AtomicU64::new(0),
            dropped_capture_frames: AtomicU64::new(0),
            dropped_render_frames: AtomicU64::new(0),
            dropped_playback_frames: AtomicU64::new(0),
            active_playback_frames: AtomicUsize::new(0),
            input_delay_ms: AtomicI32::new(UNKNOWN_DELAY_MS),
            output_delay_ms: AtomicI32::new(UNKNOWN_DELAY_MS),
        }
    }
}

impl DuplexState {
    /// Allocate a fresh shared atomic state starting at generation `0`.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Current playback generation counter.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Atomically advance playback generation and clear the active-playback count.
    #[must_use]
    pub fn flush(&self) -> u64 {
        let next = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.active_playback_frames.store(0, Ordering::Release);
        tracing::debug!(generation = next, "playback barge-in flush triggered");
        next
    }

    /// Whether any unplayed frames belonging to the current generation remain queued.
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.active_playback_frames.load(Ordering::Acquire) > 0
    }

    /// Approximate number of active (non-stale) playback frames queued.
    #[must_use]
    pub fn active_playback_frames(&self) -> usize {
        self.active_playback_frames.load(Ordering::Acquire)
    }

    /// Cumulative capture frames dropped due to ring overflow.
    #[must_use]
    pub fn dropped_capture_frames(&self) -> u64 {
        self.dropped_capture_frames.load(Ordering::Relaxed)
    }

    /// Cumulative far-end reference frames dropped due to ring overflow.
    #[must_use]
    pub fn dropped_render_frames(&self) -> u64 {
        self.dropped_render_frames.load(Ordering::Relaxed)
    }

    /// Cumulative playback frames dropped due to playback ring overflow.
    #[must_use]
    pub fn dropped_playback_frames(&self) -> u64 {
        self.dropped_playback_frames.load(Ordering::Relaxed)
    }

    /// Cumulative ring-buffer drop counts: `(capture, playback, render_ref)`.
    #[must_use]
    pub fn ring_drop_counts(&self) -> (u64, u64, u64) {
        (
            self.dropped_capture_frames(),
            self.dropped_playback_frames(),
            self.dropped_render_frames(),
        )
    }

    /// Record the latest input stream capture-to-callback delay in ms (clamped to `0..=500`).
    pub fn record_input_delay_ms(&self, delay_ms: i32) {
        self.input_delay_ms.store(
            delay_ms.clamp(0, MAX_SINGLE_STREAM_DELAY_MS),
            Ordering::Relaxed,
        );
    }

    /// Record the latest output stream callback-to-playback delay in ms (clamped to `0..=500`).
    pub fn record_output_delay_ms(&self, delay_ms: i32) {
        self.output_delay_ms.store(
            delay_ms.clamp(0, MAX_SINGLE_STREAM_DELAY_MS),
            Ordering::Relaxed,
        );
    }

    /// Latest known input stream latency in milliseconds, if observed.
    #[must_use]
    pub fn input_delay_ms(&self) -> Option<i32> {
        let val = self.input_delay_ms.load(Ordering::Relaxed);
        (val >= 0).then_some(val)
    }

    /// Latest known output stream latency in milliseconds, if observed.
    #[must_use]
    pub fn output_delay_ms(&self) -> Option<i32> {
        let val = self.output_delay_ms.load(Ordering::Relaxed);
        (val >= 0).then_some(val)
    }

    /// Estimated total render-to-capture buffer delay in milliseconds (`0..=600`).
    ///
    /// Returns the sum of input and output delays when both are known, or the
    /// known half if only one stream has reported timestamps so far.
    #[must_use]
    pub fn estimated_delay_ms(&self) -> Option<i32> {
        match (self.input_delay_ms(), self.output_delay_ms()) {
            (Some(in_ms), Some(out_ms)) => Some(
                in_ms
                    .saturating_add(out_ms)
                    .clamp(0, MAX_ESTIMATED_DELAY_MS),
            ),
            (Some(known), None) | (None, Some(known)) => {
                Some(known.clamp(0, MAX_ESTIMATED_DELAY_MS))
            }
            (None, None) => None,
        }
    }

    pub(crate) fn next_capture_stamp(&self) -> (u64, u64) {
        let seq = self.capture_seq.fetch_add(1, Ordering::Relaxed);
        (seq, seq.saturating_mul(FRAME_DURATION_US))
    }

    pub(crate) fn record_dropped_capture(&self) {
        self.dropped_capture_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_dropped_render(&self) {
        self.dropped_render_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_dropped_playback(&self) {
        self.dropped_playback_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn increment_active_playback(&self) {
        self.active_playback_frames.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn decrement_active_playback(&self) {
        // Saturating lock-free decrement so a concurrent flush() resetting the
        // counter to 0 cannot underflow to usize::MAX.
        let mut current = self.active_playback_frames.load(Ordering::Acquire);
        while current > 0 {
            match self.active_playback_frames.compare_exchange_weak(
                current,
                current - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }
}

/// Cloneable lock-free handle for inspecting playback state or issuing barge-in
/// flushes from another thread without holding `&mut AudioDuplex`.
#[derive(Debug, Clone)]
pub struct PlaybackControl {
    state: Arc<DuplexState>,
}

impl PlaybackControl {
    /// Wrap a shared [`DuplexState`].
    #[must_use]
    pub const fn new(state: Arc<DuplexState>) -> Self {
        Self { state }
    }

    /// Current playback generation counter.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.state.generation()
    }

    /// Whether unplayed frames of the current generation are queued.
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.state.is_playing()
    }

    /// Atomically flush playback and return the new generation counter.
    #[must_use]
    pub fn flush(&self) -> u64 {
        self.state.flush()
    }
}

/// Producer endpoint for captured 10 ms canonical frames (owned by audio callback or mock).
pub struct CaptureProducer {
    prod: HeapProd<CapturedFrame>,
    state: Arc<DuplexState>,
}

impl CaptureProducer {
    /// Push one 10 ms capture frame without blocking.
    ///
    /// Returns `true` if queued, or `false` (incrementing the dropped-frame
    /// counter) if the ring buffer is full.
    pub fn push_samples(&mut self, samples: [f32; FRAME_SAMPLES]) -> bool {
        let (seq, timestamp_us) = self.state.next_capture_stamp();
        let frame = CapturedFrame::new(seq, timestamp_us, samples);
        if self.prod.try_push(frame).is_ok() {
            true
        } else {
            self.state.record_dropped_capture();
            false
        }
    }

    /// Record the latest OS input callback latency in milliseconds (`0..=500`).
    pub fn record_input_delay_ms(&self, delay_ms: i32) {
        self.state.record_input_delay_ms(delay_ms);
    }
}

/// Consumer endpoint for captured 10 ms canonical frames (owned by DSP/runtime thread).
pub struct CaptureConsumer {
    cons: HeapCons<CapturedFrame>,
}

impl CaptureConsumer {
    /// Pop the oldest captured 10 ms frame, if available.
    pub fn pop_frame(&mut self) -> Option<CapturedFrame> {
        self.cons.try_pop()
    }

    /// Drop all queued capture frames (used on `stop()`).
    pub fn clear(&mut self) {
        self.cons.clear();
    }

    /// Number of frames currently buffered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cons.occupied_len()
    }

    /// Whether no capture frames are buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cons.is_empty()
    }
}

/// Producer endpoint for 16 kHz mono playback frames (owned by TTS/earcon caller).
pub struct PlaybackProducer {
    prod: HeapProd<PlaybackFrame>,
    state: Arc<DuplexState>,
}

impl PlaybackProducer {
    /// Enqueue 16 kHz mono PCM tagged with `generation`.
    ///
    /// Drops the entire slice immediately (returning `0`) if `generation` does
    /// not match the current atomic generation. Never blocks if the ring fills;
    /// overflows increment `dropped_playback_frames` and return accepted samples.
    pub fn enqueue_16k(&mut self, samples: &[f32], generation: u64) -> usize {
        if samples.is_empty() || generation != self.state.generation() {
            return 0;
        }

        let mut accepted = 0usize;
        for chunk in samples.chunks(FRAME_SAMPLES) {
            // Re-check generation per 10 ms chunk so an in-flight barge-in flush
            // cuts off large writes immediately.
            if generation != self.state.generation() {
                break;
            }
            let frame = PlaybackFrame::from_slice(generation, chunk);
            if self.prod.try_push(frame).is_ok() {
                if generation == self.state.generation() {
                    self.state.increment_active_playback();
                }
                accepted += chunk.len();
            } else {
                self.state.record_dropped_playback();
                break;
            }
        }
        accepted
    }
}

/// Consumer endpoint for playback frames (owned by OS audio output callback or mock).
pub struct PlaybackConsumer {
    cons: HeapCons<PlaybackFrame>,
    state: Arc<DuplexState>,
}

impl PlaybackConsumer {
    /// Current atomic playback generation.
    #[must_use]
    pub fn current_generation(&self) -> u64 {
        self.state.generation()
    }

    /// Pop the next valid playback frame matching the current generation,
    /// discarding any stale frames from flushed generations in O(k) without
    /// locking or allocating.
    pub fn pop_valid_frame(&mut self) -> Option<PlaybackFrame> {
        let current_gen = self.state.generation();
        while let Some(frame) = self.cons.try_pop() {
            if frame.generation == current_gen {
                self.state.decrement_active_playback();
                return Some(frame);
            }
        }
        None
    }

    /// Discard all stale frames currently sitting in the ring buffer.
    pub fn drain_stale(&mut self) -> usize {
        let current_gen = self.state.generation();
        let mut discarded = 0usize;
        while let Some(front) = self.cons.try_peek() {
            if front.generation == current_gen {
                break;
            }
            let _ = self.cons.try_pop();
            discarded += 1;
        }
        discarded
    }

    /// Clear all queued playback frames unconditionally.
    pub fn clear(&mut self) {
        self.cons.clear();
        self.state
            .active_playback_frames
            .store(0, Ordering::Release);
    }

    /// Total frames currently sitting in the ring (including any un-drained stale frames).
    #[must_use]
    pub fn raw_len(&self) -> usize {
        self.cons.occupied_len()
    }

    /// Record the latest OS output callback latency in milliseconds (`0..=500`).
    pub fn record_output_delay_ms(&self, delay_ms: i32) {
        self.state.record_output_delay_ms(delay_ms);
    }
}

/// Producer endpoint for far-end 16 kHz mono AEC reference frames.
pub struct RenderRefProducer {
    prod: HeapProd<[f32; FRAME_SAMPLES]>,
    state: Arc<DuplexState>,
}

impl RenderRefProducer {
    /// Mirror one 10 ms rendered speaker frame into the far-end AEC reference ring.
    pub fn push_frame(&mut self, frame: [f32; FRAME_SAMPLES]) -> bool {
        if self.prod.try_push(frame).is_ok() {
            true
        } else {
            self.state.record_dropped_render();
            false
        }
    }
}

/// Consumer endpoint for far-end 16 kHz mono AEC reference frames.
pub struct RenderRefConsumer {
    cons: HeapCons<[f32; FRAME_SAMPLES]>,
}

impl RenderRefConsumer {
    /// Pop the next 10 ms far-end reference frame, if available.
    pub fn pop_frame(&mut self) -> Option<[f32; FRAME_SAMPLES]> {
        self.cons.try_pop()
    }

    /// Discard all queued far-end reference frames.
    pub fn clear(&mut self) {
        self.cons.clear();
    }

    /// Number of far-end reference frames currently buffered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cons.occupied_len()
    }

    /// Whether no far-end reference frames are buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cons.is_empty()
    }
}

/// Allocate a matched capture ring pair.
#[must_use]
pub fn capture_ring(
    capacity_frames: usize,
    state: Arc<DuplexState>,
) -> (CaptureProducer, CaptureConsumer) {
    let cap = capacity_frames.max(1);
    let (prod, cons) = HeapRb::new(cap).split();
    (CaptureProducer { prod, state }, CaptureConsumer { cons })
}

/// Allocate a matched playback ring pair.
#[must_use]
pub fn playback_ring(
    capacity_frames: usize,
    state: Arc<DuplexState>,
) -> (PlaybackProducer, PlaybackConsumer) {
    let cap = capacity_frames.max(1);
    let (prod, cons) = HeapRb::new(cap).split();
    (
        PlaybackProducer {
            prod,
            state: Arc::clone(&state),
        },
        PlaybackConsumer { cons, state },
    )
}

/// Allocate a matched far-end AEC reference ring pair.
#[must_use]
pub fn render_ref_ring(
    capacity_frames: usize,
    state: Arc<DuplexState>,
) -> (RenderRefProducer, RenderRefConsumer) {
    let cap = capacity_frames.max(1);
    let (prod, cons) = HeapRb::new(cap).split();
    (
        RenderRefProducer { prod, state },
        RenderRefConsumer { cons },
    )
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_PLAYBACK_RING_FRAMES, DuplexState, playback_ring};
    use crate::{FRAME_SAMPLES, SAMPLE_RATE_HZ};

    #[test]
    fn default_playback_ring_holds_at_least_30_seconds_without_drops() {
        const { assert!(DEFAULT_PLAYBACK_RING_FRAMES >= 3_000) };

        let state = DuplexState::new();
        let (mut prod, mut cons) = playback_ring(DEFAULT_PLAYBACK_RING_FRAMES, state.clone());
        let gen0 = state.generation();

        // 30 seconds of 16 kHz mono audio = 480,000 samples = 3,000 frames.
        let thirty_seconds = vec![0.125_f32; (SAMPLE_RATE_HZ as usize) * 30];
        let accepted = prod.enqueue_16k(&thirty_seconds, gen0);

        assert_eq!(accepted, thirty_seconds.len());
        assert_eq!(state.dropped_playback_frames(), 0);
        assert_eq!(state.ring_drop_counts(), (0, 0, 0));
        assert_eq!(cons.raw_len(), 3_000);

        let mut drained_samples = 0usize;
        while let Some(frame) = cons.pop_valid_frame() {
            drained_samples += frame.valid_samples().len();
        }
        assert_eq!(drained_samples, 3_000 * FRAME_SAMPLES);
    }

    #[test]
    fn duplex_state_tracks_live_stream_delays_and_clamps_bounds() {
        let state = DuplexState::new();
        assert_eq!(state.input_delay_ms(), None);
        assert_eq!(state.output_delay_ms(), None);
        assert_eq!(state.estimated_delay_ms(), None);

        state.record_input_delay_ms(22);
        assert_eq!(state.input_delay_ms(), Some(22));
        assert_eq!(state.estimated_delay_ms(), Some(22));

        state.record_output_delay_ms(38);
        assert_eq!(state.output_delay_ms(), Some(38));
        assert_eq!(state.estimated_delay_ms(), Some(60));

        // Each half clamps to 0..=500, and combined clamps to 0..=600.
        state.record_input_delay_ms(999);
        state.record_output_delay_ms(999);
        assert_eq!(state.input_delay_ms(), Some(500));
        assert_eq!(state.output_delay_ms(), Some(500));
        assert_eq!(state.estimated_delay_ms(), Some(600));

        state.record_input_delay_ms(-50);
        state.record_output_delay_ms(-10);
        assert_eq!(state.input_delay_ms(), Some(0));
        assert_eq!(state.output_delay_ms(), Some(0));
        assert_eq!(state.estimated_delay_ms(), Some(0));
    }
}
