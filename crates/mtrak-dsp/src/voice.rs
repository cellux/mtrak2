//! A sounding voice: per-voice state and the block interpreter.
//!
//! A [`Voice`] evaluates its graph's scalar/time parameters once at activation,
//! allocates its persistent state, and renders the compiled graph in blocks by
//! asking each [`ExecOp`] to process its slice. The interpreter honors an
//! activation offset and a completion offset inside a quantum without splitting
//! the quantum (decision D5). A voice is complete once its derived fixed
//! envelope duration has elapsed; a graph with no bounding op is an unbounded
//! drone.

use mtrak_core::audio::{SampleTimeline, TimeSpec};
use mtrak_core::timing::Ticks;

use crate::arena::Scratch;
use crate::ir::{CompiledGraph, ParamUnit, ProcessCtx};

/// A resumable, block-rendered voice.
#[derive(Clone, Debug)]
pub struct Voice {
    params: Vec<f64>,
    state: Vec<f64>,
    elapsed: u64,
    voice_frames: Option<u64>,
    active: bool,
    energy: f64,
    rms: f32,
}

impl Voice {
    /// Evaluates `graph`'s parameters and creates a voice activated at `tick`.
    ///
    /// `inputs` holds the resolved input values in slot order. Time parameters
    /// are converted to whole frames once, using the tempo and sample rate in
    /// force at activation (decision D1).
    pub fn start(
        graph: &CompiledGraph,
        inputs: &[f64],
        timeline: &SampleTimeline,
        activation_tick: Ticks,
    ) -> Voice {
        let mut voice = Voice::empty(graph);
        voice.reset_from_inputs(graph, inputs, timeline, activation_tick);
        voice
    }

    /// An inactive voice with its parameter and state storage preallocated.
    ///
    /// The audio thread activates it with [`Voice::reset_from_inputs`], so a
    /// voice start never allocates.
    pub fn empty(graph: &CompiledGraph) -> Voice {
        Voice {
            params: vec![0.0; graph.params.len()],
            state: vec![0.0; graph.state_words as usize],
            elapsed: 0,
            voice_frames: None,
            active: false,
            energy: 0.0,
            rms: 0.0,
        }
    }

    /// Re-evaluates the graph's parameters and reactivates this voice.
    ///
    /// The parameter and state vectors are already allocated, so this is
    /// allocation-free. Time parameters are converted to whole frames using
    /// `timeline` at `activation_tick` (decision D1).
    pub fn reset_from_inputs(
        &mut self,
        graph: &CompiledGraph,
        inputs: &[f64],
        timeline: &SampleTimeline,
        activation_tick: Ticks,
    ) {
        self.params.clear();
        for param in &graph.params {
            let value = param.expr.eval(inputs);
            let value = match param.unit {
                ParamUnit::Scalar => value,
                ParamUnit::Seconds => frames(timeline, TimeSpec::seconds(value), activation_tick),
                ParamUnit::Beats => frames(timeline, TimeSpec::beats(value), activation_tick),
                ParamUnit::Ticks => frames(timeline, TimeSpec::ticks(value), activation_tick),
            };
            self.params.push(value);
        }
        self.state.fill(0.0);
        self.elapsed = 0;
        self.voice_frames = derived_frames(graph, &self.params);
        self.active = true;
        self.energy = 0.0;
        self.rms = 0.0;
    }

    /// Renders `count` frames into the arena, starting at `offset`.
    ///
    /// Only `[offset, offset + count)` is written, so a voice may start or
    /// finish part-way through a quantum.
    pub fn render(
        &mut self,
        graph: &CompiledGraph,
        scratch: &mut Scratch,
        sample_rate: f64,
        offset: usize,
        count: usize,
    ) {
        if !self.active || count == 0 {
            return;
        }
        let end = offset + count;
        {
            let Voice { params, state, .. } = self;
            let params = params.as_slice();
            for instruction in &graph.instructions {
                let base = instruction.state as usize;
                let words = instruction.state_words() as usize;
                let mut ctx = ProcessCtx {
                    params,
                    scratch,
                    sample_rate,
                    offset,
                    end,
                };
                instruction.op.process(
                    &mut ctx,
                    instruction.out,
                    &instruction.operands,
                    &mut state[base..base + words],
                );
            }
        }

        self.elapsed += count as u64;
        if let Some(total) = self.voice_frames {
            if self.elapsed >= total {
                self.active = false;
            }
        }
    }

