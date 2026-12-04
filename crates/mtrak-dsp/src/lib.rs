//! Hardware-independent DSP graph compiler and audio runtime core.
//!
//! This crate owns the typed DSP intermediate representation and the compiler
//! that lowers a recorded graph into it. Rust exposes only the low-level
//! primitives; the user-facing graph vocabulary and its verification live in
//! the Fennel DSP library (decision D10). Node kinds are registered in a
//! [`Registry`], so the builder, compiler, and interpreter dispatch through
//! traits rather than a central switch. The compiler infers signal types, folds
//! literal scalar expressions, resolves the input schema, and reuses scratch
//! buffers by liveness (decisions D3, D4).

#![forbid(unsafe_code)]

pub mod arena;
pub mod compile;
pub mod graph;
pub mod ir;
pub mod mixer;
pub mod nodes;
pub mod poly;
pub mod registry;
pub mod runtime;
pub mod voice;

pub use arena::Scratch;
pub use compile::compile;
pub use graph::{Graph, GraphBuilder, GraphError, Node, NodeId, NodeType, Payload, SignalType};
pub use ir::{
    CompiledGraph, ExecOp, Instruction, Operand, OutputRef, ParamUnit, ProcessCtx, ScalarExpr,
    ScalarParam,
};
pub use mixer::{Mixer, MASTER_HEADROOM};
pub use nodes::standard_registry;
pub use poly::{Poly, StartOutcome, StealingMode};
pub use registry::{LowerCtx, Lowered, NodeKind, Registry};
pub use runtime::{
    command_queue, Command, CommandReceiver, CommandSender, GraphHandle, GraphRuntime, MidiCommand,
    Runtime, RuntimeError, RuntimeManager, TimedCommand, VoiceCommand,
};
pub use voice::Voice;
