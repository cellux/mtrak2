//! The built-in DSP node kinds and their executable operations.
//!
//! Each node kind implements [`NodeKind`] (type rules and lowering) and, when it
//! produces audio, a paired [`ExecOp`]. `standard_registry` registers the whole
//! initial vocabulary. A new node is added by implementing the two traits and
//! registering it here; nothing else in the crate needs to change.

use std::sync::Arc;

use mtrak_core::audio::TimeUnit;

use crate::graph::{GraphError, NodeType, Payload, SignalType};
use crate::ir::{ExecOp, Operand, ProcessCtx, ScalarExpr};
use crate::registry::{LowerCtx, Lowered, NodeKind, Registry};

/// Registers the initial DSP vocabulary.
pub fn standard_registry() -> Registry {
    let mut registry = Registry::new();
    registry.register(Arc::new(ConstKind));
    registry.register(Arc::new(InputKind));
    registry.register(Arc::new(TimeKind {
        unit: TimeUnit::Seconds,
    }));
    registry.register(Arc::new(TimeKind {
        unit: TimeUnit::Beats,
    }));
    registry.register(Arc::new(TimeKind {
        unit: TimeUnit::Ticks,
    }));
    registry.register(Arc::new(SineKind));
    registry.register(Arc::new(AdsrKind));
    registry.register(Arc::new(MulKind));
    registry
}

/// `(const value)` — a scalar numeric literal.
struct ConstKind;

impl NodeKind for ConstKind {
    fn name(&self) -> &'static str {
        "const"
    }
    fn arity(&self) -> usize {
        0
    }
    fn infer(&self, operands: &[NodeType], payload: &Payload) -> Result<NodeType, GraphError> {
        expect_arity("const", operands, 0)?;
        match payload {
            Payload::Number(_) => Ok(NodeType::Signal(SignalType::Scalar)),
            _ => Err(GraphError::WrongType {
                context: "const",
                expected: "a number",
                got: "other",
            }),
        }
    }
    fn lower(&self, ctx: &LowerCtx) -> Result<Lowered, GraphError> {
        match ctx.payload {
            Payload::Number(value) => Ok(Lowered::Scalar(ScalarExpr::Constant(*value))),
            _ => Err(GraphError::WrongType {
                context: "const",
                expected: "a number",
                got: "other",
            }),
        }
    }
}

/// `(input name)` — a named scalar input.
struct InputKind;

impl NodeKind for InputKind {
    fn name(&self) -> &'static str {
        "input"
    }
    fn arity(&self) -> usize {
        0
    }
    fn infer(&self, operands: &[NodeType], payload: &Payload) -> Result<NodeType, GraphError> {
        expect_arity("input", operands, 0)?;
        match payload {
            Payload::Slot(_) => Ok(NodeType::Signal(SignalType::Scalar)),
            _ => Err(GraphError::WrongType {
                context: "input",
                expected: "a slot",
                got: "other",
            }),
        }
    }
    fn lower(&self, ctx: &LowerCtx) -> Result<Lowered, GraphError> {
        match ctx.payload {
            Payload::Slot(slot) => Ok(Lowered::Scalar(ScalarExpr::Input(*slot))),
            _ => Err(GraphError::WrongType {
                context: "input",
                expected: "a slot",
                got: "other",
            }),
        }
    }
}

/// `(seconds value)` / `(beats value)` / `(ticks value)` — a time specification.
struct TimeKind {
    unit: TimeUnit,
}

impl NodeKind for TimeKind {
    fn name(&self) -> &'static str {
        match self.unit {
            TimeUnit::Seconds => "seconds",
            TimeUnit::Beats => "beats",
            TimeUnit::Ticks => "ticks",
        }
    }
    fn arity(&self) -> usize {
        1
    }
    fn infer(&self, operands: &[NodeType], _: &Payload) -> Result<NodeType, GraphError> {
        expect_arity(self.name(), operands, 1)?;
        expect_signal(operands[0], SignalType::Scalar, "time specification")?;
        Ok(NodeType::Time(self.unit))
    }
    fn lower(&self, ctx: &LowerCtx) -> Result<Lowered, GraphError> {
        let expr = ctx.operands.first().and_then(|operand| operand.clone());
        match expr {
            Some(expr) => Ok(Lowered::Scalar(expr)),
            None => Err(GraphError::WrongType {
                context: "time specification",
                expected: "scalar",
                got: "other",
            }),
        }
    }
}

