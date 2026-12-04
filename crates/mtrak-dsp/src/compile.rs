//! Lowering a recorded graph into a compiled graph.
//!
//! The compiler walks the graph in topological order, asks each node kind to
//! lower itself (through the registry), folds literal scalar programs,
//! materializes a parameter only for scalar/time values an audio instruction
//! actually consumes, and reuses scratch buffers by liveness (decision D4).
//! Every instruction fully overwrites its output buffer, so a reused buffer
//! never needs clearing.

use std::collections::HashMap;

use crate::graph::{Graph, GraphError, NodeId, NodeType};
use crate::ir::{
    CompiledGraph, ExecOp, Instruction, Operand, OutputRef, ParamUnit, ScalarExpr, ScalarParam,
};
use crate::registry::{LowerCtx, Lowered};

/// A lowered node, indexed by its handle.
#[derive(Clone)]
enum Resolved {
    /// A scalar/time program, inlined until an audio instruction consumes it.
    Scalar(ScalarExpr),
    /// An audio node, indexed by its position in the pending list.
    Node(usize),
}

/// An operand reference before buffer assignment.
#[derive(Clone, Copy)]
enum OperandRef {
    Param(u16),
    Node(usize),
}

/// An audio instruction before buffer assignment.
struct PendingOp {
    op: Box<dyn ExecOp>,
    operands: Vec<OperandRef>,
    state: u16,
}

struct Compiler<'a> {
    graph: &'a Graph,
    resolved: Vec<Option<Resolved>>,
    param_of: HashMap<NodeId, u16>,
    params: Vec<ScalarParam>,
    pending: Vec<PendingOp>,
    state_words: u16,
}

impl Compiler<'_> {
    fn lower_node(&mut self, id: NodeId) -> Result<Resolved, GraphError> {
        if let Some(resolved) = &self.resolved[id.0 as usize] {
            return Ok(resolved.clone());
        }
        let (operand_ids, payload, output, kind) = {
            let node = self.graph.node(id).ok_or(GraphError::UnknownNode(id))?;
            (
                node.operands.clone(),
                node.payload.clone(),
                node.ty,
                node.kind.clone(),
            )
        };
        for operand in &operand_ids {
            self.lower_node(*operand)?;
        }

        let operand_exprs: Vec<Option<ScalarExpr>> = operand_ids
            .iter()
            .map(|operand| match &self.resolved[operand.0 as usize] {
                Some(Resolved::Scalar(expr)) => Some(expr.clone()),
                _ => None,
            })
            .collect();

        let lowered = kind.lower(&LowerCtx {
            payload: &payload,
            operands: &operand_exprs,
            output,
        })?;

        let resolved = match lowered {
            Lowered::Scalar(expr) => Resolved::Scalar(expr.fold()),
            Lowered::Audio(op) => {
                let operands = operand_ids
                    .iter()
                    .map(|operand| self.resolve_operand(*operand))
                    .collect();
                let state = self.state_words;
                self.state_words += op.state_words();
                let index = self.pending.len();
                self.pending.push(PendingOp {
                    op,
                    operands,
                    state,
                });
                Resolved::Node(index)
            }
        };
        self.resolved[id.0 as usize] = Some(resolved.clone());
        Ok(resolved)
    }

    fn resolve_operand(&mut self, id: NodeId) -> OperandRef {
        match &self.resolved[id.0 as usize] {
            Some(Resolved::Scalar(_)) => OperandRef::Param(self.param_for(id)),
            Some(Resolved::Node(index)) => OperandRef::Node(*index),
            None => unreachable!("operand was lowered above"),
        }
    }

    fn param_for(&mut self, id: NodeId) -> u16 {
        if let Some(index) = self.param_of.get(&id) {
            return *index;
        }
        let expr = match &self.resolved[id.0 as usize] {
            Some(Resolved::Scalar(expr)) => expr.clone(),
            _ => unreachable!("param_for requires a scalar or time node"),
        };
        let unit = match self.graph.node_type(id) {
            NodeType::Time(unit) => ParamUnit::from_time(unit),
            NodeType::Signal(_) => ParamUnit::Scalar,
        };
        let index = self.params.len() as u16;
        self.params.push(ScalarParam { expr, unit });
        self.param_of.insert(id, index);
        index
    }
}

/// Reuses or allocates `channels` contiguous mono buffers.
fn allocate(free: &mut Vec<u16>, next: &mut u16, channels: u8) -> u16 {
    if channels == 1 {
        if let Some(base) = free.pop() {
            return base;
        }
        let base = *next;
        *next += 1;
        return base;
    }
    free.sort_unstable();
    for i in 0..free.len().saturating_sub(1) {
        if free[i + 1] == free[i] + 1 {
            let base = free[i];
            free.drain(i..=i + 1);
            return base;
        }
    }
    let base = *next;
    *next += u16::from(channels);
    base
}

