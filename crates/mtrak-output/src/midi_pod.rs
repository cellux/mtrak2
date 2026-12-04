//! Encoding of the SPA control-midi pod sequence.
//!
//! PipeWire carries MIDI on an `application/control` stream (the format
//! `pw-midiplay` negotiates). The buffer data is a `spa_pod_sequence` of
//! `SPA_CONTROL_Midi` controls; each control's value is a `SPA_TYPE_Bytes` pod
//! holding one raw MIDI message, and its offset is in sample frames.
//!
//! `libspa` does not wrap the sequence layout, and this crate forbids `unsafe`,
//! so the bytes are laid out by hand from the documented SPA structures:
//!
//! ```text
//! spa_pod_sequence:  { pod: { size, type = SPA_TYPE_Sequence }, body: { unit, pad } }
//! spa_pod_control:   { offset, type = SPA_CONTROL_Midi, value: { size, type = SPA_TYPE_Bytes }, bytes.. }
//! ```
//!
//! The sequence pod's `size` covers the body (the `unit`/`pad` pair plus every
//! control). Each control is padded to an 8-byte boundary, exactly like
//! `SPA_ROUND_UP_N(SPA_POD_CONTROL_SIZE(control), 8)`.

/// `SPA_TYPE_Sequence`.
pub const SPA_TYPE_SEQUENCE: u32 = 16;
/// `SPA_TYPE_Bytes`.
pub const SPA_TYPE_BYTES: u32 = 9;
/// `SPA_CONTROL_Midi`.
pub const SPA_CONTROL_MIDI: u32 = 2;

/// The largest MIDI message a control carries (matches the command queue).
pub const MAX_MIDI_BYTES: usize = 16;

/// The fixed prefix: the pod header plus the sequence body (`unit`/`pad`).
const SEQUENCE_PREFIX: usize = 16;
/// A control's fixed part: `offset`, `type`, and the value pod header.
const CONTROL_PREFIX: usize = 16;
/// The post-header overhead of a sequence (the pod header is 8 bytes).
const SEQUENCE_BODY_PREFIX: usize = 8;

/// One outbound MIDI message with its sample offset within the quantum.
#[derive(Clone, Copy)]
pub struct MidiEvent {
    /// The sample offset within the quantum.
    pub offset: u32,
    /// The number of valid bytes.
    pub len: u8,
    /// The raw MIDI bytes.
    pub bytes: [u8; MAX_MIDI_BYTES],
}

impl Default for MidiEvent {
    fn default() -> Self {
        MidiEvent {
            offset: 0,
            len: 0,
            bytes: [0; MAX_MIDI_BYTES],
        }
    }
}

impl MidiEvent {
    /// Builds an event, or `None` when the message is too long.
    pub fn new(offset: u32, bytes: &[u8]) -> Option<MidiEvent> {
        if bytes.len() > MAX_MIDI_BYTES {
            return None;
        }
        let mut event = MidiEvent {
            offset,
            len: bytes.len() as u8,
            bytes: [0; MAX_MIDI_BYTES],
        };
        event.bytes[..bytes.len()].copy_from_slice(bytes);
        Some(event)
    }

