//! DSP graph construction and voice validation for one runtime.
//!
//! This module is the Rust side of the graph language: it owns a [`GraphBuilder`]
//! and the compiled [`GraphRuntime`]s, and validates `voice` starts against a
//! graph's declared input schema. The user-facing vocabulary is the Fennel
//! library in `dsp_library.fnl`, which calls the primitives the runtime injects
//! (decision D10).

use std::sync::Arc;

use mtrak_dsp::{
    compile, standard_registry, GraphBuilder, GraphError, GraphHandle, GraphRuntime, NodeId,
    Registry, StealingMode, VoiceCommand,
};

/// Errors from the DSP API.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DspError {
    /// A graph constructor was called outside module load/reload.
    #[error("graph construction is only allowed while a module is loaded, not from `run`")]
    InvalidContext,
    /// The underlying graph compiler rejected the graph.
    #[error(transparent)]
    Graph(#[from] GraphError),
    /// A graph handle does not name a graph in this runtime.
    #[error("unknown graph handle {0}")]
    UnknownGraph(u32),
    /// The parameter table named an input the graph does not declare.
    #[error("`voice` input {name:?} is not declared by the graph")]
    UnknownInput {
        /// The offending key.
        name: String,
    },
    /// The parameter table omitted a declared input.
    #[error("`voice` is missing the declared input {0:?}")]
    MissingInput(String),
}

/// Builds graphs and validates voice starts for one runtime.
pub struct DspContext {
    registry: Arc<Registry>,
    builder: GraphBuilder,
    graphs: Vec<GraphRuntime>,
    version: u32,
    building: usize,
}

impl Default for DspContext {
    fn default() -> Self {
        DspContext::new()
    }
}

impl DspContext {
    /// Creates an empty context with the standard node registry.
    pub fn new() -> DspContext {
        let registry = Arc::new(standard_registry());
        let builder = GraphBuilder::new(registry.clone());
        DspContext {
            registry,
            builder,
            graphs: Vec::new(),
            version: 0,
            building: 0,
        }
    }

    /// Clears every graph and starts a fresh builder.
    pub fn reset(&mut self) {
        self.builder = GraphBuilder::new(self.registry.clone());
        self.graphs.clear();
    }

    /// Sets the runtime version reported by new handles.
    pub fn set_version(&mut self, version: u32) {
        self.version = version;
    }

    /// The runtime version.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Enters module-load context, where graph construction is allowed.
    pub fn begin_build(&mut self) {
        self.building += 1;
    }

    /// Leaves module-load context.
    pub fn end_build(&mut self) {
        self.building = self.building.saturating_sub(1);
    }

    /// Whether graph construction is currently allowed.
    pub fn is_building(&self) -> bool {
        self.building > 0
    }

    /// The compiled graphs.
    pub fn graphs(&self) -> &[GraphRuntime] {
        &self.graphs
    }

    /// A compiled graph by id.
    pub fn graph_spec(&self, id: u32) -> Option<&GraphRuntime> {
        self.graphs.get(id as usize)
    }

    /// A handle for graph `id` at the current version.
    pub fn handle(&self, id: u32) -> GraphHandle {
        GraphHandle::new(self.version, id)
    }

    fn require_building(&self) -> Result<(), DspError> {
        if self.is_building() {
            Ok(())
        } else {
            Err(DspError::InvalidContext)
        }
    }

    /// Records a scalar constant node.
    pub fn constant(&mut self, value: f64) -> Result<u32, DspError> {
        self.require_building()?;
        Ok(self.builder.constant(value).0)
    }

    /// Declares a named scalar input node.
    pub fn input(&mut self, name: &str) -> Result<u32, DspError> {
        self.require_building()?;
        Ok(self.builder.input(name).0)
    }

    /// Records a `seconds` node.
    pub fn seconds(&mut self, value: u32) -> Result<u32, DspError> {
        self.require_building()?;
        Ok(self.builder.seconds(NodeId(value))?.0)
    }

