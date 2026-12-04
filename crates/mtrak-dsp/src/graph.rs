//! The graph value recorded by the low-level DSP primitives.
//!
//! A [`GraphBuilder`] records a small, acyclic data-flow graph. Each node names
//! a [`NodeKind`](crate::registry::NodeKind) from a registry, holds its operand
//! nodes and a literal payload, and caches its inferred type. The builder's
//! convenience methods are the low-level primitives; the user-facing graph
//! vocabulary lives in the Fennel DSP library (decision D10).

use std::collections::HashMap;
use std::sync::Arc;

use mtrak_core::audio::TimeUnit;

use crate::registry::{NodeKind, Registry};

/// A graph signal type (decision D3).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SignalType {
    /// A scalar parameter, constant for the lifetime of a voice.
    Scalar,
    /// A mono audio signal.
    Mono,
    /// A stereo audio signal.
    Stereo,
}

impl SignalType {
    /// The number of mono channel buffers a value of this type occupies.
    pub fn channels(self) -> u8 {
        match self {
            SignalType::Scalar => 0,
            SignalType::Mono => 1,
            SignalType::Stereo => 2,
        }
    }

    /// Whether the type is an audio signal.
    pub fn is_audio(self) -> bool {
        self.channels() > 0
    }

    /// A short name for diagnostics.
    pub fn name(self) -> &'static str {
        match self {
            SignalType::Scalar => "scalar",
            SignalType::Mono => "mono",
            SignalType::Stereo => "stereo",
        }
    }
}

/// The type of a recorded node, including the non-audio time category.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NodeType {
    /// A signal of the given type.
    Signal(SignalType),
    /// A time specification in the given unit.
    Time(TimeUnit),
}

impl NodeType {
    /// A short name for diagnostics.
    pub fn name(self) -> &'static str {
        match self {
            NodeType::Signal(SignalType::Scalar) => "scalar",
            NodeType::Signal(SignalType::Mono) => "mono",
            NodeType::Signal(SignalType::Stereo) => "stereo",
            NodeType::Time(TimeUnit::Seconds) => "seconds",
            NodeType::Time(TimeUnit::Beats) => "beats",
            NodeType::Time(TimeUnit::Ticks) => "ticks",
        }
    }

    /// The signal type, if this is a signal.
    pub fn signal(self) -> Option<SignalType> {
        match self {
            NodeType::Signal(signal) => Some(signal),
            NodeType::Time(_) => None,
        }
    }
}

/// A node's literal payload: the data a leaf node carries.
#[derive(Clone, Debug, PartialEq)]
pub enum Payload {
    /// No payload.
    None,
    /// A numeric literal (a `const` node).
    Number(f64),
    /// An input slot (an `input` node).
    Slot(u16),
}

/// A node handle inside one recorded graph.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct NodeId(pub u32);

/// One recorded node.
#[derive(Clone)]
pub struct Node {
    pub(crate) kind: Arc<dyn NodeKind>,
    pub(crate) operands: Vec<NodeId>,
    pub(crate) payload: Payload,
    pub(crate) ty: NodeType,
}

impl Node {
    /// The node kind's name.
    pub fn kind_name(&self) -> &'static str {
        self.kind.name()
    }

    /// The node's inferred type.
    pub fn node_type(&self) -> NodeType {
        self.ty
    }

    /// The node's operand handles.
    pub fn operands(&self) -> &[NodeId] {
        &self.operands
    }

    /// The node's literal payload.
    pub fn payload(&self) -> &Payload {
        &self.payload
    }
}

/// Errors raised while building or compiling a graph.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum GraphError {
    /// A node handle does not belong to this graph.
    #[error("unknown graph node {0:?}")]
    UnknownNode(NodeId),
    /// A node kind received the wrong number of operands.
    #[error("`{kind}` takes {expected} operand(s), got {got}")]
    Arity {
        /// The node kind's name.
        kind: &'static str,
        /// The required arity.
        expected: usize,
        /// The supplied arity.
        got: usize,
    },
    /// A node kind received an operand of the wrong type.
    #[error("`{context}` expects {expected}, got {got}")]
    WrongType {
        /// The constructor or operand being checked.
        context: &'static str,
        /// The required type.
        expected: &'static str,
        /// The type that was supplied.
        got: &'static str,
    },
    /// Multiplication was given an unsupported pair of signal types.
    #[error("cannot multiply {left} by {right} without an implicit conversion")]
    IncompatibleMul {
        /// The left operand's type.
        left: &'static str,
        /// The right operand's type.
        right: &'static str,
    },
    /// The graph output is not an audio signal.
    #[error("graph output must be a mono or stereo signal, got {0}")]
    OutputMustBeAudio(&'static str),
    /// An ADSR duration or sustain level is out of range.
    #[error("invalid ADSR {what}: {value}")]
    InvalidAdsr {
        /// Which ADSR value is invalid.
        what: &'static str,
        /// The offending value.
        value: f64,
    },
    /// The graph has no nodes.
    #[error("graph has no nodes")]
    EmptyGraph,
}

