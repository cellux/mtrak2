//! The MIDI output port the audio callback writes to.
//!
//! A message is written with the frame offset within the quantum at which it
//! occurs. The native PipeWire node implements this by writing to its MIDI port;
//! tests use [`RecordingMidi`].

use std::sync::{Arc, Mutex};

/// Errors from a MIDI output port.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MidiError {
    /// The message could not be written.
    #[error("MIDI output failed: {0}")]
    Send(String),
    /// The output buffer is full.
    #[error("MIDI output buffer overflow")]
    Overflow,
    /// The message is longer than the fixed-size event can carry.
    #[error("MIDI message is too long: {0} bytes")]
    TooLong(usize),
    /// The stream buffer is too small for the encoded sequence.
    #[error("the MIDI control buffer is too small")]
    BufferTooSmall,
}

/// A MIDI output port.
///
/// The port lives on the audio thread, so implementations must be `Send`.
pub trait MidiPort: Send {
    /// Writes `bytes` at `offset` frames into the current quantum.
    fn send(&mut self, bytes: &[u8], offset: usize) -> Result<(), MidiError>;

    /// A human-readable port name.
    fn name(&self) -> &str;
}

/// The shared record of `(offset, bytes)` a [`RecordingMidi`] has received.
type Sent = Arc<Mutex<Vec<(usize, Vec<u8>)>>>;

/// A MIDI port that records the (offset, bytes) it receives.
#[derive(Clone, Default)]
pub struct RecordingMidi {
    sent: Sent,
}

impl RecordingMidi {
    /// Creates an empty recording port.
    pub fn new() -> RecordingMidi {
        RecordingMidi::default()
    }

    /// The (offset, bytes) pairs recorded so far.
    pub fn sent(&self) -> Vec<(usize, Vec<u8>)> {
        self.sent.lock().expect("recording mutex").clone()
    }
}

impl MidiPort for RecordingMidi {
    fn send(&mut self, bytes: &[u8], offset: usize) -> Result<(), MidiError> {
        self.sent
            .lock()
            .expect("recording mutex")
            .push((offset, bytes.to_vec()));
        Ok(())
    }

    fn name(&self) -> &str {
        "recording"
    }
}

/// A MIDI port that discards every message without allocating.
#[derive(Clone, Copy, Default, Debug)]
pub struct NullMidi;

impl MidiPort for NullMidi {
    fn send(&mut self, _bytes: &[u8], _offset: usize) -> Result<(), MidiError> {
        Ok(())
    }

    fn name(&self) -> &str {
        "null"
    }
}

/// A MIDI port that always fails, to exercise fault reporting.
#[derive(Clone, Copy, Default, Debug)]
pub struct FailingMidi {
    /// Whether to report an overflow rather than a generic send failure.
    pub overflow: bool,
}

impl FailingMidi {
    /// A port that reports a buffer overflow.
    pub fn overflow() -> FailingMidi {
        FailingMidi { overflow: true }
    }

    /// A port that reports a generic send failure.
    pub fn send_failure() -> FailingMidi {
        FailingMidi { overflow: false }
    }
}

impl MidiPort for FailingMidi {
    fn send(&mut self, _bytes: &[u8], _offset: usize) -> Result<(), MidiError> {
        if self.overflow {
            Err(MidiError::Overflow)
        } else {
            Err(MidiError::Send("injected failure".to_string()))
        }
    }

    fn name(&self) -> &str {
        "failing"
    }
}
