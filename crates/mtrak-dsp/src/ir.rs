//! The typed intermediate representation: scalar parameter programs, executable
//! operations, and a compiled graph.
//!
//! An [`ExecOp`] is the runtime half of a node kind. It renders its output
//! buffer from its resolved operands and persistent state. A compiled graph is
//! a list of [`Instruction`]s in execution order plus the scalar/time parameter
//! programs they read.

use mtrak_core::audio::TimeUnit;

use crate::arena::Scratch;
use crate::graph::SignalType;

/// A scalar parameter program, evaluated once when a voice starts.
#[derive(Clone, Debug, PartialEq)]
pub enum ScalarExpr {
    /// A folded constant.
    Constant(f64),
    /// A named voice input, read from the voice's input slots.
    Input(u16),
    /// The product of two scalar programs.
    Mul(Box<ScalarExpr>, Box<ScalarExpr>),
}

impl ScalarExpr {
    /// Evaluates the program against a voice's resolved input values.
    pub fn eval(&self, inputs: &[f64]) -> f64 {
        match self {
            ScalarExpr::Constant(value) => *value,
            ScalarExpr::Input(slot) => inputs.get(*slot as usize).copied().unwrap_or(0.0),
            ScalarExpr::Mul(left, right) => left.eval(inputs) * right.eval(inputs),
        }
    }

    /// The folded constant value, if the program is constant.
    pub fn constant(&self) -> Option<f64> {
        match self {
            ScalarExpr::Constant(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn fold(self) -> ScalarExpr {
        match self {
            ScalarExpr::Mul(left, right) => {
                let left = left.fold();
                let right = right.fold();
                match (left.constant(), right.constant()) {
                    (Some(a), Some(b)) => ScalarExpr::Constant(a * b),
                    _ => ScalarExpr::Mul(Box::new(left), Box::new(right)),
                }
            }
            other => other,
        }
    }
}

/// The unit of a scalar parameter program.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParamUnit {
    /// A plain scalar (frequency in Hz, amplitude, sustain level, ...).
    Scalar,
    /// A duration in seconds.
    Seconds,
    /// A duration in beats.
    Beats,
    /// A duration in ticks.
    Ticks,
}

impl ParamUnit {
    pub(crate) fn from_time(unit: TimeUnit) -> Self {
        match unit {
            TimeUnit::Seconds => ParamUnit::Seconds,
            TimeUnit::Beats => ParamUnit::Beats,
            TimeUnit::Ticks => ParamUnit::Ticks,
        }
    }

    /// Whether the parameter is a time specification.
    pub fn is_time(self) -> bool {
        !matches!(self, ParamUnit::Scalar)
    }

    /// The time unit, or `None` for a plain scalar.
    pub fn time_unit(self) -> Option<TimeUnit> {
        match self {
            ParamUnit::Scalar => None,
            ParamUnit::Seconds => Some(TimeUnit::Seconds),
            ParamUnit::Beats => Some(TimeUnit::Beats),
            ParamUnit::Ticks => Some(TimeUnit::Ticks),
        }
    }
}

/// One parameter program and its unit.
#[derive(Clone, Debug, PartialEq)]
pub struct ScalarParam {
    /// The program.
    pub expr: ScalarExpr,
    /// The unit the evaluated value is expressed in.
    pub unit: ParamUnit,
}

/// A resolved instruction operand: a scalar/time parameter or an audio buffer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Operand {
    /// A scalar parameter index.
    Param(u16),
    /// A mono channel buffer base index.
    Buffer(u16),
}

/// The read-only context passed to [`ExecOp::process`].
pub struct ProcessCtx<'a> {
    /// The voice's resolved parameter values.
    pub params: &'a [f64],
    /// The voice's scratch arena.
    pub scratch: &'a mut Scratch,
    /// The negotiated sample rate.
    pub sample_rate: f64,
    /// The first frame of the block to render.
    pub offset: usize,
    /// One past the last frame of the block to render.
    pub end: usize,
}

/// The runtime half of a node kind: it renders one output buffer per block.
pub trait ExecOp: Send + Sync {
    /// A short name for diagnostics.
    fn name(&self) -> &'static str;

    /// The output signal type.
    fn output_type(&self) -> SignalType;

    /// The number of persistent-state words this operation needs.
    fn state_words(&self) -> u16 {
        0
    }

    /// The derived fixed voice duration in frames, if this op bounds it.
    ///
    /// The voice completes once the longest such duration has elapsed.
    fn voice_frames(&self, _params: &[f64], _operands: &[Operand]) -> Option<u64> {
        None
    }

    /// Renders `[ctx.offset, ctx.end)` of `out` from `operands` and `state`.
    ///
    /// `state` is exactly [`ExecOp::state_words`] long.
    fn process(&self, ctx: &mut ProcessCtx, out: u16, operands: &[Operand], state: &mut [f64]);
}

/// One compiled instruction: an operation, its output, and its operands.
pub struct Instruction {
    /// Output buffer base.
    pub out: u16,
    /// Persistent-state base word.
    pub state: u16,
    /// The operation.
    pub op: Box<dyn ExecOp>,
    /// The resolved operands, in the node's declared order.
    pub operands: Vec<Operand>,
}

impl Instruction {
    /// The output buffer base.
    pub fn out(&self) -> u16 {
        self.out
    }

    /// The output signal type.
    pub fn output_type(&self) -> SignalType {
        self.op.output_type()
    }

    /// The number of persistent-state words.
    pub fn state_words(&self) -> u16 {
        self.op.state_words()
    }

    /// A short operation name.
    pub fn name(&self) -> &'static str {
        self.op.name()
    }
}

/// The graph's final output buffer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputRef {
    /// The mono channel buffer base.
    pub base: u16,
    /// The output signal type.
    pub ty: SignalType,
}

/// A compiled graph ready for execution.
pub struct CompiledGraph {
    /// Declared input names, indexed by slot.
    pub inputs: Vec<String>,
    /// Scalar and time parameter programs, evaluated once per voice.
    pub params: Vec<ScalarParam>,
    /// Audio instructions in execution order.
    pub instructions: Vec<Instruction>,
    /// The final output buffer.
    pub output: OutputRef,
    /// The number of mono channel scratch buffers the graph needs.
    pub mono_buffers: u16,
    /// The number of per-voice persistent-state words (f64) the graph needs.
    pub state_words: u16,
}

impl CompiledGraph {
    /// The slot index of a named input.
    pub fn input_slot(&self, name: &str) -> Option<u16> {
        self.inputs.iter().position(|n| n == name).map(|i| i as u16)
    }

    /// The number of declared inputs.
    pub fn input_count(&self) -> usize {
        self.inputs.len()
    }
}