/// A recorded graph value ready to be compiled.
#[derive(Clone)]
pub struct Graph {
    pub(crate) nodes: Vec<Node>,
    pub(crate) inputs: Vec<String>,
    pub(crate) output: NodeId,
}

impl Graph {
    /// The declared input names, in slot order.
    pub fn input_names(&self) -> &[String] {
        &self.inputs
    }

    /// The output signal type.
    pub fn output_type(&self) -> SignalType {
        self.node_type(self.output)
            .signal()
            .unwrap_or(SignalType::Scalar)
    }

    /// The number of recorded nodes.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// A recorded node by handle.
    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.0 as usize)
    }

    /// A recorded node's type by handle.
    pub fn node_type(&self, id: NodeId) -> NodeType {
        self.nodes[id.0 as usize].ty
    }
}

/// Records the low-level DSP primitives into one graph value.
pub struct GraphBuilder {
    registry: Arc<Registry>,
    pub(crate) nodes: Vec<Node>,
    inputs: Vec<String>,
    slots: HashMap<String, u16>,
}

impl GraphBuilder {
    /// Creates a builder over `registry`.
    pub fn new(registry: Arc<Registry>) -> Self {
        GraphBuilder {
            registry,
            nodes: Vec::new(),
            inputs: Vec::new(),
            slots: HashMap::new(),
        }
    }

    /// Creates a builder over the standard node registry.
    pub fn standard() -> Self {
        GraphBuilder::new(Arc::new(crate::nodes::standard_registry()))
    }

    /// The registry this builder draws node kinds from.
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    fn kind(&self, name: &str) -> Arc<dyn NodeKind> {
        self.registry
            .find(name)
            .unwrap_or_else(|| panic!("the registry has no node kind named {name:?}"))
    }

    /// Records a node of `kind` with `operands` and a `payload`.
    ///
    /// The kind's arity and type rules are checked before the node is recorded,
    /// so an invalid graph never partially mutates the builder.
    pub fn node(
        &mut self,
        kind: Arc<dyn NodeKind>,
        operands: &[NodeId],
        payload: Payload,
    ) -> Result<NodeId, GraphError> {
        if operands.len() != kind.arity() {
            return Err(GraphError::Arity {
                kind: kind.name(),
                expected: kind.arity(),
                got: operands.len(),
            });
        }
        let mut operand_types = Vec::with_capacity(operands.len());
        for operand in operands {
            let node = self
                .nodes
                .get(operand.0 as usize)
                .ok_or(GraphError::UnknownNode(*operand))?;
            operand_types.push(node.ty);
        }
        let ty = kind.infer(&operand_types, &payload)?;
        let id = NodeId(self.nodes.len() as u32);
        self.nodes.push(Node {
            kind,
            operands: operands.to_vec(),
            payload,
            ty,
        });
        Ok(id)
    }

    /// Records a node by registry name.
    pub fn node_named(
        &mut self,
        name: &str,
        operands: &[NodeId],
        payload: Payload,
    ) -> Result<NodeId, GraphError> {
        let kind = self.kind(name);
        self.node(kind, operands, payload)
    }

    /// The declared input names, in slot order.
    pub fn input_names(&self) -> &[String] {
        &self.inputs
    }

    /// Records a scalar numeric literal.
    pub fn constant(&mut self, value: f64) -> NodeId {
        self.node_named("const", &[], Payload::Number(value))
            .expect("const has no operands and cannot fail")
    }

    /// Declares (or reuses) a named scalar input and returns its node.
    pub fn input(&mut self, name: &str) -> NodeId {
        let slot = match self.slots.get(name) {
            Some(slot) => *slot,
            None => {
                let slot = self.inputs.len() as u16;
                self.inputs.push(name.to_string());
                self.slots.insert(name.to_string(), slot);
                slot
            }
        };
        self.node_named("input", &[], Payload::Slot(slot))
            .expect("input has no operands and cannot fail")
    }

    /// Records a `seconds` time specification from a scalar magnitude.
    pub fn seconds(&mut self, value: NodeId) -> Result<NodeId, GraphError> {
        self.node_named("seconds", &[value], Payload::None)
    }

    /// Records a `beats` time specification from a scalar magnitude.
    pub fn beats(&mut self, value: NodeId) -> Result<NodeId, GraphError> {
        self.node_named("beats", &[value], Payload::None)
    }

    /// Records a `ticks` time specification from a scalar magnitude.
    pub fn ticks(&mut self, value: NodeId) -> Result<NodeId, GraphError> {
        self.node_named("ticks", &[value], Payload::None)
    }

    /// Records a `sine` oscillator driven by a scalar frequency in Hz.
    pub fn sine(&mut self, freq: NodeId) -> Result<NodeId, GraphError> {
        self.node_named("sine", &[freq], Payload::None)
    }

