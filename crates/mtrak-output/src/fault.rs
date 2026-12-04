//! Real-time fault reporting.
//!
//! The audio callback must not perform UI work or blocking control operations,
//! so it publishes a fault into an atomic bitfield (decision D13). The
//! control/playback side reads it and turns it into a fail-stop diagnostic.

use std::sync::atomic::{AtomicU32, Ordering};

/// A fault raised by the audio path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    /// A voice command named a graph the current runtime does not have.
    UnknownGraph,
    /// Writing an external MIDI message failed.
    MidiOutput,
    /// The PipeWire MIDI output buffer overflowed.
    MidiOverflow,
    /// The PipeWire connection was lost.
    Disconnected,
    /// PipeWire renegotiated the sample rate or quantum.
    Renegotiated,
}

impl Fault {
    /// Every fault, indexed by its bit.
    pub const ALL: [Fault; 5] = [
        Fault::UnknownGraph,
        Fault::MidiOutput,
        Fault::MidiOverflow,
        Fault::Disconnected,
        Fault::Renegotiated,
    ];

    /// The bit index of this fault.
    pub fn index(self) -> u32 {
        match self {
            Fault::UnknownGraph => 0,
            Fault::MidiOutput => 1,
            Fault::MidiOverflow => 2,
            Fault::Disconnected => 3,
            Fault::Renegotiated => 4,
        }
    }

    /// A stable machine-readable name (kebab-case).
    pub fn kind(self) -> &'static str {
        match self {
            Fault::UnknownGraph => "unknown-graph",
            Fault::MidiOutput => "midi-output",
            Fault::MidiOverflow => "midi-overflow",
            Fault::Disconnected => "disconnected",
            Fault::Renegotiated => "renegotiated",
        }
    }

    /// A human-readable message.
    pub fn message(self) -> &'static str {
        match self {
            Fault::UnknownGraph => "a voice command named an unknown graph",
            Fault::MidiOutput => "writing external MIDI output failed",
            Fault::MidiOverflow => "the MIDI output buffer overflowed",
            Fault::Disconnected => "the PipeWire connection was lost",
            Fault::Renegotiated => {
                "PipeWire renegotiated the sample rate or quantum; restart playback"
            }
        }
    }
}

/// An atomic set of raised faults.
#[derive(Default)]
pub struct Faults {
    bits: AtomicU32,
}

impl Faults {
    /// Creates an empty fault set.
    pub fn new() -> Faults {
        Faults::default()
    }

    /// Raises `fault`. Lock-free and safe from the audio thread.
    pub fn raise(&self, fault: Fault) {
        self.bits.fetch_or(1 << fault.index(), Ordering::Release);
    }

    /// Whether any fault is currently set.
    pub fn is_set(&self) -> bool {
        self.bits.load(Ordering::Acquire) != 0
    }

    /// The lowest-indexed fault that is set.
    pub fn peek(&self) -> Option<Fault> {
        let bits = self.bits.load(Ordering::Acquire);
        if bits == 0 {
            return None;
        }
        Fault::ALL
            .into_iter()
            .find(|fault| bits & (1 << fault.index()) != 0)
    }

    /// Every fault that is currently set, lowest index first.
    ///
    /// Read-only, so a diagnostic can report faults without consuming them.
    pub fn raised(&self) -> Vec<Fault> {
        let bits = self.bits.load(Ordering::Acquire);
        Fault::ALL
            .into_iter()
            .filter(|fault| bits & (1 << fault.index()) != 0)
            .collect()
    }

    /// Removes and returns the lowest-indexed fault that is set.
    pub fn take(&self) -> Option<Fault> {
        let fault = self.peek()?;
        self.bits.fetch_and(!(1 << fault.index()), Ordering::AcqRel);
        Some(fault)
    }

    /// Clears one fault, leaving the others set.
    pub fn clear_fault(&self, fault: Fault) {
        self.bits.fetch_and(!(1 << fault.index()), Ordering::AcqRel);
    }

    /// Clears every fault.
    pub fn clear(&self) {
        self.bits.store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faults_round_trip_through_the_bitfield() {
        let faults = Faults::new();
        assert!(!faults.is_set());
        faults.raise(Fault::Disconnected);
        faults.raise(Fault::MidiOverflow);
        assert!(faults.is_set());
        // The lowest-indexed fault is reported first.
        assert_eq!(faults.peek(), Some(Fault::MidiOverflow));
        assert_eq!(faults.take(), Some(Fault::MidiOverflow));
        assert_eq!(faults.take(), Some(Fault::Disconnected));
        assert_eq!(faults.take(), None);
        assert!(!faults.is_set());
    }

    #[test]
    fn reports_every_raised_fault_without_consuming_it() {
        let faults = Faults::new();
        faults.raise(Fault::Disconnected);
        faults.raise(Fault::UnknownGraph);
        assert_eq!(
            faults.raised(),
            vec![Fault::UnknownGraph, Fault::Disconnected]
        );
        // Reading does not clear.
        assert_eq!(faults.raised().len(), 2);
        assert!(faults
            .raised()
            .iter()
            .any(|fault| fault.kind() == "disconnected"));
    }

    #[test]
    fn every_fault_has_a_stable_kind() {
        assert_eq!(Fault::UnknownGraph.kind(), "unknown-graph");
        assert_eq!(Fault::MidiOutput.kind(), "midi-output");
        assert_eq!(Fault::MidiOverflow.kind(), "midi-overflow");
        assert_eq!(Fault::Disconnected.kind(), "disconnected");
        assert_eq!(Fault::Renegotiated.kind(), "renegotiated");
    }

    #[test]
    fn clearing_one_fault_leaves_the_others() {
        let faults = Faults::new();
        faults.raise(Fault::Disconnected);
        faults.raise(Fault::MidiOverflow);
        faults.clear_fault(Fault::Disconnected);
        assert_eq!(faults.peek(), Some(Fault::MidiOverflow));
        faults.clear_fault(Fault::MidiOverflow);
        assert!(!faults.is_set());
    }

    #[test]
    fn every_fault_has_a_message() {
        for fault in Fault::ALL {
            assert!(!fault.message().is_empty());
        }
    }
}
