//! The graphs a server serves, keyed by graph id (`quantum-agent.json` `graphs`).

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use indexmap::IndexMap;
use quantum_agent::errors::Fail;
use quantum_agent::graph::Graph;
use serde_json::Value;

/// Per-run compile options a request can set (`interrupt_before` / `interrupt_after` of a run).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompileOverrides {
    pub interrupt_before: Option<Vec<String>>,
    pub interrupt_after: Option<Vec<String>>,
}

impl CompileOverrides {
    pub fn is_empty(&self) -> bool {
        self.interrupt_before.is_none() && self.interrupt_after.is_none()
    }
}

/// Builds the graph again with run-specific compile options.
pub type GraphFactory = Arc<dyn Fn(&CompileOverrides) -> Result<Graph, Fail> + Send + Sync>;

/// A served graph: the compiled graph, and optionally how to rebuild it with per-run options.
#[derive(Clone)]
pub struct RegisteredGraph {
    pub graph: Arc<Graph>,
    factory: Option<GraphFactory>,
}

impl RegisteredGraph {
    pub(crate) fn new(graph: Arc<Graph>, factory: Option<GraphFactory>) -> Self {
        Self { graph, factory }
    }

    /// The graph for a run with these overrides (the registered graph when there are none).
    pub fn for_run(&self, ov: &CompileOverrides) -> Result<Arc<Graph>, String> {
        if ov.is_empty() {
            return Ok(self.graph.clone());
        }
        match &self.factory {
            Some(f) => f(ov).map(Arc::new).map_err(|e| e.repr()),
            None => {
                Err("this graph does not support run-level interrupt_before/interrupt_after".into())
            }
        }
    }
}

pub(crate) type DormantFactory = Arc<dyn Fn() -> Result<RegisteredGraph, Fail> + Send + Sync>;

struct GraphSlot {
    compiled: OnceLock<RegisteredGraph>,
    dormant: Option<DormantFactory>,
    active: AtomicBool,
}

impl GraphSlot {
    fn ready(graph: RegisteredGraph) -> Self {
        let compiled = OnceLock::new();
        let _ = compiled.set(graph);
        Self {
            compiled,
            dormant: None,
            active: AtomicBool::new(true),
        }
    }

    fn dormant(factory: DormantFactory) -> Self {
        Self {
            compiled: OnceLock::new(),
            dormant: Some(factory),
            active: AtomicBool::new(false),
        }
    }
}

/// Known graph ids mapped to active or dormant slots, in registration order.
///
/// [`Clone`] shares slot state, so a served [`crate::App`] and any registry clone see the same
/// activation flags. [`get`](Self::get) and [`ids`](Self::ids) return only graphs that can run now.
#[derive(Clone, Default)]
pub struct GraphRegistry {
    graphs: IndexMap<String, Arc<GraphSlot>>,
    descriptions: std::collections::HashMap<String, String>,
    default_configs: std::collections::HashMap<String, Value>,
}

impl GraphRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Serve a compiled graph under `graph_id`.
    pub fn register(&mut self, graph_id: &str, graph: Arc<Graph>) -> &mut Self {
        self.graphs.insert(
            graph_id.into(),
            Arc::new(GraphSlot::ready(RegisteredGraph::new(graph, None))),
        );
        self
    }

    /// Serve a graph built by `factory` (called once now, and per run that overrides compile
    /// options such as `interrupt_before`).
    pub fn register_factory(
        &mut self,
        graph_id: &str,
        factory: GraphFactory,
    ) -> Result<&mut Self, Fail> {
        let graph = Arc::new(factory(&CompileOverrides::default())?);
        self.graphs.insert(
            graph_id.into(),
            Arc::new(GraphSlot::ready(RegisteredGraph::new(graph, Some(factory)))),
        );
        Ok(self)
    }

    pub(crate) fn register_dormant(
        &mut self,
        graph_id: &str,
        factory: DormantFactory,
    ) -> &mut Self {
        self.graphs
            .insert(graph_id.into(), Arc::new(GraphSlot::dormant(factory)));
        self
    }

    pub(crate) fn prepare(&self, graph_id: &str) -> Result<(), Fail> {
        let Some(slot) = self.graphs.get(graph_id) else {
            return Err(quantum_agent::errors::fail(
                "ValueError",
                format!("unknown graph {graph_id}"),
            ));
        };
        if slot.compiled.get().is_some() {
            return Ok(());
        }
        let Some(factory) = &slot.dormant else {
            return Err(quantum_agent::errors::fail(
                "ValueError",
                format!("graph {graph_id} has no factory"),
            ));
        };
        let graph = factory()?;
        let _ = slot.compiled.set(graph);
        Ok(())
    }

    /// Every declared graph id, including dormant and inactive ones.
    pub fn known_ids(&self) -> Vec<String> {
        self.graphs.keys().cloned().collect()
    }

    pub fn is_known(&self, graph_id: &str) -> bool {
        self.graphs.contains_key(graph_id)
    }

    pub fn is_active(&self, graph_id: &str) -> bool {
        self.graphs
            .get(graph_id)
            .is_some_and(|slot| slot.active.load(Ordering::Acquire))
    }

    pub(crate) fn set_active(&self, graph_id: &str, active: bool) {
        if let Some(slot) = self.graphs.get(graph_id) {
            slot.active.store(active, Ordering::Release);
        }
    }

    /// The compiled graph when `graph_id` is active. Inactive or uncompiled graphs are absent.
    pub fn get(&self, graph_id: &str) -> Option<&RegisteredGraph> {
        let slot = self.graphs.get(graph_id)?;
        slot.active
            .load(Ordering::Acquire)
            .then(|| slot.compiled.get())
            .flatten()
    }

    /// The compiled graph of a known id, including an inactive graph that already compiled.
    /// Listing a custom assistant still needs this schema after disable. Runs stay on [`get`].
    pub(crate) fn compiled(&self, graph_id: &str) -> Option<&RegisteredGraph> {
        self.graphs.get(graph_id)?.compiled.get()
    }

    /// The description of a graph (`quantum-agent.json` `{"path", "description"}`): its default
    /// assistant's `description`.
    pub fn set_description(&mut self, graph_id: &str, description: impl Into<String>) -> &mut Self {
        self.descriptions
            .insert(graph_id.into(), description.into());
        self
    }

    pub fn descriptions(&self) -> std::collections::HashMap<String, String> {
        self.descriptions.clone()
    }

    /// Set the server-owned default assistant's config for an active graph.
    /// HTTP clients still cannot mutate an active system default assistant.
    pub fn set_default_config(&mut self, graph_id: &str, config: Value) -> Result<&mut Self, String> {
        if !self.is_active(graph_id) {
            return Err(format!("default assistant config requires an active graph: {graph_id}"));
        }
        let Some(object) = config.as_object() else {
            return Err("default assistant config must be an object".into());
        };
        if object.get("configurable").is_some_and(|value| !value.is_object()) {
            return Err("default assistant configurable must be an object".into());
        }
        self.default_configs.insert(graph_id.into(), config);
        Ok(self)
    }

    pub(crate) fn default_config(&self, graph_id: &str) -> Option<&Value> {
        self.default_configs.get(graph_id)
    }

    /// Active graph ids in registration order.
    pub fn ids(&self) -> Vec<String> {
        self.graphs
            .iter()
            .filter(|(_, slot)| slot.active.load(Ordering::Acquire))
            .map(|(id, _)| id.clone())
            .collect()
    }
}
