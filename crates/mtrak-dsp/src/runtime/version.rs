//! Runtime versions, pool descriptors, and atomic publication.
//!
//! A [`Runtime`] is an immutable, shareable description of a published runtime
//! version: the compiled graphs and, for each, its voice-pool size and stealing
//! mode (decisions D8, D17). The audio thread materializes the actual voice
//! pools and scratch from it. The current version is published through an
//! atomic [`ArcSwapOption`](arc_swap::ArcSwapOption), so the audio thread can
//! load it without a lock.

use std::sync::Arc;

use arc_swap::ArcSwapOption;
use mtrak_core::audio::{AudioResource, ResourceExhausted};

use crate::ir::CompiledGraph;
use crate::poly::StealingMode;

use super::command::GraphHandle;

/// One triggerable graph in a runtime version.
///
/// A bare graph is a one-voice `:oldest` pool; `poly` re-wraps it with an
/// explicit size and mode (decision D17). The audio engine materializes exactly
/// one voice pool from `(compiled, voices, mode)` per graph per version, so it
/// needs no special case for the monophonic form.
#[derive(Clone)]
pub struct GraphRuntime {
    graph: Arc<CompiledGraph>,
    voices: usize,
    mode: StealingMode,
}

impl GraphRuntime {
    /// A bare graph: a one-voice `:oldest` pool.
    pub fn single(graph: Arc<CompiledGraph>) -> GraphRuntime {
        GraphRuntime {
            graph,
            voices: 1,
            mode: StealingMode::Oldest,
        }
    }

    /// A fixed-size pool over `graph`.
    pub fn poly(graph: Arc<CompiledGraph>, voices: usize, mode: StealingMode) -> GraphRuntime {
        GraphRuntime {
            graph,
            voices,
            mode,
        }
    }

    /// The underlying compiled graph.
    pub fn compiled(&self) -> &Arc<CompiledGraph> {
        &self.graph
    }

    /// The voice pool size.
    pub fn voices(&self) -> usize {
        self.voices
    }

    /// The stealing mode.
    pub fn mode(&self) -> StealingMode {
        self.mode
    }

    /// Whether the pool holds more than one voice.
    pub fn is_polyphonic(&self) -> bool {
        self.voices > 1
    }
}

/// A published runtime version: its compiled graphs and pool descriptors.
pub struct Runtime {
    version: u32,
    graphs: Vec<GraphRuntime>,
}

impl Runtime {
    /// Builds a version with the given graphs.
    pub fn new(version: u32, graphs: Vec<GraphRuntime>) -> Runtime {
        Runtime { version, graphs }
    }

    /// The version number.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The graphs in the version.
    pub fn graphs(&self) -> &[GraphRuntime] {
        &self.graphs
    }

    /// A graph by id.
    pub fn graph(&self, id: u32) -> Option<&GraphRuntime> {
        self.graphs.get(id as usize)
    }

    /// An opaque handle to a graph by id.
    pub fn handle(&self, id: u32) -> Option<GraphHandle> {
        self.graph(id).map(|_| GraphHandle::new(self.version, id))
    }

    /// The number of mono channel buffers the version's largest graph needs.
    ///
    /// Rendering is sequential, so one scratch sized to the largest graph
    /// serves every graph and voice in the version.
    pub fn buffer_usage(&self) -> usize {
        self.graphs
            .iter()
            .map(|graph| usize::from(graph.compiled().mono_buffers))
            .max()
            .unwrap_or(0)
            .max(1)
    }
}

/// Errors from publishing a runtime version.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeError {
    /// The buffer budget cannot hold the new version alongside the live ones.
    #[error("{0}")]
    Budget(ResourceExhausted),
    /// A handle named a graph that does not exist in the version.
    #[error("runtime version {version} has no graph with id {id}")]
    UnknownGraph {
        /// The version.
        version: u32,
        /// The missing graph id.
        id: u32,
    },
    /// The audio thread has not adopted earlier versions yet.
    #[error("the audio thread has not adopted the previous runtime version yet")]
    Busy,
}

/// Owns the current runtime version and retires old ones (control side).
///
/// `publish` swaps in a new version atomically; the previous version is kept
/// alive in `retired` so an audio thread holding a reference never drops the
/// last [`Arc`]. `collect` drops retired versions that nothing else references,
/// freeing their buffer budget.
pub struct RuntimeManager {
    budget: usize,
    current: ArcSwapOption<Runtime>,
    current_usage: usize,
    retired: Vec<Arc<Runtime>>,
}

impl RuntimeManager {
    /// Creates a manager with the given mono channel buffer budget.
    pub fn new(budget: usize) -> RuntimeManager {
        RuntimeManager {
            budget,
            current: ArcSwapOption::empty(),
            current_usage: 0,
            retired: Vec::new(),
        }
    }

    /// The mono channel buffer budget.
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Changes the mono channel buffer budget.
    ///
    /// The new budget must still cover the current and retired versions.
    pub fn set_budget(&mut self, budget: usize) -> Result<(), RuntimeError> {
        if budget < self.used() {
            return Err(RuntimeError::Budget(
                AudioResource::Buffers.exhausted(budget as u64),
            ));
        }
        self.budget = budget;
        Ok(())
    }