    /// Records a fixed-duration ADSR envelope.
    pub fn adsr(
        &mut self,
        attack: NodeId,
        decay: NodeId,
        sustain: NodeId,
        sustain_duration: NodeId,
        release: NodeId,
    ) -> Result<NodeId, GraphError> {
        self.node_named(
            "adsr",
            &[attack, decay, sustain, sustain_duration, release],
            Payload::None,
        )
    }

    /// Records a `mul` node with the type rules of decision D3.
    pub fn mul(&mut self, left: NodeId, right: NodeId) -> Result<NodeId, GraphError> {
        self.node_named("mul", &[left, right], Payload::None)
    }

    /// Finishes the graph, declaring `output` as its audio output.
    pub fn finish(self, output: NodeId) -> Result<Graph, GraphError> {
        if self.nodes.is_empty() {
            return Err(GraphError::EmptyGraph);
        }
        let ty = self
            .nodes
            .get(output.0 as usize)
            .ok_or(GraphError::UnknownNode(output))?
            .ty;
        match ty {
            NodeType::Signal(signal) if signal.is_audio() => Ok(Graph {
                nodes: self.nodes,
                inputs: self.inputs,
                output,
            }),
            other => Err(GraphError::OutputMustBeAudio(other.name())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(b: &mut GraphBuilder, value: f64) -> NodeId {
        let scalar = b.constant(value);
        b.seconds(scalar).unwrap()
    }

    fn sine_voice() -> Graph {
        let mut b = GraphBuilder::standard();
        let freq = b.input("freq");
        let amp = b.input("amp");
        let osc = b.sine(freq).unwrap();
        let attack = seconds(&mut b, 0.01);
        let decay = seconds(&mut b, 0.08);
        let sustain = b.constant(0.7);
        let sustain_duration = seconds(&mut b, 0.12);
        let release = seconds(&mut b, 0.1);
        let env = b
            .adsr(attack, decay, sustain, sustain_duration, release)
            .unwrap();
        let shaped = b.mul(osc, env).unwrap();
        let out = b.mul(amp, shaped).unwrap();
        b.finish(out).unwrap()
    }

    #[test]
    fn builds_the_sine_voice_and_tracks_inputs() {
        let graph = sine_voice();
        assert_eq!(
            graph.input_names(),
            &["freq".to_string(), "amp".to_string()]
        );
        assert_eq!(graph.output_type(), SignalType::Mono);
    }

    #[test]
    fn input_slots_are_shared_by_name() {
        let mut b = GraphBuilder::standard();
        let a = b.input("freq");
        let b_node = b.input("freq");
        assert_ne!(a, b_node);
        assert_eq!(b.input_names(), &["freq".to_string()]);
    }

    #[test]
    fn sine_requires_a_scalar_frequency() {
        let mut b = GraphBuilder::standard();
        let freq = b.input("freq");
        let osc = b.sine(freq).unwrap();
        assert_eq!(
            b.sine(osc),
            Err(GraphError::WrongType {
                context: "sine frequency",
                expected: "scalar",
                got: "mono",
            })
        );
    }

    #[test]
    fn adsr_requires_time_specifications() {
        let mut b = GraphBuilder::standard();
        let scalar = b.constant(0.1);
        let sustain = b.constant(0.5);
        let err = b.adsr(scalar, scalar, sustain, scalar, scalar).unwrap_err();
        assert!(matches!(err, GraphError::WrongType { .. }));
    }

    #[test]
    fn mul_rejects_mono_times_stereo() {
        let mut b = GraphBuilder::standard();
        let freq = b.constant(440.0);
        let mono = b.sine(freq).unwrap();
        // Force a stereo node; the vocabulary has no stereo source yet.
        let kind = b.kind("const");
        let stereo = NodeId(b.nodes.len() as u32);
        b.nodes.push(Node {
            kind,
            operands: vec![],
            payload: Payload::None,
            ty: NodeType::Signal(SignalType::Stereo),
        });
        assert_eq!(
            b.mul(mono, stereo),
            Err(GraphError::IncompatibleMul {
                left: "mono",
                right: "stereo",
            })
        );
    }

    #[test]
    fn mul_of_two_scalars_stays_scalar() {
        let mut b = GraphBuilder::standard();
        let a = b.constant(2.0);
        let c = b.constant(3.0);
        let product = b.mul(a, c).unwrap();
        assert_eq!(
            b.nodes[product.0 as usize].ty,
            NodeType::Signal(SignalType::Scalar)
        );
    }

    #[test]
    fn arity_is_checked() {
        let mut b = GraphBuilder::standard();
        let a = b.constant(1.0);
        let err = b.node_named("mul", &[a], Payload::None).unwrap_err();
        assert_eq!(
            err,
            GraphError::Arity {
                kind: "mul",
                expected: 2,
                got: 1,
            }
        );
    }

    #[test]
    fn output_must_be_audio() {
        let mut b = GraphBuilder::standard();
        let scalar = b.constant(1.0);
        assert!(matches!(
            b.finish(scalar),
            Err(GraphError::OutputMustBeAudio("scalar"))
        ));
    }
}
