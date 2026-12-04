//! The lock-free bridge between the audio callback and the native MIDI stream.
//!
//! Audio and MIDI are separate PipeWire streams (each needs its own format), so
//! the two process callbacks communicate through a bounded `rtrb` ring. The
//! audio callback pushes each external MIDI message (with its sample offset);
//! the MIDI stream callback drains the ring and encodes a `spa_pod_sequence`
//! into its buffer. Nothing here allocates or locks.

use crate::midi::{MidiError, MidiPort};
use crate::midi_pod::{encode_events, MidiEvent, MAX_MIDI_BYTES};

/// The ring capacity in messages.
pub const MIDI_BRIDGE_CAPACITY: usize = 4096;
/// The most messages drained into one MIDI buffer.
pub const MIDI_BATCH: usize = 100;

/// The audio-callback half: a [`MidiPort`] that hands messages to the stream.
pub struct MidiBridge {
    producer: rtrb::Producer<MidiEvent>,
}

impl MidiPort for MidiBridge {
    fn send(&mut self, bytes: &[u8], offset: usize) -> Result<(), MidiError> {
        // The command queue already bounds a message to `MAX_MIDI_BYTES`.
        let event = MidiEvent::new(offset as u32, bytes).ok_or(MidiError::TooLong(bytes.len()))?;
        self.producer.push(event).map_err(|_| MidiError::Overflow)
    }

    fn name(&self) -> &str {
        "pipewire-midi"
    }
}

impl MidiBridge {
    /// The ring capacity in messages.
    pub fn capacity(&self) -> usize {
        self.producer.buffer().capacity()
    }
}

/// The MIDI-stream half: drains the ring and encodes a pod sequence.
pub struct MidiBridgeSink {
    consumer: rtrb::Consumer<MidiEvent>,
}

impl MidiBridgeSink {
    /// Encodes the pending messages into `out`, returning the byte length.
    ///
    /// At most [`MIDI_BATCH`] messages are written per call; any excess waits
    /// for the next callback.
    pub fn encode(&mut self, out: &mut [u8]) -> Result<usize, MidiError> {
        let mut events = [MidiEvent::default(); MIDI_BATCH];
        let mut count = 0;
        while count < MIDI_BATCH {
            match self.consumer.pop() {
                Ok(event) => {
                    events[count] = event;
                    count += 1;
                }
                Err(_) => break,
            }
        }
        encode_events(&events[..count], 0, out).ok_or(MidiError::BufferTooSmall)
    }
}

/// Creates a MIDI bridge with the given ring capacity.
pub fn midi_bridge(capacity: usize) -> (MidiBridge, MidiBridgeSink) {
    let (producer, consumer) = rtrb::RingBuffer::new(capacity.max(1));
    (MidiBridge { producer }, MidiBridgeSink { consumer })
}

/// The largest MIDI message the bridge carries.
pub const fn max_message() -> usize {
    MAX_MIDI_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_cross_the_bridge_with_their_offsets() {
        let (mut bridge, mut sink) = midi_bridge(8);
        bridge.send(&[0x90, 60, 100], 3).unwrap();
        bridge.send(&[0x80, 60, 0], 500).unwrap();
        let mut out = [0u8; 128];
        let len = sink.encode(&mut out).unwrap();
        assert_eq!(len, 16 + 24 + 24);
        // First control at offset 3, second at offset 500.
        assert_eq!(u32::from_le_bytes(out[16..20].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(out[40..44].try_into().unwrap()), 500);
    }

    #[test]
    fn an_empty_ring_encodes_an_empty_sequence() {
        let (_bridge, mut sink) = midi_bridge(8);
        let mut out = [0u8; 64];
        let len = sink.encode(&mut out).unwrap();
        assert_eq!(len, 16);
    }

    #[test]
    fn a_full_ring_reports_overflow() {
        let (mut bridge, _sink) = midi_bridge(1);
        bridge.send(&[0x90, 60, 100], 0).unwrap();
        assert_eq!(bridge.send(&[0x90, 61, 100], 0), Err(MidiError::Overflow));
    }

    #[test]
    fn an_oversized_buffer_is_reported() {
        let (mut bridge, mut sink) = midi_bridge(8);
        bridge.send(&[0x90, 60, 100], 0).unwrap();
        let mut out = [0u8; 20];
        assert_eq!(sink.encode(&mut out), Err(MidiError::BufferTooSmall));
    }
}
