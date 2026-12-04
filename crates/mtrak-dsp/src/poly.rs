//! A fixed-size polyphonic voice pool with deterministic stealing.
//!
//! `poly n mode` wraps a single-voice graph in a fixed pool of `n` voices
//! (decision D6). When every voice is busy, `:oldest` terminates the oldest
//! active voice immediately, `:quietest` terminates the voice with the lowest
//! RMS from the previous rendered quantum, and `:reject` drops the new voice
//! without error. Immediate termination preserves the replacement voice's exact
//! timestamp; equal RMS is broken by oldest voice first.
//!
//! Each voice's parameter and state storage is preallocated when the pool is
//! built, so starting a voice on the audio thread never allocates.

use std::sync::Arc;

use mtrak_core::audio::SampleTimeline;

use crate::arena::Scratch;
use crate::ir::CompiledGraph;
use crate::mixer::Mixer;
use crate::voice::Voice;

/// How a busy pool makes room for a new voice.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StealingMode {
    /// Terminate the oldest active voice immediately.
    Oldest,
    /// Terminate the lowest previous-quantum-RMS voice immediately.
    Quietest,
    /// Drop the new voice without error.
    Reject,
}

impl StealingMode {
    /// Parses a mode name such as `:oldest`.
    pub fn parse(name: &str) -> Option<StealingMode> {
        match name.trim_start_matches(':') {
            "oldest" => Some(StealingMode::Oldest),
            "quietest" => Some(StealingMode::Quietest),
            "reject" => Some(StealingMode::Reject),
            _ => None,
        }
    }

    /// The mode's canonical name.
    pub fn name(self) -> &'static str {
        match self {
            StealingMode::Oldest => "oldest",
            StealingMode::Quietest => "quietest",
            StealingMode::Reject => "reject",
        }
    }
}

/// The result of starting a voice.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StartOutcome {
    /// The voice started in this slot.
    Started {
        /// The pool slot the voice occupies.
        slot: usize,
    },
    /// The pool was busy and the `:reject` policy dropped the voice.
    Rejected,
}

/// One preallocated voice slot.
struct Slot {
    voice: Voice,
    /// The frame within the current quantum where the voice begins.
    start_offset: usize,
    /// Start order, for the oldest tie-break.
    sequence: u64,
    /// Whether the slot holds a sounding voice.
    active: bool,
}

/// A fixed-size pool of voices over one compiled graph.
pub struct Poly {
    graph: Arc<CompiledGraph>,
    mode: StealingMode,
    slots: Vec<Slot>,
    next_sequence: u64,
}

impl Poly {
    /// Creates a pool of `voices` voices over `graph`, preallocating their
    /// parameter and state storage.
    pub fn new(graph: Arc<CompiledGraph>, voices: usize, mode: StealingMode) -> Poly {
        let slots = (0..voices)
            .map(|_| Slot {
                voice: Voice::empty(&graph),
                start_offset: 0,
                sequence: 0,
                active: false,
            })
            .collect();
        Poly {
            graph,
            mode,
            slots,
            next_sequence: 1,
        }
    }

    /// The pool size.
    pub fn voices(&self) -> usize {
        self.slots.len()
    }

    /// The stealing mode.
    pub fn mode(&self) -> StealingMode {
        self.mode
    }

    /// The number of sounding voices.
    pub fn active(&self) -> usize {
        self.slots.iter().filter(|slot| slot.active).count()
    }

    /// The compiled graph the pool renders.
    pub fn graph(&self) -> &CompiledGraph {
        &self.graph
    }

    /// Starts a voice at `offset` frames into the current quantum.
    ///
    /// `inputs` are the resolved input values in slot order; the voice's time
    /// parameters are converted through `timeline`. This never allocates.
    pub fn start(
        &mut self,
        inputs: &[f64],
        timeline: &SampleTimeline,
        offset: usize,
    ) -> StartOutcome {
        let slot = match self.free_slot() {
            Some(slot) => slot,
            None => match self.mode {
                StealingMode::Reject => return StartOutcome::Rejected,
                StealingMode::Oldest => self.oldest_slot(),
                StealingMode::Quietest => self.quietest_slot(),
            },
        };
        self.slots[slot]
            .voice
            .reset_from_inputs(&self.graph, inputs, timeline, 0);
        self.slots[slot].start_offset = offset;
        self.slots[slot].sequence = self.next_sequence;
        self.slots[slot].active = true;
        self.next_sequence += 1;
        StartOutcome::Started { slot }
    }

