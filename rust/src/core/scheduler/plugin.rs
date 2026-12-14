//! Deterministic decisions. All observations, including time, belong to the caller.
use crate::core::protocol::{
    Result,
    entities::*,
    ports::ControllerNode,
    primitives::{IntentRecord, MemoryEntry},
};
use std::collections::BTreeMap;

pub trait SchedulerPlugin: Send + Sync {
    fn name(&self) -> &str;
    fn reconcile(&self, snap: &RunSnapshot, cluster: &ClusterView) -> Result<Vec<SpecPatch>>;
}
#[derive(Clone)]
pub struct RunSnapshot {
    pub run: Run,
    pub nodes: Vec<Node>,
    pub workers: Vec<Worker>,
    pub agents: Vec<Agent>,
    pub intents: Vec<IntentRecord>,
    pub children: Vec<Run>,
}
impl RunSnapshot {
    pub fn agents_for<'a>(&'a self, w: &'a Worker) -> impl Iterator<Item = &'a Agent> {
        self.agents.iter().filter(|a| a.spec.worker_id == w.meta.id)
    }
    pub fn roots<'a>(&'a self, n: &'a Node) -> impl Iterator<Item = &'a Worker> {
        self.workers.iter().filter(|w| {
            w.spec.node_id == n.meta.id
                && w.spec.epoch == n.status.epoch
                && w.spec.parent_worker_id.is_none()
        })
    }
    pub fn node(&self, name: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.spec.name == name)
    }
}
#[derive(Clone)]
pub struct ClusterView {
    pub now_ms: i64,
    pub default_controller: String,
    pub healthy_controllers: Vec<ControllerNode>,
    pub active_containers: usize,
    pub max_concurrent_containers: usize,
    pub services: BTreeMap<String, String>,
}
impl Default for ClusterView {
    fn default() -> Self {
        Self {
            now_ms: 0,
            default_controller: "kubelet-local".into(),
            healthy_controllers: vec![],
            active_containers: 0,
            max_concurrent_containers: 8,
            services: Default::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum SpecPatch {
    Run(Run, &'static str),
    Node(Node, &'static str),
    Spawn(Worker, Vec<Agent>),
    Worker(Worker, &'static str),
    Agent(Agent, &'static str),
    StopContainer(Agent),
    Resolve(String, Option<String>),
    Memory(MemoryEntry),
}

pub struct DefaultScheduler;