    /// The valid bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

/// Rounds `value` up to a multiple of eight, matching `SPA_ROUND_UP_N`.
const fn round_up_8(value: usize) -> usize {
    value.div_ceil(8) * 8
}

/// The number of bytes one control with `message_len` payload bytes occupies.
const fn control_stride(message_len: usize) -> usize {
    round_up_8(CONTROL_PREFIX + message_len)
}

/// The length of the sequence encoding `events`, or `None` when there are too
/// many to fit in a `u32` (never in practice).
pub fn encoded_len(events: &[MidiEvent]) -> usize {
    let mut body = SEQUENCE_BODY_PREFIX;
    for event in events {
        body += control_stride(event.len as usize);
    }
    8 + body
}

/// Writes `events` as a `spa_pod_sequence` into `out`, returning its length.
///
/// Returns `None` when `out` is too small, so the caller can drop the events
/// rather than corrupt the buffer. `unit` is the sequence's offset unit; `0`
/// means the offsets are sample frames, which is what PipeWire's MIDI tools use.
pub fn encode_events(events: &[MidiEvent], unit: u32, out: &mut [u8]) -> Option<usize> {
    let total = encoded_len(events);
    if out.len() < total {
        return None;
    }
    out[..total].fill(0);
    let body = total - 8;
    out[0..4].copy_from_slice(&(body as u32).to_le_bytes());
    out[4..8].copy_from_slice(&SPA_TYPE_SEQUENCE.to_le_bytes());
    out[8..12].copy_from_slice(&unit.to_le_bytes());
    // out[12..16] is the body's alignment pad, already zeroed.

    let mut cursor = SEQUENCE_PREFIX;
    for event in events {
        let len = event.len as usize;
        out[cursor..cursor + 4].copy_from_slice(&event.offset.to_le_bytes());
        out[cursor + 4..cursor + 8].copy_from_slice(&SPA_CONTROL_MIDI.to_le_bytes());
        out[cursor + 8..cursor + 12].copy_from_slice(&(len as u32).to_le_bytes());
        out[cursor + 12..cursor + 16].copy_from_slice(&SPA_TYPE_BYTES.to_le_bytes());
        out[cursor + 16..cursor + 16 + len].copy_from_slice(event.as_bytes());
        // The remainder of the stride stays zeroed.
        cursor += control_stride(len);
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_sequence_has_just_the_unit_body() {
        let mut out = [0u8; 32];
        let len = encode_events(&[], 7, &mut out).unwrap();
        assert_eq!(len, 16);
        assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 8);
        assert_eq!(
            u32::from_le_bytes(out[4..8].try_into().unwrap()),
            SPA_TYPE_SEQUENCE
        );
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 7);
    }

    #[test]
    fn one_note_on_is_laid_out_like_spa() {
        let mut out = [0u8; 64];
        let event = MidiEvent::new(3, &[0x90, 60, 100]).unwrap();
        let len = encode_events(&[event], 0, &mut out).unwrap();
        // body = 8 (unit/pad) + round_up(16 + 3, 8) = 8 + 24 = 32, total 40.
        assert_eq!(len, 40);
        assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 32);
        // The control starts after the prefix.
        assert_eq!(u32::from_le_bytes(out[16..20].try_into().unwrap()), 3);
        assert_eq!(
            u32::from_le_bytes(out[20..24].try_into().unwrap()),
            SPA_CONTROL_MIDI
        );
        assert_eq!(u32::from_le_bytes(out[24..28].try_into().unwrap()), 3);
        assert_eq!(
            u32::from_le_bytes(out[28..32].try_into().unwrap()),
            SPA_TYPE_BYTES
        );
        assert_eq!(&out[32..35], &[0x90, 60, 100]);
        // The 5-byte pad is zero.
        assert_eq!(&out[35..40], &[0, 0, 0, 0, 0]);
    }

    #[test]
    fn two_events_are_eight_byte_aligned() {
        let mut out = [0u8; 128];
        let first = MidiEvent::new(0, &[0x90, 60, 100]).unwrap();
        let second = MidiEvent::new(10, &[0xB0, 7, 127]).unwrap();
        let len = encode_events(&[first, second], 0, &mut out).unwrap();
        assert_eq!(len, 16 + 24 + 24);
        // The second control begins on the second stride.
        assert_eq!(u32::from_le_bytes(out[40..44].try_into().unwrap()), 10);
    }

    #[test]
    fn a_full_message_pads_to_the_next_eight() {
        // A 16-byte sysex fits exactly: 16 + 16 = 32, already aligned.
        let message = [0xF0u8; 16];
        let event = MidiEvent::new(0, &message).unwrap();
        let mut out = [0u8; 64];
        let len = encode_events(&[event], 0, &mut out).unwrap();
        assert_eq!(len, 8 + 8 + 32);
    }

    #[test]
    fn an_undersized_buffer_is_rejected() {
        let mut out = [0u8; 20];
        let event = MidiEvent::new(0, &[0x90, 60, 100]).unwrap();
        assert!(encode_events(&[event], 0, &mut out).is_none());
    }

    #[test]
    fn a_long_message_is_rejected() {
        assert!(MidiEvent::new(0, &[0u8; MAX_MIDI_BYTES + 1]).is_none());
    }
}