/// `(sine freq)` — a mono oscillator.
struct SineKind;

impl NodeKind for SineKind {
    fn name(&self) -> &'static str {
        "sine"
    }
    fn arity(&self) -> usize {
        1
    }
    fn infer(&self, operands: &[NodeType], _: &Payload) -> Result<NodeType, GraphError> {
        expect_arity("sine", operands, 1)?;
        expect_signal(operands[0], SignalType::Scalar, "sine frequency")?;
        Ok(NodeType::Signal(SignalType::Mono))
    }
    fn lower(&self, _: &LowerCtx) -> Result<Lowered, GraphError> {
        Ok(Lowered::Audio(Box::new(SineOp)))
    }
}

/// `(adsr attack decay sustain sustain-duration release)` — a mono envelope.
struct AdsrKind;

impl NodeKind for AdsrKind {
    fn name(&self) -> &'static str {
        "adsr"
    }
    fn arity(&self) -> usize {
        5
    }
    fn infer(&self, operands: &[NodeType], _: &Payload) -> Result<NodeType, GraphError> {
        expect_arity("adsr", operands, 5)?;
        for (index, what) in [
            (0, "attack"),
            (1, "decay"),
            (3, "sustain duration"),
            (4, "release"),
        ] {
            if !matches!(operands[index], NodeType::Time(_)) {
                return Err(GraphError::WrongType {
                    context: what,
                    expected: "a time specification",
                    got: operands[index].name(),
                });
            }
        }
        expect_signal(operands[2], SignalType::Scalar, "sustain level")?;
        Ok(NodeType::Signal(SignalType::Mono))
    }
    fn lower(&self, ctx: &LowerCtx) -> Result<Lowered, GraphError> {
        let constant = |index: usize| -> Option<f64> {
            ctx.operands
                .get(index)
                .and_then(|operand| operand.as_ref())
                .and_then(|expr| expr.constant())
        };
        for (index, what) in [
            (0, "attack"),
            (1, "decay"),
            (3, "sustain duration"),
            (4, "release"),
        ] {
            if let Some(value) = constant(index) {
                if !value.is_finite() || value < 0.0 {
                    return Err(GraphError::InvalidAdsr { what, value });
                }
            }
        }
        if let Some(value) = constant(2) {
            if !(0.0..=1.0).contains(&value) {
                return Err(GraphError::InvalidAdsr {
                    what: "sustain level",
                    value,
                });
            }
        }
        Ok(Lowered::Audio(Box::new(AdsrOp)))
    }
}

/// `(mul left right)` — scalar/audio or matching-audio multiplication.
struct MulKind;

impl NodeKind for MulKind {
    fn name(&self) -> &'static str {
        "mul"
    }
    fn arity(&self) -> usize {
        2
    }
    fn infer(&self, operands: &[NodeType], _: &Payload) -> Result<NodeType, GraphError> {
        expect_arity("mul", operands, 2)?;
        let left = operands[0].signal().ok_or(GraphError::WrongType {
            context: "mul",
            expected: "a scalar or audio signal",
            got: operands[0].name(),
        })?;
        let right = operands[1].signal().ok_or(GraphError::WrongType {
            context: "mul",
            expected: "a scalar or audio signal",
            got: operands[1].name(),
        })?;
        let ty = match (left, right) {
            (SignalType::Scalar, SignalType::Scalar) => SignalType::Scalar,
            (SignalType::Scalar, SignalType::Mono) | (SignalType::Mono, SignalType::Scalar) => {
                SignalType::Mono
            }
            (SignalType::Scalar, SignalType::Stereo) | (SignalType::Stereo, SignalType::Scalar) => {
                SignalType::Stereo
            }
            (SignalType::Mono, SignalType::Mono) => SignalType::Mono,
            (SignalType::Stereo, SignalType::Stereo) => SignalType::Stereo,
            (l, r) => {
                return Err(GraphError::IncompatibleMul {
                    left: l.name(),
                    right: r.name(),
                })
            }
        };
        Ok(NodeType::Signal(ty))
    }
    fn lower(&self, ctx: &LowerCtx) -> Result<Lowered, GraphError> {
        match (&ctx.operands[0], &ctx.operands[1]) {
            (Some(left), Some(right)) => Ok(Lowered::Scalar(ScalarExpr::Mul(
                Box::new(left.clone()),
                Box::new(right.clone()),
            ))),
            _ => {
                let ty = ctx.output.signal().unwrap_or(SignalType::Mono);
                Ok(Lowered::Audio(Box::new(MulOp { ty })))
            }
        }
    }
}

