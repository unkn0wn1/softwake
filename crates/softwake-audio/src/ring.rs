//! Lock-free SPSC ring-buffer duplex queues shared by native (`cpal`) and mock backends.
//!
//! All audio-callback paths push/pop fixed-size `Copy` frames with zero heap
//! allocations and zero mutexes. Barge-in cancellation is driven by an atomic
//! `generation` counter so `flush()` completes in nanoseconds and guarantees
//! stale chunks from interrupted turns are dropped before reaching the speaker.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::{CapturedFrame, FRAME_DURATION_US, FRAME_SAMPLES};

/// Default capture ring capacity in 10 ms frames (`256` frames = `2.56 s`).
pub const DEFAULT_CAPTURE_RING_FRAMES: usize = 256;

/// Default playback ring capacity in 10 ms frames (`512` frames = `5.12 s`).
pub const DEFAULT_PLAYBACK_RING_FRAMES: usize = 512;

/// Default far-end AEC reference ring capacity in 10 ms frames (`256` frames = `2.56 s`).
pub const DEFAULT_RENDER_REF_RING_FRAMES: usize = 256;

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
#[derive(Debug, Default)]
pub struct DuplexState {
    generation: AtomicU64,
    capture_seq: AtomicU64,
    dropped_capture_frames: AtomicU64,
    dropped_render_frames: AtomicU64,
    dropped_playback_frames: AtomicU64,
    active_playback_frames: AtomicUsize,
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