    /// The buffers currently reserved by the current and retired versions.
    pub fn used(&self) -> usize {
        self.current_usage
            + self
                .retired
                .iter()
                .map(|runtime| runtime.buffer_usage())
                .sum::<usize>()
    }

    /// The current version, as a fresh reference.
    pub fn current(&self) -> Option<Arc<Runtime>> {
        self.current.load_full()
    }

    /// Publishes `runtime`, retiring the previous version.
    ///
    /// The budget is checked before anything is replaced, so a rejected
    /// publication leaves the active runtime untouched.
    pub fn publish(&mut self, runtime: Runtime) -> Result<Arc<Runtime>, RuntimeError> {
        let requested = runtime.buffer_usage();
        if self.used() + requested > self.budget {
            return Err(RuntimeError::Budget(
                AudioResource::Buffers.exhausted(self.budget as u64),
            ));
        }
        let runtime = Arc::new(runtime);
        if let Some(old) = self.current.swap(Some(runtime.clone())) {
            self.retired.push(old);
        }
        self.current_usage = requested;
        Ok(runtime)
    }

    /// Drops retired versions nothing else references, returning freed buffers.
    pub fn collect(&mut self) -> usize {
        let mut freed = 0;
        self.retired.retain(|runtime| {
            if Arc::strong_count(runtime) > 1 {
                true
            } else {
                freed += runtime.buffer_usage();
                false
            }
        });
        freed
    }

    /// The number of retired versions still retained.
    pub fn retired_count(&self) -> usize {
        self.retired.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile::compile;
    use crate::graph::GraphBuilder;

    fn compiled_sine() -> Arc<CompiledGraph> {
        let mut b = GraphBuilder::standard();
        let freq = b.input("freq");
        let out = b.sine(freq).unwrap();
        Arc::new(compile(&b.finish(out).unwrap()).unwrap())
    }

    fn version(version: u32) -> Runtime {
        Runtime::new(version, vec![GraphRuntime::single(compiled_sine())])
    }

    #[test]
    fn graphs_carry_their_pool_and_handle() {
        let runtime = version(1);
        assert!(runtime.buffer_usage() >= 1);
        assert_eq!(runtime.handle(0), Some(GraphHandle::new(1, 0)));
        assert_eq!(runtime.handle(9), None);
        let graph = runtime.graph(0).unwrap();
        assert_eq!(graph.voices(), 1);
        assert_eq!(graph.mode(), StealingMode::Oldest);
        assert!(!graph.is_polyphonic());
    }

    #[test]
    fn publishing_within_budget_succeeds() {
        let mut manager = RuntimeManager::new(4);
        let first = manager.publish(version(1)).unwrap();
        assert_eq!(manager.used(), first.buffer_usage());
        assert_eq!(manager.current().map(|r| r.version()), Some(1));
    }

    #[test]
    fn oversized_publication_leaves_the_active_runtime() {
        let mut manager = RuntimeManager::new(1);
        manager.publish(version(1)).unwrap();
        // The budget is already full, so a second version cannot fit.
        let error = manager
            .publish(version(2))
            .err()
            .expect("publication should be rejected");
        assert!(matches!(error, RuntimeError::Budget(_)));
        assert!(error.to_string().contains(":audio-buffers"));
        assert_eq!(manager.current().map(|r| r.version()), Some(1));
    }

    #[test]
    fn old_and_new_coexist_until_collected() {
        let mut manager = RuntimeManager::new(8);
        let first = manager.publish(version(1)).unwrap();
        let usage = first.buffer_usage();
        let second = manager.publish(version(2)).unwrap();
        assert_eq!(manager.used(), usage * 2);
        assert_eq!(manager.retired_count(), 1);
        assert_eq!(second.version(), 2);
        assert_eq!(manager.current().map(|r| r.version()), Some(2));

        // The external reference keeps version 1 alive.
        assert_eq!(manager.collect(), 0);
        assert_eq!(manager.retired_count(), 1);

        // Once it is dropped, the retired version is reclaimed.
        drop(first);
        assert_eq!(manager.collect(), usage);
        assert_eq!(manager.retired_count(), 0);
        assert_eq!(manager.used(), usage);
    }

    #[test]
    fn collect_frees_unreferenced_retired_versions() {
        let mut manager = RuntimeManager::new(8);
        let first = manager.publish(version(1)).unwrap();
        let usage = first.buffer_usage();
        manager.publish(version(2)).unwrap();
        drop(first);
        let freed = manager.collect();
        assert_eq!(freed, usage);
        assert_eq!(manager.retired_count(), 0);
        assert_eq!(manager.used(), usage);
    }

    #[test]
    fn an_external_reference_defers_collection() {
        let mut manager = RuntimeManager::new(8);
        let first = manager.publish(version(1)).unwrap();
        manager.publish(version(2)).unwrap();
        // A voice still holds the old version.
        assert_eq!(manager.collect(), 0);
        drop(first);
        assert!(manager.collect() > 0);
    }
}