/// Lowers a recorded graph into a compiled graph.
pub fn compile(graph: &Graph) -> Result<CompiledGraph, GraphError> {
    let mut compiler = Compiler {
        graph,
        resolved: vec![None; graph.nodes.len()],
        param_of: HashMap::new(),
        params: Vec::new(),
        pending: Vec::new(),
        state_words: 0,
    };
    let output_resolved = compiler.lower_node(graph.output)?;
    let output_index = match output_resolved {
        Resolved::Node(index) => index,
        Resolved::Scalar(_) => return Err(GraphError::OutputMustBeAudio("scalar")),
    };

    // Liveness: the last instruction that reads each node's buffer.
    let count = compiler.pending.len();
    let mut last_use = vec![0usize; count];
    for (index, op) in compiler.pending.iter().enumerate() {
        for operand in &op.operands {
            if let OperandRef::Node(node) = operand {
                last_use[*node] = last_use[*node].max(index);
            }
        }
    }
    last_use[output_index] = count;

    // Buffer assignment with liveness-based reuse.
    let mut base_of = vec![0u16; count];
    let mut free: Vec<u16> = Vec::new();
    let mut next: u16 = 0;
    let mut live: Vec<(usize, u16, u8)> = Vec::new();
    for index in 0..count {
        let mut still = Vec::with_capacity(live.len());
        for (last, base, channels) in live.drain(..) {
            if last < index {
                for offset in 0..channels {
                    free.push(base + u16::from(offset));
                }
            } else {
                still.push((last, base, channels));
            }
        }
        live = still;
        let channels = compiler.pending[index].op.output_type().channels();
        let base = allocate(&mut free, &mut next, channels);
        base_of[index] = base;
        live.push((last_use[index], base, channels));
    }

    let Compiler {
        params,
        pending,
        state_words,
        ..
    } = compiler;
    let instructions = pending
        .into_iter()
        .enumerate()
        .map(|(index, op)| Instruction {
            out: base_of[index],
            state: op.state,
            op: op.op,
            operands: op
                .operands
                .iter()
                .map(|operand| match operand {
                    OperandRef::Param(index) => Operand::Param(*index),
                    OperandRef::Node(node) => Operand::Buffer(base_of[*node]),
                })
                .collect(),
        })
        .collect();

    Ok(CompiledGraph {
        inputs: graph.input_names().to_vec(),
        params,
        instructions,
        output: OutputRef {
            base: base_of[output_index],
            ty: graph.output_type(),
        },
        mono_buffers: next,
        state_words,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::graph::{Graph, GraphBuilder, Payload, SignalType};
    use crate::ir::{ExecOp, ProcessCtx};
    use crate::registry::NodeKind;

    fn seconds(b: &mut GraphBuilder, value: f64) -> NodeId {
        let scalar = b.constant(value);
        b.seconds(scalar).unwrap()
    }

    fn sine_graph() -> Graph {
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

    fn instruction_names(graph: &CompiledGraph) -> Vec<&'static str> {
        graph
            .instructions
            .iter()
            .map(|instruction| instruction.name())
            .collect()
    }

    #[test]
    fn compiles_the_sine_voice() {
        let compiled = compile(&sine_graph()).unwrap();
        assert_eq!(compiled.inputs, vec!["freq", "amp"]);
        assert_eq!(compiled.input_slot("freq"), Some(0));
        assert_eq!(compiled.input_slot("amp"), Some(1));
        assert_eq!(compiled.output.ty, SignalType::Mono);
        // One sine (1 state word) and one ADSR (3 state words).
        assert_eq!(compiled.state_words, 4);
        assert_eq!(
            instruction_names(&compiled),
            vec!["sine", "adsr", "mul", "mul"]
        );
    }

    #[test]
    fn folds_literal_scalar_expressions() {
        let mut b = GraphBuilder::standard();
        let a = b.constant(220.0);
        let c = b.constant(2.0);
        let freq = b.mul(a, c).unwrap();
        let out = b.sine(freq).unwrap();
        let compiled = compile(&b.finish(out).unwrap()).unwrap();
        // Only the value the oscillator consumes becomes a parameter.
        assert_eq!(compiled.params.len(), 1);
        assert_eq!(compiled.params[0].expr, ScalarExpr::Constant(440.0));
    }

    #[test]
    fn keeps_input_dependent_scalar_programs() {
        let mut b = GraphBuilder::standard();
        let input = b.input("freq");
        let two = b.constant(2.0);
        let freq = b.mul(input, two).unwrap();
        let out = b.sine(freq).unwrap();
        let compiled = compile(&b.finish(out).unwrap()).unwrap();
        assert_eq!(
            compiled.params[0].expr,
            ScalarExpr::Mul(
                Box::new(ScalarExpr::Input(0)),
                Box::new(ScalarExpr::Constant(2.0))
            )
        );
        assert_eq!(compiled.params[0].expr.eval(&[3.0]), 6.0);
    }

    #[test]
    fn reuses_a_buffer_after_its_last_use() {
        let mut b = GraphBuilder::standard();
        let first_freq = b.constant(100.0);
        let first = b.sine(first_freq).unwrap();
        let gain = b.constant(0.5);
        let shaped = b.mul(first, gain).unwrap();
        let second_freq = b.constant(200.0);
        let second = b.sine(second_freq).unwrap();
        let out = b.mul(shaped, second).unwrap();
        let compiled = compile(&b.finish(out).unwrap()).unwrap();
        // `first` dies before `second` is created, so the two sines share a
        // buffer. The output still needs its own buffer because both operands
        // of the final multiply are live at once.
        let first_out = compiled.instructions[0].out();
        let second_out = compiled.instructions[2].out();
        assert_eq!(first_out, second_out);
        assert_eq!(compiled.mono_buffers, 3);
    }

    #[test]
    fn rejects_invalid_constant_adsr_values() {
        let mut b = GraphBuilder::standard();
        let attack = seconds(&mut b, -1.0);
        let decay = seconds(&mut b, 0.1);
        let sustain = b.constant(0.5);
        let sustain_duration = seconds(&mut b, 0.1);
        let release = seconds(&mut b, 0.1);
        let out = b
            .adsr(attack, decay, sustain, sustain_duration, release)
            .unwrap();
        assert_eq!(
            compile(&b.finish(out).unwrap()).err(),
            Some(GraphError::InvalidAdsr {
                what: "attack",
                value: -1.0,
            })
        );

        let mut b = GraphBuilder::standard();
        let attack = seconds(&mut b, 0.1);
        let decay = seconds(&mut b, 0.1);
        let sustain = b.constant(1.5);
        let sustain_duration = seconds(&mut b, 0.1);
        let release = seconds(&mut b, 0.1);
        let out = b
            .adsr(attack, decay, sustain, sustain_duration, release)
            .unwrap();
        assert_eq!(
            compile(&b.finish(out).unwrap()).err(),
            Some(GraphError::InvalidAdsr {
                what: "sustain level",
                value: 1.5,
            })
        );
    }

    struct StereoConstKind;
    impl NodeKind for StereoConstKind {
        fn name(&self) -> &'static str {
            "stereo-const"
        }
        fn arity(&self) -> usize {
            0
        }
        fn infer(&self, _: &[NodeType], _: &Payload) -> Result<NodeType, GraphError> {
            Ok(NodeType::Signal(SignalType::Stereo))
        }
        fn lower(&self, _: &LowerCtx) -> Result<Lowered, GraphError> {
            Ok(Lowered::Audio(Box::new(StereoConstOp)))
        }
    }

    struct StereoConstOp;
    impl ExecOp for StereoConstOp {
        fn name(&self) -> &'static str {
            "stereo-const"
        }
        fn output_type(&self) -> SignalType {
            SignalType::Stereo
        }
        fn process(&self, ctx: &mut ProcessCtx, out: u16, _: &[Operand], _: &mut [f64]) {
            let (offset, end) = (ctx.offset, ctx.end);
            ctx.scratch.buffer_mut(out)[offset..end].fill(0.0);
            ctx.scratch.buffer_mut(out + 1)[offset..end].fill(0.0);
        }
    }

    #[test]
    fn compiles_a_registered_stereo_node() {
        let mut registry = crate::nodes::standard_registry();
        registry.register(Arc::new(StereoConstKind));
        let mut b = GraphBuilder::new(Arc::new(registry));
        let id = b.node_named("stereo-const", &[], Payload::None).unwrap();
        let compiled = compile(&b.finish(id).unwrap()).unwrap();
        assert_eq!(compiled.output.ty, SignalType::Stereo);
        assert_eq!(instruction_names(&compiled), vec!["stereo-const"]);
        assert!(compiled.mono_buffers >= 2);
    }

    #[test]
    fn does_not_free_the_output_buffer() {
        let compiled = compile(&sine_graph()).unwrap();
        let output = compiled.output.base;
        let used: Vec<u16> = compiled
            .instructions
            .iter()
            .flat_map(|instruction| instruction.operands.iter())
            .filter_map(|operand| match operand {
                Operand::Buffer(base) => Some(*base),
                Operand::Param(_) => None,
            })
            .collect();
        assert!(used.contains(&output));
    }
}