    fn free_slot(&self) -> Option<usize> {
        self.slots.iter().position(|slot| !slot.active)
    }

    fn oldest_slot(&self) -> usize {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.active)
            .min_by_key(|(_, slot)| slot.sequence)
            .map(|(index, _)| index)
            .unwrap_or(0)
    }

    fn quietest_slot(&self) -> usize {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.active)
            .min_by(|(_, a), (_, b)| {
                a.voice
                    .rms()
                    .total_cmp(&b.voice.rms())
                    .then(a.sequence.cmp(&b.sequence))
            })
            .map(|(index, _)| index)
            .unwrap_or(0)
    }

    /// Renders every active voice over one quantum and reduces its RMS.
    ///
    /// Each voice honors its activation offset within the quantum and stops at
    /// its derived duration; the master is left for the caller to clamp.
    pub fn render_quantum(
        &mut self,
        scratch: &mut Scratch,
        sample_rate: f64,
        quantum: usize,
        mixer: &Mixer,
        left: &mut [f32],
        right: &mut [f32],
    ) {
        let graph = &self.graph;
        for slot in &mut self.slots {
            if !slot.active {
                continue;
            }
            let voice = &mut slot.voice;
            if !voice.is_active() {
                slot.active = false;
                continue;
            }
            let start = slot.start_offset.min(quantum);
            let remaining = voice
                .voice_frames()
                .map(|total| total.saturating_sub(voice.elapsed()) as usize)
                .unwrap_or(usize::MAX);
            let count = (quantum - start).min(remaining);
            if count > 0 {
                voice.render(graph, scratch, sample_rate, start, count);
                let energy = mixer.mix(scratch, graph.output, start, count, left, right);
                voice.accumulate_energy(energy);
            }
        }
        for slot in &mut self.slots {
            if slot.active {
                slot.voice.reduce_rms(quantum);
                slot.start_offset = 0;
            }
        }
        for slot in &mut self.slots {
            if slot.active && !slot.voice.is_active() {
                slot.active = false;
            }
        }
    }

    /// Silences every voice immediately.
    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.active = false;
            slot.start_offset = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile::compile;
    use crate::graph::GraphBuilder;
    use mtrak_core::timing::{Bpm, TempoMap};

    fn timeline() -> SampleTimeline {
        SampleTimeline::new(48_000, 24, TempoMap::from_bpm(Bpm::from_int(120).unwrap())).unwrap()
    }

    /// A drone whose amplitude is an input, so voices can differ in RMS.
    fn drone_graph() -> Arc<CompiledGraph> {
        let mut b = GraphBuilder::standard();
        let freq = b.input("freq");
        let amp = b.input("amp");
        let osc = b.sine(freq).unwrap();
        let out = b.mul(osc, amp).unwrap();
        Arc::new(compile(&b.finish(out).unwrap()).unwrap())
    }

    fn render(poly: &mut Poly, quantum: usize) -> (Vec<f32>, Vec<f32>) {
        let mut scratch = Scratch::new(poly.graph().mono_buffers as usize, quantum);
        let mut left = vec![0.0; quantum];
        let mut right = vec![0.0; quantum];
        let mixer = Mixer::default();
        poly.render_quantum(
            &mut scratch,
            48_000.0,
            quantum,
            &mixer,
            &mut left,
            &mut right,
        );
        (left, right)
    }

    #[test]
    fn fills_a_fixed_pool_then_rejects() {
        let mut poly = Poly::new(drone_graph(), 2, StealingMode::Reject);
        assert!(matches!(
            poly.start(&[440.0, 1.0], &timeline(), 0),
            StartOutcome::Started { slot: 0 }
        ));
        assert!(matches!(
            poly.start(&[440.0, 1.0], &timeline(), 0),
            StartOutcome::Started { slot: 1 }
        ));
        assert_eq!(
            poly.start(&[440.0, 1.0], &timeline(), 0),
            StartOutcome::Rejected
        );
        assert_eq!(poly.active(), 2);
    }

    #[test]
    fn oldest_steals_the_first_started_voice() {
        let mut poly = Poly::new(drone_graph(), 3, StealingMode::Oldest);
        for _ in 0..3 {
            poly.start(&[440.0, 1.0], &timeline(), 0);
        }
        let outcome = poly.start(&[440.0, 1.0], &timeline(), 0);
        assert_eq!(outcome, StartOutcome::Started { slot: 0 });
        assert_eq!(poly.active(), 3);
    }

    #[test]
    fn quietest_steals_the_lowest_rms_voice() {
        let mut poly = Poly::new(drone_graph(), 3, StealingMode::Quietest);
        poly.start(&[440.0, 1.0], &timeline(), 0);
        poly.start(&[440.0, 0.5], &timeline(), 0);
        poly.start(&[440.0, 0.1], &timeline(), 0);
        render(&mut poly, 64);
        // The amp=0.1 voice (slot 2) is the quietest.
        let outcome = poly.start(&[440.0, 1.0], &timeline(), 0);
        assert_eq!(outcome, StartOutcome::Started { slot: 2 });
    }

    #[test]
    fn equal_rms_is_broken_by_oldest_first() {
        let mut poly = Poly::new(drone_graph(), 3, StealingMode::Quietest);
        poly.start(&[440.0, 0.5], &timeline(), 0);
        poly.start(&[440.0, 0.5], &timeline(), 0);
        poly.start(&[440.0, 1.0], &timeline(), 0);
        render(&mut poly, 64);
        // Slots 0 and 1 tie; slot 0 is older and is stolen.
        let outcome = poly.start(&[440.0, 1.0], &timeline(), 0);
        assert_eq!(outcome, StartOutcome::Started { slot: 0 });
    }

    #[test]
    fn a_voice_started_mid_quantum_honors_its_offset() {
        let mut poly = Poly::new(drone_graph(), 1, StealingMode::Reject);
        poly.start(&[440.0, 1.0], &timeline(), 16);
        let (left, _) = render(&mut poly, 32);
        // The first 16 frames are silent; the sine starts at frame 16.
        assert!(left[0..16].iter().all(|s| *s == 0.0));
        assert!(left[16..].iter().any(|s| *s != 0.0));
    }

    #[test]
    fn finished_voices_free_their_slot() {
        // An ADSR voice completes after its derived duration.
        let mut b = GraphBuilder::standard();
        let freq = b.input("freq");
        let osc = b.sine(freq).unwrap();
        let a = b.constant(4.0 / 48_000.0);
        let attack = b.seconds(a).unwrap();
        let d = b.constant(4.0 / 48_000.0);
        let decay = b.seconds(d).unwrap();
        let sustain = b.constant(0.5);
        let sd = b.constant(4.0 / 48_000.0);
        let sustain_duration = b.seconds(sd).unwrap();
        let r = b.constant(4.0 / 48_000.0);
        let release = b.seconds(r).unwrap();
        let env = b
            .adsr(attack, decay, sustain, sustain_duration, release)
            .unwrap();
        let out = b.mul(osc, env).unwrap();
        let graph = Arc::new(compile(&b.finish(out).unwrap()).unwrap());

        let mut poly = Poly::new(graph, 1, StealingMode::Reject);
        assert!(matches!(
            poly.start(&[440.0], &timeline(), 0),
            StartOutcome::Started { slot: 0 }
        ));
        assert_eq!(poly.start(&[440.0], &timeline(), 0), StartOutcome::Rejected);
        render(&mut poly, 16);
        assert_eq!(poly.active(), 0);
        // The slot is reusable once the voice has completed.
        assert!(matches!(
            poly.start(&[440.0], &timeline(), 0),
            StartOutcome::Started { slot: 0 }
        ));
    }

    #[test]
    fn mode_names_round_trip() {
        assert_eq!(StealingMode::parse(":oldest"), Some(StealingMode::Oldest));
        assert_eq!(
            StealingMode::parse("quietest"),
            Some(StealingMode::Quietest)
        );
        assert_eq!(StealingMode::parse(":reject"), Some(StealingMode::Reject));
        assert_eq!(StealingMode::parse("nope"), None);
        assert_eq!(StealingMode::Quietest.name(), "quietest");
    }
}