fn expect_arity(
    kind: &'static str,
    operands: &[NodeType],
    expected: usize,
) -> Result<(), GraphError> {
    if operands.len() != expected {
        return Err(GraphError::Arity {
            kind,
            expected,
            got: operands.len(),
        });
    }
    Ok(())
}

fn expect_signal(
    ty: NodeType,
    expected: SignalType,
    context: &'static str,
) -> Result<SignalType, GraphError> {
    match ty.signal() {
        Some(signal) if signal == expected => Ok(signal),
        Some(signal) => Err(GraphError::WrongType {
            context,
            expected: expected.name(),
            got: signal.name(),
        }),
        None => Err(GraphError::WrongType {
            context,
            expected: expected.name(),
            got: ty.name(),
        }),
    }
}

/// Reads operand `index` as a scalar parameter.
fn param(params: &[f64], operands: &[Operand], index: usize) -> f64 {
    match operands.get(index) {
        Some(Operand::Param(param)) => params[*param as usize],
        _ => 0.0,
    }
}

struct SineOp;

impl ExecOp for SineOp {
    fn name(&self) -> &'static str {
        "sine"
    }
    fn output_type(&self) -> SignalType {
        SignalType::Mono
    }
    fn state_words(&self) -> u16 {
        1
    }
    fn process(&self, ctx: &mut ProcessCtx, out: u16, operands: &[Operand], state: &mut [f64]) {
        let frequency = param(ctx.params, operands, 0);
        let (offset, end, sample_rate) = (ctx.offset, ctx.end, ctx.sample_rate);
        let buffer = ctx.scratch.buffer_mut(out);
        render_sine(
            &mut buffer[offset..end],
            frequency,
            sample_rate,
            &mut state[0],
        );
    }
}

struct AdsrOp;

impl ExecOp for AdsrOp {
    fn name(&self) -> &'static str {
        "adsr"
    }
    fn output_type(&self) -> SignalType {
        SignalType::Mono
    }
    fn state_words(&self) -> u16 {
        3
    }
    fn voice_frames(&self, params: &[f64], operands: &[Operand]) -> Option<u64> {
        let total = param(params, operands, 0)
            + param(params, operands, 1)
            + param(params, operands, 3)
            + param(params, operands, 4);
        Some(total.max(0.0) as u64)
    }
    fn process(&self, ctx: &mut ProcessCtx, out: u16, operands: &[Operand], state: &mut [f64]) {
        let attack = param(ctx.params, operands, 0);
        let decay = param(ctx.params, operands, 1);
        let sustain = param(ctx.params, operands, 2);
        let sustain_duration = param(ctx.params, operands, 3);
        let release = param(ctx.params, operands, 4);
        let start = state[0];
        let (offset, end) = (ctx.offset, ctx.end);
        let buffer = ctx.scratch.buffer_mut(out);
        render_adsr(
            &mut buffer[offset..end],
            start,
            attack,
            decay,
            sustain,
            sustain_duration,
            release,
        );
        let finished = start + (end - offset) as f64;
        state[0] = finished;
        state[1] = adsr_level(finished, attack, decay, sustain, sustain_duration, release);
        state[2] = adsr_stage(finished, attack, decay, sustain_duration, release);
    }
}

struct MulOp {
    ty: SignalType,
}

