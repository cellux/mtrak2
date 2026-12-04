//! The output backend boundary.
//!
//! PipeWire is the only production backend, but it is isolated behind
//! [`OutputNode`] so the scheduler, DSP, and the fake process tests stay
//! hardware-independent (decision D13). A backend supplies the negotiated
//! sample rate and quantum, and the audio clock's current frame.

use mtrak_core::audio::AudioFrame;

/// Errors from starting or running an output backend.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputError {
    /// No usable backend could be established.
    #[error("no usable output backend: {0}")]
    Unavailable(String),
    /// A running backend failed.
    #[error("output backend failed: {0}")]
    Failed(String),
}

/// A running output node: its negotiated format and the audio clock.
pub trait OutputNode {
    /// The negotiated sample rate.
    fn sample_rate(&self) -> u32;

    /// The quantum size in frames.
    fn quantum(&self) -> usize;

    /// The audio clock's current frame.
    fn now_frames(&self) -> AudioFrame;
}

/// A deterministic audio clock for the fake backend and tests.
#[derive(Clone, Copy, Debug)]
pub struct FakeClock {
    frame: AudioFrame,
    quantum: usize,
}

impl FakeClock {
    /// Creates a clock at frame zero with the given quantum.
    pub fn new(quantum: usize) -> FakeClock {
        FakeClock {
            frame: AudioFrame(0),
            quantum: quantum.max(1),
        }
    }

    /// Advances by one quantum and returns the new frame.
    pub fn advance(&mut self) -> AudioFrame {
        self.frame = AudioFrame(self.frame.value() + self.quantum as u64);
        self.frame
    }

    /// Sets the current frame.
    pub fn set(&mut self, frame: AudioFrame) {
        self.frame = frame;
    }
}

impl OutputNode for FakeClock {
    fn sample_rate(&self) -> u32 {
        48_000
    }

    fn quantum(&self) -> usize {
        self.quantum
    }

    fn now_frames(&self) -> AudioFrame {
        self.frame
    }
}