    /// Records a `beats` node.
    pub fn beats(&mut self, value: u32) -> Result<u32, DspError> {
        self.require_building()?;
        Ok(self.builder.beats(NodeId(value))?.0)
    }

    /// Records a `ticks` node.
    pub fn ticks(&mut self, value: u32) -> Result<u32, DspError> {
        self.require_building()?;
        Ok(self.builder.ticks(NodeId(value))?.0)
    }

    /// Records a `sine` node.
    pub fn sine(&mut self, freq: u32) -> Result<u32, DspError> {
        self.require_building()?;
        Ok(self.builder.sine(NodeId(freq))?.0)
    }

    /// Records an `adsr` node.
    pub fn adsr(
        &mut self,
        attack: u32,
        decay: u32,
        sustain: u32,
        sustain_duration: u32,
        release: u32,
    ) -> Result<u32, DspError> {
        self.require_building()?;
        Ok(self
            .builder
            .adsr(
                NodeId(attack),
                NodeId(decay),
                NodeId(sustain),
                NodeId(sustain_duration),
                NodeId(release),
            )?
            .0)
    }

    /// Records a `mul` node.
    pub fn mul(&mut self, left: u32, right: u32) -> Result<u32, DspError> {
        self.require_building()?;
        Ok(self.builder.mul(NodeId(left), NodeId(right))?.0)
    }

    /// Finishes the current graph, compiles it, and returns its id.
    ///
    /// The result is triggerable as a one-voice `:oldest` pool.
    pub fn graph(&mut self, output: u32) -> Result<u32, DspError> {
        self.require_building()?;
        let builder =
            std::mem::replace(&mut self.builder, GraphBuilder::new(self.registry.clone()));
        let graph = builder.finish(NodeId(output))?;
        let compiled = compile(&graph)?;
        let id = self.graphs.len() as u32;
        self.graphs.push(GraphRuntime::single(Arc::new(compiled)));
        Ok(id)
    }

    /// Wraps a graph in a fixed-size polyphonic pool.
    pub fn poly(
        &mut self,
        graph_id: u32,
        voices: usize,
        mode: StealingMode,
    ) -> Result<u32, DspError> {
        self.require_building()?;
        let inner = self
            .graphs
            .get(graph_id as usize)
            .ok_or(DspError::UnknownGraph(graph_id))?
            .compiled()
            .clone();
        let id = self.graphs.len() as u32;
        self.graphs.push(GraphRuntime::poly(inner, voices, mode));
        Ok(id)
    }

