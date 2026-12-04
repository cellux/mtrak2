//! Hardware-independent audio output backend and process callback.
//!
//! This crate owns the audio side of the scheduler↔output contract (decision
//! D13): the allocation-free process callback that consumes the command queue,
//! applies commands at their frame offsets, renders and mixes voices, and
//! writes external MIDI. PipeWire is isolated behind the [`backend`] boundary,
//! so a fake backend exercises the same code the native node uses.

#![forbid(unsafe_code)]

pub mod backend;
pub mod clock;
pub mod control;
pub mod engine;
pub mod fake;
pub mod fault;
pub mod midi;
pub mod midi_bridge;
pub mod midi_pod;
#[cfg(feature = "pipewire")]
pub mod pipewire_backend;

#[cfg(feature = "pipewire")]
pub use pipewire_backend::PipeWireNode;

pub use backend::{FakeClock, OutputError, OutputNode};
pub use clock::SharedClock;
pub use control::{audio_channels, AudioControl};
pub use engine::{AudioEngine, RuntimePublisher};
pub use fake::FakeBackend;
pub use fault::{Fault, Faults};
pub use midi::{FailingMidi, MidiError, MidiPort, NullMidi, RecordingMidi};
pub use midi_bridge::{midi_bridge, MidiBridge, MidiBridgeSink, MIDI_BRIDGE_CAPACITY};
pub use midi_pod::MidiEvent;

// The scheduler↔output command vocabulary, re-exported so the application can
// name it without depending on `mtrak-dsp` directly.
pub use mtrak_dsp::{Command, CommandSender, GraphHandle, MidiCommand, TimedCommand, VoiceCommand};

/// The largest quantum the native master buffers and the preallocated scratch
/// support. Also the block size the engine is built with so a negotiated
/// quantum never exceeds the arena.
pub const MAX_QUANTUM: usize = 8192;
