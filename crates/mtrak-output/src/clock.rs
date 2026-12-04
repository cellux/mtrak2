//! The real-time-safe shared audio clock.
//!
//! The audio callback publishes the frame at which the next quantum begins, the
//! quantum size, and the negotiated sample rate through atomics (decision D9).
//! The playback side reads them to derive future command timestamps. No lock is
//! taken on either side.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use mtrak_core::audio::AudioFrame;

use crate::backend::OutputNode;

/// An atomic audio clock record.
#[derive(Debug)]
pub struct SharedClock {
    frame: AtomicU64,
    quantum: AtomicU32,
    rate: AtomicU32,
    /// The peak sample magnitude of the last rendered quantum, as `f32` bits.
    peak: AtomicU32,
}

impl SharedClock {
    /// Creates a clock at frame zero for `rate`/`quantum`.
    pub fn new(rate: u32, quantum: usize) -> SharedClock {
        SharedClock {
            frame: AtomicU64::new(0),
            quantum: AtomicU32::new(u32::try_from(quantum.max(1)).unwrap_or(u32::MAX)),
            rate: AtomicU32::new(rate),
            peak: AtomicU32::new(0),
        }
    }

    /// Publishes the peak sample magnitude of the quantum just rendered.
    pub fn publish_peak(&self, peak: f32) {
        self.peak.store(peak.abs().to_bits(), Ordering::Release);
    }

    /// The peak sample magnitude of the last rendered quantum.
    pub fn peak(&self) -> f32 {
        f32::from_bits(self.peak.load(Ordering::Acquire))
    }

    /// Publishes the frame at which the next quantum begins.
    pub fn publish(&self, frame: AudioFrame) {
        self.frame.store(frame.value(), Ordering::Release);
    }

    /// Publishes the current quantum size.
    pub fn set_quantum(&self, quantum: usize) {
        let quantum = u32::try_from(quantum.max(1)).unwrap_or(u32::MAX);
        self.quantum.store(quantum, Ordering::Release);
    }

    /// Publishes a renegotiated sample rate.
    pub fn set_rate(&self, rate: u32) {
        self.rate.store(rate, Ordering::Release);
    }
}

impl OutputNode for SharedClock {
    fn sample_rate(&self) -> u32 {
        self.rate.load(Ordering::Acquire)
    }

    fn quantum(&self) -> usize {
        self.quantum.load(Ordering::Acquire).max(1) as usize
    }

    fn now_frames(&self) -> AudioFrame {
        AudioFrame(self.frame.load(Ordering::Acquire))
    }
}