    /// Whether the voice can still render.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Frames rendered since activation.
    pub fn elapsed(&self) -> u64 {
        self.elapsed
    }

    /// The derived fixed duration, or `None` for an unbounded drone.
    pub fn voice_frames(&self) -> Option<u64> {
        self.voice_frames
    }

    /// The evaluated scalar/time parameters, in index order.
    pub fn params(&self) -> &[f64] {
        &self.params
    }

    /// The persistent-state words.
    pub fn state(&self) -> &[f64] {
        &self.state
    }

    /// Adds this quantum's squared stereo energy to the running total.
    pub fn accumulate_energy(&mut self, energy: f64) {
        self.energy += energy;
    }

    /// Reduces the accumulated energy to an RMS over `frames` and resets it.
    pub fn reduce_rms(&mut self, frames: usize) -> f32 {
        let rms = if frames == 0 {
            0.0
        } else {
            (self.energy / frames as f64).sqrt() as f32
        };
        self.energy = 0.0;
        self.rms = rms;
        rms
    }

    /// The RMS of the previous rendered quantum.
    pub fn rms(&self) -> f32 {
        self.rms
    }
}

fn frames(timeline: &SampleTimeline, spec: TimeSpec, activation_tick: Ticks) -> f64 {
    timeline.duration_frames(spec, activation_tick).value() as f64
}

