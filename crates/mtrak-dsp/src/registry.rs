//! The node-kind registry and the extension traits.
//!
//! A DSP node is a [`NodeKind`]: it declares its arity, infers its result type,
//! and lowers itself to either a scalar program or an [`ExecOp`]. Node kinds are
//! registered in a [`Registry`] by name, so the builder, the compiler, and the
//! interpreter all dispatch through the registry instead of a central switch.
//! Adding a node means implementing the trait and registering it.

use std::collections::HashMap;
use std::sync::Arc;

use crate::graph::{GraphError, NodeType, Payload};
use crate::ir::{ExecOp, ScalarExpr};

/// A registered DSP node kind.
pub trait NodeKind: Send + Sync {
    /// The node's name, as used by the graph language.
    fn name(&self) -> &'static str;

    /// The number of operand nodes.
    fn arity(&self) -> usize;

    /// Infers the result type from the operand types and the node's payload.
    fn infer(&self, operands: &[NodeType], payload: &Payload) -> Result<NodeType, GraphError>;

    /// Lowers the node to a scalar program or an executable operation.
    fn lower(&self, ctx: &LowerCtx) -> Result<Lowered, GraphError>;
}

/// The context handed to [`NodeKind::lower`].
pub struct LowerCtx<'a> {
    /// The node's literal payload.
    pub payload: &'a Payload,
    /// Each operand's scalar program, when the operand is scalar or time.
    pub operands: &'a [Option<ScalarExpr>],
    /// The node's inferred result type.
    pub output: NodeType,
}

/// A lowered node: a scalar program or an executable operation.
pub enum Lowered {
    /// A scalar/time program.
    Scalar(ScalarExpr),
    /// An executable audio operation.
    Audio(Box<dyn ExecOp>),
}

/// A name-indexed collection of node kinds.
#[derive(Default)]
pub struct Registry {
    kinds: Vec<Arc<dyn NodeKind>>,
    by_name: HashMap<String, usize>,
}

impl Registry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Registry::default()
    }

    /// Registers `kind`, returning its id. The id is stable for the registry's
    /// lifetime.
    pub fn register(&mut self, kind: Arc<dyn NodeKind>) -> usize {
        let id = self.kinds.len();
        self.by_name.insert(kind.name().to_string(), id);
        self.kinds.push(kind);
        id
    }

    /// Looks a kind up by name.
    pub fn find(&self, name: &str) -> Option<Arc<dyn NodeKind>> {
        self.by_name.get(name).map(|id| self.kinds[*id].clone())
    }

    /// The number of registered kinds.
    pub fn len(&self) -> usize {
        self.kinds.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodes;

    #[test]
    fn standard_registry_exposes_the_vocabulary() {
        let registry = nodes::standard_registry();
        for name in [
            "const", "input", "seconds", "beats", "ticks", "sine", "adsr", "mul",
        ] {
            assert!(registry.find(name).is_some(), "missing {name}");
        }
        assert!(registry.find("nope").is_none());
    }

    #[test]
    fn registering_a_custom_kind_is_visible() {
        struct Echo;
        impl NodeKind for Echo {
            fn name(&self) -> &'static str {
                "echo"
            }
            fn arity(&self) -> usize {
                1
            }
            fn infer(&self, operands: &[NodeType], _: &Payload) -> Result<NodeType, GraphError> {
                Ok(operands[0])
            }
            fn lower(&self, ctx: &LowerCtx) -> Result<Lowered, GraphError> {
                Ok(Lowered::Scalar(
                    ctx.operands[0].clone().unwrap_or(ScalarExpr::Constant(0.0)),
                ))
            }
        }
        let mut registry = nodes::standard_registry();
        registry.register(Arc::new(Echo));
        assert!(registry.find("echo").is_some());
        assert_eq!(registry.len(), 9);
    }
}
