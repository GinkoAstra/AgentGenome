//! Pure topological rank, out-degree bottleneck, and shortest Tracer-Bullet path helpers for `Trace`.

use super::live_model::LiveOutputEdge;
use crate::core::protocol::entities::Run;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct DagStats {
    pub layers: BTreeMap<String, usize>,
    pub out_deg: BTreeMap<String, usize>,
    pub max_out: usize,
    pub tracer: BTreeSet<String>,
}

pub(super) fn compute_dag_stats(nodes: &[super::NodeTraceView]) -> DagStats {
    let mut out_deg: BTreeMap<String, usize> = BTreeMap::new();
    let mut layers: BTreeMap<String, usize> = BTreeMap::new();
    for nv in nodes {
        out_deg.insert(nv.node.meta.id.as_str().to_owned(), 0);
        layers.insert(nv.node.meta.id.as_str().to_owned(), 0);
    }
    for nv in nodes {
        for dep in &nv.node.spec.dependencies {
            if let Some(cnt) = out_deg.get_mut(dep.as_str()) {
                *cnt += 1;
            }
        }
    }
    for _ in 0..nodes.len() {
        for nv in nodes {
            let l = nv
                .node
                .spec
                .dependencies
                .iter()
                .filter_map(|d| layers.get(d.as_str()).map(|v| v + 1))
                .max()
                .unwrap_or(0);
            layers.insert(nv.node.meta.id.as_str().to_owned(), l);
        }
    }
    let max_out = out_deg.values().copied().max().unwrap_or(0);
    let tracer = compute_tracer_path(nodes, &out_deg);
    DagStats {
        layers,
        out_deg,
        max_out,
        tracer,
    }
}

fn compute_tracer_path(
    nodes: &[super::NodeTraceView],
    out_deg: &BTreeMap<String, usize>,
) -> BTreeSet<String> {
    let mut dist: BTreeMap<&str, usize> = BTreeMap::new();
    let mut pred: BTreeMap<&str, &str> = BTreeMap::new();
    for nv in nodes {
        if nv.node.spec.dependencies.is_empty() {
            dist.insert(nv.node.meta.id.as_str(), 1);
        }
    }
    for _ in 0..nodes.len() {
        for nv in nodes {
            let id = nv.node.meta.id.as_str();
            if nv.node.spec.dependencies.is_empty() {
                continue;
            }
            let best = nv
                .node
                .spec
                .dependencies
                .iter()
                .filter_map(|d| dist.get(d.as_str()).map(|&c| (c + 1, d.as_str())))
                .min_by_key(|(c, _)| *c);
            if let Some((cost, p)) = best {
                dist.insert(id, cost);
                pred.insert(id, p);
            }
        }
    }
    let best_sink = nodes
        .iter()
        .map(|nv| nv.node.meta.id.as_str())
        .filter(|id| out_deg.get(*id).copied().unwrap_or(0) == 0)
        .filter_map(|id| dist.get(id).map(|&c| (c, id)))
        .min_by_key(|(c, _)| *c)
        .map(|(_, id)| id);
    let mut tracer = BTreeSet::new();
    let mut cur = best_sink;
    while let Some(id) = cur {
        if !tracer.insert(id.to_owned()) {
            break;
        }
        cur = pred.get(id).copied();
    }
    tracer
}

pub(super) fn collect_target_outputs(
    run: &Run,
    nodes: &[super::NodeTraceView],
    dag: &DagStats,
) -> Vec<String> {
    if !run.spec.output_bindings.is_empty() {
        return run
            .spec
            .output_bindings
            .keys()
            .map(|k| k.as_str().to_owned())
            .collect();
    }
    if !run.status.outputs.is_empty() {
        return run
            .status
            .outputs
            .keys()
            .map(|k| k.as_str().to_owned())
            .collect();
    }
    let mut outs = BTreeSet::new();
    for nv in nodes {
        if dag.out_deg.get(&nv.node.meta.id).copied().unwrap_or(0) == 0 {
            outs.extend(
                nv.node
                    .spec
                    .contract
                    .required_outputs
                    .iter()
                    .map(|k| k.as_str().to_owned()),
            );
        }
    }
    outs.into_iter().collect()
}

pub(super) fn build_output_edges(
    run: &Run,
    node_names: &BTreeMap<&str, &str>,
) -> Vec<LiveOutputEdge> {
    run.spec
        .output_bindings
        .iter()
        .map(|(out_name, bind)| LiveOutputEdge {
            out_name: out_name.as_str().to_owned(),
            from_phase_id: bind.from_node.as_str().to_owned(),
            from_label: node_names
                .get(bind.from_node.as_str())
                .copied()
                .unwrap_or(&bind.from_node)
                .to_owned(),
            key: bind.key.as_str().to_owned(),
        })
        .collect()
}
