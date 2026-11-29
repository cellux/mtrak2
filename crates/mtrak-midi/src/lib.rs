//! Portable MIDI backend abstraction for mtrak.
//!
//! The real implementation wraps `midir` behind the optional `midir-backend`
//! feature; a [`MockBackend`] keeps the engine testable without any MIDI
//! hardware.

#![forbid(unsafe_code)]

pub mod backend;
#[cfg(feature = "midir-backend")]
pub mod midir_backend;

pub use backend::{
    ingest_message, InputMessage, InputSource, MidiBackend, MidiError, MidiOutput, MockBackend,
    OutputManager, PortInfo,
};
