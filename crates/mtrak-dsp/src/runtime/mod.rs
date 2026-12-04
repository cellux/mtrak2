//! The scheduler↔output contract (decision D16).
//!
//! This module holds the types both the playback thread and the audio thread
//! must name: the timestamped [`command`] queue, the [`GraphHandle`] that
//! identifies a graph in a runtime version, and the [`version`] publication
//! that owns a preallocated buffer arena. It is deliberately free of any
//! backend or scripting dependency, so it stays hardware-independent.

pub mod command;
pub mod version;

pub use command::{
    command_queue, Command, CommandReceiver, CommandSender, GraphHandle, MidiCommand, TimedCommand,
    VoiceCommand, MAX_INPUTS, MAX_MIDI_BYTES,
};
pub use version::{GraphRuntime, Runtime, RuntimeError, RuntimeManager};
