//! Bounded node routes and acyclic sibling workers.

use super::entities::{
    BriefStatus, HumanGateSpec, InputSource, JoinRule, OutputBinding, StepContract, WorkerTemplate,
};
use super::error::{Error, ErrorCode, Result};
use super::image::{BoundImage, Layer};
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
    #[serde(default)]
    pub edges: Vec<RouteEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<BoundImage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub layers: BTreeMap<String, Layer>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteEdge {
    pub from: Vec<String>,
    pub to: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<BriefStatus>,
    #[serde(default, alias = "maxRounds", skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u32>,
    #[serde(default, alias = "keyMap")]
    pub key_map: BTreeMap<String, String>,
}

impl RouteEdge {
    pub fn from_dependencies(nodes: &[NodeDefinition]) -> Vec<Self> {
        nodes
            .iter()
            .filter(|n| !n.dependencies.is_empty())
            .map(|n| Self {
                from: n.dependencies.clone(),
                to: vec![n.name.clone()],
                when: Some(BriefStatus::Ok),
                max_rounds: None,
                key_map: BTreeMap::new(),
            })
            .collect()
    }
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
        // First-pass data dependencies remain mandatory even on a capped forward route.
        for node in &self.nodes {
            for source in node.inputs.values() {
                if let InputSource::NodeOutput { node_id, key } = source {
                    let forward = node.dependencies.contains(node_id)
                        || self.edges.iter().any(|edge| {
                            matches!(edge.when, None | Some(BriefStatus::Ok))
                                && edge.to.contains(&node.name)
                                && edge.from.contains(node_id)
                        });
                    if !forward
                        || !node_outs
                            .get(node_id.as_str())
                            .is_some_and(|outputs| outputs.contains(key))
                    {
                        return Err(Error::invalid(format!(
                            "no initial input source for {node_id}.{key}"
                        )));
                    }
                    node_deps
                        .entry(node.name.clone())
                        .or_default()
                        .push(node_id.clone());
                }
            }
        }
        let mut bindings = BTreeSet::new();
        for binding in &self.images {
            let worker = self
                .nodes
                .iter()
                .find(|node| node.name == binding.node)
                .and_then(|node| node.workers.iter().find(|w| w.local_id == binding.worker))
                .ok_or_else(|| Error::invalid("image targets an unknown worker"))?;
            if !bindings.insert((&binding.node, &binding.worker, &binding.image.name)) {
                return Err(Error::invalid("duplicate image binding"));
            }
            binding.image.validate_for(worker, &self.layers)?;
        }
        for node in &self.nodes {
            for worker in &node.workers {
                for agent in &worker.agents {
                    if (!self.images.is_empty() || agent.backend_ref == "script")
                        && !bindings.contains(&(&node.name, &worker.local_id, &agent.name))
                    {
                        return Err(Error::invalid("missing image binding"));
                    }
                }
            }
        }
        // A cycle is unbounded exactly when it survives removal of all capped edges.
        // Keep legacy dependencies in the same graph to catch mixed cycles.
        for edge in &self.edges {
            if edge.from.is_empty() || edge.to.is_empty() {
                return Err(Error::invalid(
                    "route needs at least one source and destination",
                ));
            }
            for id in edge.from.iter().chain(&edge.to) {
                if !node_deps.contains_key(id) {
                    return Err(Error::invalid(format!(
                        "route references unknown node `{id}`"
                    )));
                }
            }
            if edge.max_rounds == Some(0) {
                return Err(Error::invalid("max_rounds must be positive"));
            }
            if edge.max_rounds.is_none() {
                for dst in &edge.to {
                    node_deps
                        .entry(dst.clone())
                        .or_default()
                        .extend(edge.from.iter().cloned());
                }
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

#[cfg(test)]
mod routing_tests {
    use super::*;
    use crate::core::protocol::compiler::compile_package;
    use std::path::Path;

    #[test]
    fn legacy_dependencies_and_bounded_routes() -> Result<()> {
        let mut graph = compile_package(Path::new("../examples/create-sop"), None, None)?.graph;
        assert_eq!(
            graph.edges,
            vec![RouteEdge {
                from: vec!["clarify".into()],
                to: vec!["build_package".into()],
                when: Some(BriefStatus::Ok),
                max_rounds: None,
                key_map: BTreeMap::new(),
            }]
        );
        let mut back = graph.edges[0].clone();
        std::mem::swap(&mut back.from, &mut back.to);
        graph.edges.push(back);
        for status in [BriefStatus::Revise, BriefStatus::Rollback] {
            graph.edges[1].when = Some(status);
            graph.edges[1].max_rounds = Some(1);
            graph.validate()?;
            graph.edges[1].max_rounds = None;
            assert!(matches!(
                graph.validate(),
                Err(Error {
                    code: ErrorCode::CycleDetected,
                    ..
                })
            ));
            graph.edges[1].max_rounds = Some(0);
            assert!(graph.validate().is_err());
        }
        graph.edges[1].max_rounds = Some(2);
        graph.edges[1].to.push("unknown".into());
        assert!(graph.validate().is_err());
        graph.edges[1].to.pop();
        graph.edges[0].from.push("build_package".into());
        assert!(
            graph.validate().is_err(),
            "unbounded subcycle alongside capped edge"
        );
        Ok(())
    }
}