    /// Validates a `voice` parameter table and builds the command.
    ///
    /// Any graph is triggerable: a bare graph is a one-voice pool. The table
    /// must name every declared input exactly once; unknown keys and missing
    /// keys are errors.
    pub fn voice(
        &self,
        graph_id: u32,
        params: &[(String, f64)],
        tempo_micros: u32,
    ) -> Result<VoiceCommand, DspError> {
        let spec = self
            .graphs
            .get(graph_id as usize)
            .ok_or(DspError::UnknownGraph(graph_id))?;
        let compiled = spec.compiled();
        let mut values = vec![0.0; compiled.inputs.len()];
        let mut provided = vec![false; compiled.inputs.len()];
        for (name, value) in params {
            match compiled.input_slot(name) {
                Some(slot) => {
                    values[slot as usize] = *value;
                    provided[slot as usize] = true;
                }
                None => {
                    return Err(DspError::UnknownInput { name: name.clone() });
                }
            }
        }
        for (index, name) in compiled.inputs.iter().enumerate() {
            if !provided[index] {
                return Err(DspError::MissingInput(name.clone()));
            }
        }
        VoiceCommand::new(self.handle(graph_id), &values, tempo_micros).map_err(|_| {
            DspError::UnknownInput {
                name: "<too many inputs>".to_string(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(dsp: &mut DspContext, value: f64) -> u32 {
        let magnitude = dsp.constant(value).unwrap();
        dsp.seconds(magnitude).unwrap()
    }

    fn build_sine_voice(dsp: &mut DspContext) -> u32 {
        let freq = dsp.input("freq").unwrap();
        let amp = dsp.input("amp").unwrap();
        let osc = dsp.sine(freq).unwrap();
        let attack = seconds(dsp, 0.01);
        let decay = seconds(dsp, 0.08);
        let sustain = dsp.constant(0.7).unwrap();
        let sustain_duration = seconds(dsp, 0.12);
        let release = seconds(dsp, 0.1);
        let env = dsp
            .adsr(attack, decay, sustain, sustain_duration, release)
            .unwrap();
        let shaped = dsp.mul(osc, env).unwrap();
        let out = dsp.mul(amp, shaped).unwrap();
        dsp.graph(out).unwrap()
    }

    #[test]
    fn constructs_and_compiles_a_graph() {
        let mut dsp = DspContext::new();
        dsp.begin_build();
        let id = build_sine_voice(&mut dsp);
        dsp.end_build();
        let spec = dsp.graph_spec(id).unwrap();
        assert_eq!(spec.compiled().input_slot("freq"), Some(0));
        assert_eq!(spec.compiled().input_slot("amp"), Some(1));
        // A bare graph is a one-voice :oldest pool.
        assert_eq!(spec.voices(), 1);
        assert_eq!(spec.mode(), StealingMode::Oldest);
    }

    #[test]
    fn graph_construction_outside_load_is_rejected() {
        let mut dsp = DspContext::new();
        assert_eq!(dsp.constant(1.0), Err(DspError::InvalidContext));
    }

    #[test]
    fn poly_wraps_a_single_voice_graph() {
        let mut dsp = DspContext::new();
        dsp.begin_build();
        let single = build_sine_voice(&mut dsp);
        let poly = dsp.poly(single, 8, StealingMode::Oldest).unwrap();
        dsp.end_build();
        let spec = dsp.graph_spec(poly).unwrap();
        assert!(spec.is_polyphonic());
        assert_eq!(spec.voices(), 8);
        assert_eq!(spec.mode(), StealingMode::Oldest);
    }

    #[test]
    fn voice_validates_the_input_schema() {
        let mut dsp = DspContext::new();
        dsp.begin_build();
        let single = build_sine_voice(&mut dsp);
        let poly = dsp.poly(single, 8, StealingMode::Oldest).unwrap();
        dsp.end_build();
        dsp.set_version(3);

        let params = vec![("freq".to_string(), 440.0), ("amp".to_string(), 0.5)];
        let command = dsp.voice(poly, &params, 500_000).unwrap();
        assert_eq!(command.graph, GraphHandle::new(3, poly));
        assert_eq!(command.tempo_micros, 500_000);
        assert_eq!(command.get(0), Some(440.0));
        assert_eq!(command.get(1), Some(0.5));

        assert_eq!(
            dsp.voice(poly, &[("freq".to_string(), 440.0)], 0),
            Err(DspError::MissingInput("amp".to_string()))
        );
        assert_eq!(
            dsp.voice(
                poly,
                &[
                    ("freq".to_string(), 440.0),
                    ("amp".to_string(), 0.5),
                    ("nope".to_string(), 1.0)
                ],
                0
            ),
            Err(DspError::UnknownInput {
                name: "nope".to_string()
            })
        );
    }

    #[test]
    fn voice_accepts_a_bare_single_voice_graph() {
        let mut dsp = DspContext::new();
        dsp.begin_build();
        let single = build_sine_voice(&mut dsp);
        dsp.end_build();
        let params = vec![("freq".to_string(), 440.0), ("amp".to_string(), 0.5)];
        let command = dsp.voice(single, &params, 0).unwrap();
        assert_eq!(command.graph.id, single);
        assert_eq!(command.get(0), Some(440.0));
        assert_eq!(command.get(1), Some(0.5));
    }
}
