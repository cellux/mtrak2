//! Temporary nibble edit buffers for the pattern grid.
//!
//! A cell being edited holds an eight-nibble macro-call buffer and, when
//! offsets are visible, a four-nibble offset buffer. The buffers are the source
//! of truth while they contain blanks; conversion to a four-byte macro call is
//! attempted after every keystroke, and blanks are zero-filled when the user
//! leaves the cell. The grid performs no status/type validation: any four-byte
//! call is a valid slot value.

use mtrak_core::composition::Slot;
use mtrak_core::event::MacroCall;

/// Number of event nibbles in one cell: four macro-call bytes.
pub const EVENT_NIBBLES: usize = 8;
/// Number of offset nibbles when offsets are visible.
pub const OFFSET_NIBBLES: usize = 4;

/// A temporary edit buffer for one pattern cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellEdit {
    /// The row being edited.
    pub row: usize,
    /// The track being edited.
    pub track: usize,
    /// Macro-call nibbles (`None` = blank).
    pub event: [Option<u8>; EVENT_NIBBLES],
    /// Offset nibbles (`None` = blank).
    pub offset: [Option<u8>; OFFSET_NIBBLES],
    /// Whether the offset buffer participates in the cursor.
    pub offset_visible: bool,
    /// Whether the current offset value is out of range (displayed red).
    pub offset_invalid: bool,
}

impl CellEdit {
    /// A blank buffer for an empty cell.
    pub fn blank(row: usize, track: usize, offset_visible: bool) -> Self {
        CellEdit {
            row,
            track,
            event: [None; EVENT_NIBBLES],
            offset: [None; OFFSET_NIBBLES],
            offset_visible,
            offset_invalid: false,
        }
    }

    /// A buffer populated from a slot, or blank for an empty slot.
    pub fn from_slot(row: usize, track: usize, slot: &Slot, offset_visible: bool) -> Self {
        let mut edit = CellEdit::blank(row, track, offset_visible);
        edit.event = call_nibbles(slot.event);
        let offset = slot.offset;
        for (i, nibble) in edit.offset.iter_mut().enumerate() {
            let shift = (OFFSET_NIBBLES - 1 - i) * 4;
            *nibble = Some(((offset >> shift) & 0x0F) as u8);
        }
        edit
    }

    /// The number of addressable nibbles in the cell.
    pub fn nibble_count(&self) -> usize {
        if self.offset_visible {
            EVENT_NIBBLES + OFFSET_NIBBLES
        } else {
            EVENT_NIBBLES
        }
    }

    /// The value of macro-call byte `index`, if both nibbles are present.
    pub fn event_byte(&self, index: usize) -> Option<u8> {
        let hi = self.event.get(index * 2).copied().flatten()?;
        let lo = self.event.get(index * 2 + 1).copied().flatten()?;
        Some((hi << 4) | lo)
    }

    /// Sets the nibble at `index` (event first, then offset when visible).
    pub fn set_nibble(&mut self, index: usize, value: u8) {
        let value = value & 0x0F;
        if index < EVENT_NIBBLES {
            self.event[index] = Some(value);
        } else if self.offset_visible && index < EVENT_NIBBLES + OFFSET_NIBBLES {
            self.offset[index - EVENT_NIBBLES] = Some(value);
            self.offset_invalid = false;
        }
    }

    /// Blanks the nibble at `index`, if the cell has one.
    pub fn clear_nibble(&mut self, index: usize) {
        if index < EVENT_NIBBLES {
            self.event[index] = None;
        } else if self.offset_visible && index < EVENT_NIBBLES + OFFSET_NIBBLES {
            self.offset[index - EVENT_NIBBLES] = None;
            self.offset_invalid = false;
        }
    }

    /// Whether every macro-call nibble is blank.
    pub fn event_is_blank(&self) -> bool {
        self.event.iter().all(Option::is_none)
    }

    /// Converts the buffer to a macro call when all four bytes are present.
    ///
    /// Incomplete input returns `None`; the caller keeps the buffer.
    pub fn try_call(&self) -> Option<MacroCall> {
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = self.event_byte(index)?;
        }
        Some(MacroCall::from_bytes(bytes))
    }

    /// The macro call committed when the user leaves the cell.
    ///
    /// A blank buffer clears the slot; otherwise blanks are zero-filled.
    pub fn finalize_call(&self) -> Option<MacroCall> {
        if self.event_is_blank() {
            return None;
        }
        let mut filled = self.clone();
        for nibble in filled.event.iter_mut() {
            *nibble = Some(nibble.unwrap_or(0));
        }
        filled.try_call()
    }

    /// The offset value if every nibble is present and the value is in range.
    pub fn try_offset(&self, max: u32) -> Option<u32> {
        let mut value = 0u32;
        for nibble in self.offset {
            let nibble = nibble?;
            value = value * 16 + u32::from(nibble);
        }
        (value < max).then_some(value)
    }

    /// The offset committed when the user leaves the cell, clamped in range.
    pub fn finalize_offset(&self, max: u32) -> u32 {
        let mut value = 0u32;
        for nibble in self.offset {
            value = value * 16 + u32::from(nibble.unwrap_or(0));
        }
        value.min(max.saturating_sub(1))
    }

    /// Renders the macro-call nibbles, using `·` for blanks.
    pub fn event_text(&self) -> String {
        self.event
            .iter()
            .map(|n| nibble_char(*n))
            .collect::<String>()
    }

    /// Renders the offset nibbles, using `·` for blanks.
    pub fn offset_text(&self) -> String {
        self.offset
            .iter()
            .map(|n| nibble_char(*n))
            .collect::<String>()
    }
}

