//! Seed Graph definition compiler & DAG acyclicity checker (Breadth `Nodes` + Depth `Workers`).

use super::entities::{
    HumanGateSpec, InputSource, JoinRule, OutputBinding, StepContract, WorkerTemplate,
};
use super::error::{Error, ErrorCode, Result};
use super::model::Quota;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub quota: Quota,
    #[serde(default = "default_parallel_pods")]
    pub max_parallel_pods: usize,
    #[serde(default)]
    pub output_bindings: BTreeMap<String, OutputBinding>,
    pub nodes: Vec<NodeDefinition>,
}

fn default_parallel_pods() -> usize {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, InputSource>,
    #[serde(default)]
    pub contract: StepContract,
    #[serde(default)]
    pub start_gate: Option<HumanGateSpec>,
    pub workers: Vec<WorkerTemplate>,
    #[serde(default = "default_join_all")]
    pub join_rule: JoinRule,
}

fn default_join_all() -> JoinRule {
    JoinRule::All
}

impl GraphDefinition {
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(Error::invalid("graph name must not be empty"));
        }
        if self.nodes.is_empty() {
            return Err(Error::invalid("graph must contain at least one node"));
        }
        if self.max_parallel_pods == 0 {
            return Err(Error::invalid("max_parallel_pods must be >= 1"));
        }
        let mut node_deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for node in &self.nodes {
            if node.name.trim().is_empty() {
                return Err(Error::invalid("node name must not be empty"));
            }
            if node.workers.is_empty() {
                return Err(Error::invalid(format!(
                    "node `{}` must define at least one worker",
                    node.name
                )));
            }
            if node_deps
                .insert(node.name.clone(), node.dependencies.clone())
                .is_some()
            {
                return Err(Error::invalid(format!("duplicate node `{}`", node.name)));
            }
            validate_worker_templates(&node.workers, &self.quota)?;
        }
        let node_outs: BTreeMap<&str, &BTreeSet<String>> = self
            .nodes
            .iter()
            .map(|n| (n.name.as_str(), &n.contract.required_outputs))
            .collect();
        for (out_name, bind) in &self.output_bindings {
            let valid = node_outs
                .get(bind.from_node.as_str())
                .is_some_and(|outs| outs.contains(&bind.key));
            if !valid {
                return Err(Error::invalid(format!(
                    "graph output `{out_name}` references unknown `{}.{}`",
                    bind.from_node, bind.key
                )));
            }
        }
        validate_dag(&node_deps, "node graph")
    }
}

pub fn validate_worker_templates(workers: &[WorkerTemplate], parent_quota: &Quota) -> Result<()> {
    let mut deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut remaining = *parent_quota;
    for w in workers {
        if w.local_id.trim().is_empty() {
            return Err(Error::invalid("worker local_id must not be empty"));
        }
        if w.agents.is_empty() {
            return Err(Error::invalid(format!(
                "worker `{}` must contain at least one agent container",
                w.local_id
            )));
        }
        let mut agent_names = BTreeSet::new();
        for a in &w.agents {
            if a.name.trim().is_empty() || !agent_names.insert(a.name.clone()) {
                return Err(Error::invalid(format!(
                    "duplicate or empty agent name `{}` in worker `{}`",
                    a.name, w.local_id
                )));
            }
        }
        remaining = remaining.deduct(&w.quota)?;
        if deps
            .insert(w.local_id.clone(), w.depends_on.clone())
            .is_some()
        {
            return Err(Error::invalid(format!(
                "duplicate worker local_id `{}`",
                w.local_id
            )));
        }
    }
    validate_dag(&deps, "worker sibling graph")
}

/// Topological Kahn check ensuring all dependencies exist and contain zero cycles.
pub fn validate_dag(edges: &BTreeMap<String, Vec<String>>, label: &str) -> Result<()> {
    let known: BTreeSet<&str> = edges.keys().map(String::as_str).collect();
    let mut remaining: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (id, deps) in edges {
        let mut set = BTreeSet::new();
        for dep in deps {
            if !known.contains(dep.as_str()) {
                return Err(Error::invalid(format!(
                    "{label}: `{id}` depends on unknown `{dep}`"
                )));
            }
            set.insert(dep.as_str());
        }
        remaining.insert(id.as_str(), set);
    }
    while !remaining.is_empty() {
        let ready: Vec<&str> = remaining
            .iter()
            .filter(|(_, deps)| deps.is_empty())
            .map(|(id, _)| *id)
            .collect();
        if ready.is_empty() {
            return Err(Error::new(
                ErrorCode::CycleDetected,
                format!("{label} contains a dependency cycle"),
            ));
        }
        for r in ready {
            remaining.remove(r);
            for deps in remaining.values_mut() {
                deps.remove(r);
            }
        }
    }
    Ok(())
}
