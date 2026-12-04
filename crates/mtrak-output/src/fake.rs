//! A fake backend that drives the real process callback.
//!
//! Tests use it to exercise the exact command-application and DSP block code
//! the native PipeWire node uses, without any hardware (decision D13).

use mtrak_core::audio::AudioFrame;

use crate::backend::{FakeClock, OutputNode};
use crate::engine::AudioEngine;

/// A single-threaded backend over an [`AudioEngine`].
pub struct FakeBackend {
    engine: AudioEngine,
    clock: FakeClock,
    left: Vec<f32>,
    right: Vec<f32>,
}

impl FakeBackend {
    /// Wraps `engine` with a `quantum`-frame clock and master buffers.
    pub fn new(engine: AudioEngine, quantum: usize) -> FakeBackend {
        let quantum = quantum.max(1);
        FakeBackend {
            engine,
            clock: FakeClock::new(quantum),
            left: vec![0.0; quantum],
            right: vec![0.0; quantum],
        }
    }

    /// The wrapped engine.
    pub fn engine(&self) -> &AudioEngine {
        &self.engine
    }

    /// The wrapped engine, mutably.
    pub fn engine_mut(&mut self) -> &mut AudioEngine {
        &mut self.engine
    }

    /// The audio clock.
    pub fn clock(&self) -> &FakeClock {
        &self.clock
    }

    /// The quantum size.
    pub fn quantum(&self) -> usize {
        self.clock.quantum()
    }

    /// The last rendered master, left channel.
    pub fn left(&self) -> &[f32] {
        &self.left
    }

    /// The last rendered master, right channel.
    pub fn right(&self) -> &[f32] {
        &self.right
    }

    /// Runs one quantum, returning its start frame and a copy of the master.
    pub fn run_quantum(&mut self) -> (AudioFrame, Vec<f32>, Vec<f32>) {
        let start = self.clock.now_frames();
        let quantum = self.clock.quantum();
        self.engine
            .process(quantum, &mut self.left, &mut self.right);
        self.clock.advance();
        (start, self.left.clone(), self.right.clone())
    }
}