/// Extracts the eight nibbles of a macro call, blank for an empty slot.
pub fn call_nibbles(call: Option<MacroCall>) -> [Option<u8>; EVENT_NIBBLES] {
    let mut out = [None; EVENT_NIBBLES];
    let Some(call) = call else {
        return out;
    };
    for (index, byte) in call.bytes().iter().enumerate() {
        out[index * 2] = Some(byte >> 4);
        out[index * 2 + 1] = Some(byte & 0x0F);
    }
    out
}

fn nibble_char(nibble: Option<u8>) -> char {
    match nibble {
        Some(value) => char::from_digit(u32::from(value & 0x0F), 16)
            .unwrap_or('?')
            .to_ascii_uppercase(),
        None => '·',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note_call() -> MacroCall {
        MacroCall::new(0x00, 0x90, 60, 100)
    }

    #[test]
    fn existing_calls_populate_the_buffer() {
        let slot = Slot {
            event: Some(note_call()),
            offset: 0x12,
        };
        let edit = CellEdit::from_slot(0, 0, &slot, true);
        assert_eq!(edit.event_text(), "00903C64");
        assert_eq!(edit.offset_text(), "0012");
        assert_eq!(edit.try_call(), Some(note_call()));
        assert_eq!(edit.try_offset(24), Some(0x12));
    }

    #[test]
    fn empty_buffers_begin_blank_and_finalize_to_empty() {
        let mut edit = CellEdit::blank(0, 0, false);
        assert!(edit.event_is_blank());
        assert_eq!(edit.try_call(), None);
        assert_eq!(edit.finalize_call(), None);
        // Typing a complete call commits it.
        for (i, nibble) in [0, 0, 9, 0, 3, 0xC, 6, 4].into_iter().enumerate() {
            edit.set_nibble(i, nibble);
        }
        assert_eq!(edit.try_call(), Some(note_call()));
    }

    #[test]
    fn incomplete_input_is_zero_filled_on_commit() {
        let mut edit = CellEdit::blank(0, 0, false);
        // Only the macro ID is typed: the arguments commit as zero.
        edit.set_nibble(0, 4);
        edit.set_nibble(1, 1);
        assert_eq!(edit.try_call(), None);
        assert_eq!(edit.finalize_call(), Some(MacroCall::new(0x41, 0, 0, 0)));
    }

    #[test]
    fn clearing_a_nibble_blanks_it() {
        let mut edit = CellEdit::blank(0, 0, true);
        edit.set_nibble(0, 9);
        edit.set_nibble(8, 7);
        edit.clear_nibble(0);
        edit.clear_nibble(8);
        assert_eq!(edit.event_text(), "········");
        assert_eq!(edit.offset_text(), "····");
        // Out-of-range indices are ignored.
        edit.clear_nibble(12);
    }

    #[test]
    fn any_four_byte_call_is_accepted() {
        let mut edit = CellEdit::blank(0, 0, false);
        for (i, nibble) in [0x8, 0x0, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6]
            .into_iter()
            .enumerate()
        {
            edit.set_nibble(i, nibble);
        }
        assert_eq!(
            edit.try_call(),
            Some(MacroCall::new(0x80, 0x12, 0x34, 0x56))
        );
    }

    #[test]
    fn offset_validation_and_clamping() {
        let mut edit = CellEdit::blank(0, 0, true);
        for (i, nibble) in [0, 0, 0, 5].into_iter().enumerate() {
            edit.set_nibble(EVENT_NIBBLES + i, nibble);
        }
        assert_eq!(edit.try_offset(24), Some(5));
        // 0x0018 == 24, which is outside the valid `0..24` range.
        edit.set_nibble(EVENT_NIBBLES + 2, 0x1);
        edit.set_nibble(EVENT_NIBBLES + 3, 0x8);
        assert_eq!(edit.try_offset(24), None, "out of range stays buffered");
        assert_eq!(edit.finalize_offset(24), 23, "clamped to the last tick");
    }
}