impl ExecOp for MulOp {
    fn name(&self) -> &'static str {
        "mul"
    }
    fn output_type(&self) -> SignalType {
        self.ty
    }
    fn process(&self, ctx: &mut ProcessCtx, out: u16, operands: &[Operand], _state: &mut [f64]) {
        let (offset, end) = (ctx.offset, ctx.end);
        let channels = u16::from(self.ty.channels());
        match (operands[0], operands[1]) {
            (Operand::Param(param), Operand::Buffer(buffer))
            | (Operand::Buffer(buffer), Operand::Param(param)) => {
                let scalar = ctx.params[param as usize] as f32;
                for channel in 0..channels {
                    let (source, destination) =
                        ctx.scratch.read_write(buffer + channel, out + channel);
                    for index in offset..end {
                        destination[index] = source[index] * scalar;
                    }
                }
            }
            (Operand::Buffer(a), Operand::Buffer(b)) => {
                for channel in 0..channels {
                    ctx.scratch.copy(a + channel, out + channel);
                }
                for channel in 0..channels {
                    let (source, destination) = ctx.scratch.read_write(b + channel, out + channel);
                    for index in offset..end {
                        destination[index] *= source[index];
                    }
                }
            }
            (Operand::Param(_), Operand::Param(_)) => {}
        }
    }
}

fn render_sine(buffer: &mut [f32], frequency: f64, sample_rate: f64, phase: &mut f64) {
    let increment = if sample_rate > 0.0 {
        frequency / sample_rate
    } else {
        0.0
    };
    for sample in buffer.iter_mut() {
        *sample = (std::f64::consts::TAU * *phase).sin() as f32;
        *phase = (*phase + increment).rem_euclid(1.0);
    }
}

fn render_adsr(
    buffer: &mut [f32],
    start: f64,
    attack: f64,
    decay: f64,
    sustain: f64,
    sustain_duration: f64,
    release: f64,
) {
    for (index, sample) in buffer.iter_mut().enumerate() {
        let t = start + index as f64;
        *sample = adsr_level(t, attack, decay, sustain, sustain_duration, release) as f32;
    }
}

/// The envelope level at `t` frames after activation.
pub(crate) fn adsr_level(
    t: f64,
    attack: f64,
    decay: f64,
    sustain: f64,
    sustain_duration: f64,
    release: f64,
) -> f64 {
    if t < 0.0 {
        return 0.0;
    }
    if attack > 0.0 && t < attack {
        return t / attack;
    }
    let decay_start = attack;
    if decay > 0.0 && t < decay_start + decay {
        return 1.0 - (1.0 - sustain) * (t - decay_start) / decay;
    }
    let sustain_start = decay_start + decay;
    if t < sustain_start + sustain_duration {
        return sustain;
    }
    let release_start = sustain_start + sustain_duration;
    if release > 0.0 && t < release_start + release {
        return sustain * (1.0 - (t - release_start) / release);
    }
    0.0
}

/// The envelope stage at `t`: 0 attack, 1 decay, 2 sustain, 3 release, 4 done.
fn adsr_stage(t: f64, attack: f64, decay: f64, sustain_duration: f64, release: f64) -> f64 {
    if t < attack {
        0.0
    } else if t < attack + decay {
        1.0
    } else if t < attack + decay + sustain_duration {
        2.0
    } else if t < attack + decay + sustain_duration + release {
        3.0
    } else {
        4.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_registry_has_every_kind() {
        assert_eq!(standard_registry().len(), 8);
    }

    #[test]
    fn adsr_level_matches_the_stage_boundaries() {
        // An instant attack peaks immediately and starts decaying.
        assert_eq!(adsr_level(0.0, 0.0, 1.0, 0.5, 0.0, 0.0), 1.0);
        // Half-way through a 10-frame attack.
        assert_eq!(adsr_level(5.0, 10.0, 0.0, 0.5, 0.0, 0.0), 0.5);
        // Past the release.
        assert_eq!(adsr_level(100.0, 1.0, 1.0, 0.5, 1.0, 1.0), 0.0);
    }
}