/// The maximum derived fixed duration across all bounding operations.
fn derived_frames(graph: &CompiledGraph, params: &[f64]) -> Option<u64> {
    let mut total: Option<u64> = None;
    for instruction in &graph.instructions {
        if let Some(frames) = instruction.op.voice_frames(params, &instruction.operands) {
            total = Some(total.map_or(frames, |current| current.max(frames)));
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile::compile;
    use crate::graph::GraphBuilder;
    use mtrak_core::audio::SampleTimeline;
    use mtrak_core::timing::{Bpm, TempoMap};

    fn timeline(sample_rate: u32) -> SampleTimeline {
        SampleTimeline::new(
            sample_rate,
            24,
            TempoMap::from_bpm(Bpm::from_int(120).unwrap()),
        )
        .unwrap()
    }

    fn sine_graph() -> CompiledGraph {
        let mut b = GraphBuilder::standard();
        let freq = b.input("freq");
        let out = b.sine(freq).unwrap();
        compile(&b.finish(out).unwrap()).unwrap()
    }

    #[test]
    fn sine_oscillates_at_the_requested_frequency() {
        let graph = sine_graph();
        let mut voice = Voice::start(&graph, &[2.0], &timeline(8), 0);
        let mut scratch = Scratch::new(graph.mono_buffers as usize, 8);
        voice.render(&graph, &mut scratch, 8.0, 0, 4);
        let out = scratch.buffer(graph.output.base);
        assert!((out[0] - 0.0).abs() < 1e-6, "{out:?}");
        assert!((out[1] - 1.0).abs() < 1e-6, "{out:?}");
        assert!((out[2] - 0.0).abs() < 1e-6, "{out:?}");
        assert!((out[3] + 1.0).abs() < 1e-6, "{out:?}");
    }

    fn adsr_graph(
        attack: f64,
        decay: f64,
        sustain: f64,
        sustain_duration: f64,
        release: f64,
    ) -> CompiledGraph {
        let mut b = GraphBuilder::standard();
        let sr = 48_000.0;
        let a = b.constant(attack / sr);
        let attack = b.seconds(a).unwrap();
        let d = b.constant(decay / sr);
        let decay = b.seconds(d).unwrap();
        let s = b.constant(sustain);
        let sd = b.constant(sustain_duration / sr);
        let sustain_duration = b.seconds(sd).unwrap();
        let r = b.constant(release / sr);
        let release = b.seconds(r).unwrap();
        let out = b.adsr(attack, decay, s, sustain_duration, release).unwrap();
        compile(&b.finish(out).unwrap()).unwrap()
    }

    #[test]
    fn adsr_follows_its_stages() {
        let graph = adsr_graph(4.0, 4.0, 0.5, 4.0, 4.0);
        let mut voice = Voice::start(&graph, &[], &timeline(48_000), 0);
        assert_eq!(voice.voice_frames(), Some(16));
        let mut scratch = Scratch::new(graph.mono_buffers as usize, 16);
        voice.render(&graph, &mut scratch, 48_000.0, 0, 16);
        let out = scratch.buffer(graph.output.base);
        let expected = [
            0.0, 0.25, 0.5, 0.75, // attack
            1.0, 0.875, 0.75, 0.625, // decay
            0.5, 0.5, 0.5, 0.5, // sustain
            0.5, 0.375, 0.25, 0.125, // release
        ];
        for (i, value) in expected.iter().enumerate() {
            assert!(
                (out[i] - value).abs() < 1e-5,
                "frame {i}: {} != {value}",
                out[i]
            );
        }
    }

    #[test]
    fn voice_completes_after_its_derived_duration() {
        let graph = adsr_graph(4.0, 4.0, 0.5, 4.0, 4.0);
        let mut voice = Voice::start(&graph, &[], &timeline(48_000), 0);
        let mut scratch = Scratch::new(graph.mono_buffers as usize, 4);
        for _ in 0..4 {
            assert!(voice.is_active());
            voice.render(&graph, &mut scratch, 48_000.0, 0, 4);
        }
        assert_eq!(voice.elapsed(), 16);
        assert!(!voice.is_active());
    }

    #[test]
    fn activation_offset_leaves_the_prefix_untouched() {
        let graph = adsr_graph(4.0, 4.0, 0.5, 4.0, 4.0);
        let mut voice = Voice::start(&graph, &[], &timeline(48_000), 0);
        let mut scratch = Scratch::new(graph.mono_buffers as usize, 16);
        voice.render(&graph, &mut scratch, 48_000.0, 4, 4);
        let out = scratch.buffer(graph.output.base);
        assert_eq!(&out[0..4], &[0.0, 0.0, 0.0, 0.0]);
        assert!((out[4] - 0.0).abs() < 1e-6);
        assert!((out[5] - 0.25).abs() < 1e-6);
        assert!((out[6] - 0.5).abs() < 1e-6);
        assert!((out[7] - 0.75).abs() < 1e-6);
    }

    #[test]
    fn mul_scales_a_mono_signal() {
        let mut b = GraphBuilder::standard();
        let freq = b.constant(2.0);
        let osc = b.sine(freq).unwrap();
        let gain = b.constant(0.5);
        let out = b.mul(osc, gain).unwrap();
        let graph = compile(&b.finish(out).unwrap()).unwrap();
        let mut voice = Voice::start(&graph, &[], &timeline(8), 0);
        let mut scratch = Scratch::new(graph.mono_buffers as usize, 4);
        voice.render(&graph, &mut scratch, 8.0, 0, 4);
        let out = scratch.buffer(graph.output.base);
        assert!((out[1] - 0.5).abs() < 1e-6, "{out:?}");
        assert!((out[3] + 0.5).abs() < 1e-6, "{out:?}");
    }

    #[test]
    fn rms_tracks_energy_over_a_quantum() {
        let graph = sine_graph();
        let mut voice = Voice::start(&graph, &[2.0], &timeline(8), 0);
        voice.accumulate_energy(2.0);
        let rms = voice.reduce_rms(4);
        assert!((rms - 0.5_f32.sqrt()).abs() < 1e-6);
        assert_eq!(voice.rms(), rms);
        assert!((voice.reduce_rms(4)).abs() < 1e-6);
    }
}
