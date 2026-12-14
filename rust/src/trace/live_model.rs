//! Pure read-only view models projecting `Run -> Node -> Worker -> Agent` + `MemoryIndex`
//! into the Live Web Trace UI schema (`LiveMetrics` & `LiveRunSummary`).

use super::dag_stats::{DagStats, build_output_edges, collect_target_outputs, compute_dag_stats};
use crate::core::protocol::entities::{
    Agent, DesiredRunState, InputSource, JoinRule, Node, NodePhase, PodRoutingPolicy, Run,
    RunPhase, Worker, WorkerPhase, WorkerTemplate,
};
use crate::core::protocol::model::{ArtifactRef, Quota, Usage};
use crate::core::protocol::primitives::{DomainEvent, MemoryEntry};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveEnvelope<T> {
    pub ok: bool,
    pub result: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveRunsPayload {
    pub runs: Vec<LiveRunSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveRunSummary {
    pub parent_run_id: Option<String>,
    pub run_id: String,
    pub title: String,
    pub alias: Option<String>,
    pub status: String,
    pub created_at: String,
    pub node_settled: usize,
    pub node_total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTracePayload {
    pub metrics: LiveMetrics,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveOutputEdge {
    pub out_name: String,
    pub from_phase_id: String,
    pub from_label: String,
    pub key: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveRunHeader {
    pub run_id: String,
    pub title: String,
    pub alias: Option<String>,
    pub description: String,
    pub status: String,
    pub node_settled: usize,
    pub node_total: usize,
    pub elapsed_s: Option<f64>,
    pub max_parallel_pods: usize,
    pub run_inputs: Vec<String>,
    pub run_outputs: Vec<String>,
    pub output_edges: Vec<LiveOutputEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveInputEdge {
    pub slot: String,
    pub source_kind: String,
    pub from_label: String,
    pub from_phase_id: Option<String>,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveMountFile {
    pub path: String,
    pub size: u64,
    pub preview: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LivePhase {
    pub ref_versions: BTreeMap<String, String>,
    pub brief: Option<crate::core::protocol::entities::ControlBrief>,
    pub rounds: BTreeMap<usize, u32>,
    pub phase_id: String,
    pub title: String,
    pub alias: Option<String>,
    pub status: String,
    pub is_active: bool,
    pub worker_settled: usize,
    pub worker_total: usize,
    pub dependencies: Vec<String>,
    pub upstream_failed: bool,
    pub gate_waiting: bool,
    pub join_rule: String,
    pub required_outputs: Vec<String>,
    pub verifier: Option<String>,
    pub contract_desc: String,
    pub gate_prompt: Option<String>,
    pub input_bindings: Vec<LiveInputEdge>,
    pub out_degree: usize,
    pub is_bottleneck: bool,
    pub on_tracer_path: bool,
    pub topo_layer: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveQuotaView {
    pub max_provider_calls: u64,
    pub max_tool_calls: u64,
    pub max_tokens: u64,
    pub max_depth: u32,
    pub rem_provider_calls: u64,
    pub rem_depth: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveTurnView {
    pub seq: u64,
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub input_size: u64,
    pub input_preview: Option<String>,
    pub events_size: Option<u64>,
    pub events_preview: Option<String>,
    pub usage: Usage,
    pub summary: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveAgentRow {
    pub agent_id: String,
    pub name: String,
    pub alias: Option<String>,
    pub role: String,
    pub backend: String,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub mount_branch: String,
    pub phase: String,
    pub host_tools: Vec<String>,
    pub primitives: Vec<String>,
    pub write_paths: Vec<String>,
    pub io_inputs: Vec<String>,
    pub io_outputs: Vec<String>,
    pub instructions: String,
    pub inbox_pending: usize,
    pub delivered_seq: u64,
    pub usage: Usage,
    pub turns: Vec<LiveTurnView>,
    pub last_summary: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveMemoryItem {
    pub tag: String,
    pub summary: String,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveWorkerNode {
    pub worker_id: String,
    pub phase_id: String,
    pub parent_worker_id: Option<String>,
    pub parent_title: Option<String>,
    pub title: String,
    pub alias: Option<String>,
    pub goal: String,
    pub status: String,
    pub duration_s: Option<f64>,
    pub depends_on: Vec<String>,
    pub child_join: String,
    pub quota: LiveQuotaView,
    pub usage: Usage,
    pub budget_exceeded: bool,
    pub branches: Vec<String>,
    pub mounts: Vec<String>,
    pub mount_files: Vec<LiveMountFile>,
    pub entry_agents: Vec<String>,
    pub mergers: Vec<String>,
    pub allowed_mentions: BTreeMap<String, Vec<String>>,
    pub conflicts: Vec<String>,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub failure_reason: Option<String>,
    pub memories: Vec<LiveMemoryItem>,
    pub agents: Vec<LiveAgentRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveLogLine {
    pub seq: u64,
    pub level: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveMetrics {
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub edges: Vec<crate::core::protocol::graph::RouteEdge>,
    #[serde(default)]
    pub children: Vec<LiveRunSummary>,
    #[serde(default)]
    pub pending_gates: Vec<super::GateNotice>,
    pub seq: u64,
    pub follow_target: Option<String>,
    pub run: LiveRunHeader,
    pub phases: Vec<LivePhase>,
    pub workers: Vec<LiveWorkerNode>,
    pub logs: BTreeMap<String, Vec<LiveLogLine>>,
}

pub fn summarize_run(run: &Run, nodes: &[Node]) -> LiveRunSummary {
    let settled = nodes
        .iter()
        .filter(|n| n.status.phase.is_terminal())
        .count();
    let is_draft = run.spec.desired == DesiredRunState::Draft;
    LiveRunSummary {
        parent_run_id: run.spec.parent_run_id.clone(),
        run_id: run.meta.id.as_str().to_owned(),
        title: run.spec.graph_name.as_str().to_owned(),
        alias: run.spec.graph_alias.as_deref().map(str::to_owned),
        status: map_run_phase(run.status.phase, is_draft).into(),
        created_at: run.meta.created_at.as_str().to_owned(),
        node_settled: settled,
        node_total: nodes.len(),
    }
}

pub fn build_live_metrics(
    proj: &super::RunTraceProjection,
    memories: &[MemoryEntry],
) -> LiveMetrics {
    build_live_metrics_with_mounts(proj, memories, &BTreeMap::new())
}

pub fn build_live_metrics_with_mounts(
    proj: &super::RunTraceProjection,
    memories: &[MemoryEntry],
    mount_previews: &BTreeMap<String, String>,
) -> LiveMetrics {
    let is_draft = proj.run.spec.desired == DesiredRunState::Draft;
    let node_names: BTreeMap<&str, &str> = proj
        .nodes
        .iter()
        .map(|nv| (nv.node.meta.id.as_str(), nv.node.spec.name.as_str()))
        .collect();
    let failed_nodes: BTreeSet<&str> = proj
        .nodes
        .iter()
        .filter(|nv| nv.node.status.phase == NodePhase::Failed)
        .map(|nv| nv.node.meta.id.as_str())
        .collect();
    // Explicit forward routes are dependencies for layout only. Back edges never add ranks.
    let mut layout = proj.nodes.clone();
    for edge in proj.run.spec.edges.iter().filter(|e| {
        matches!(
            e.when,
            None | Some(crate::core::protocol::entities::BriefStatus::Ok)
        )
    }) {
        for nv in layout
            .iter_mut()
            .filter(|n| edge.to.contains(&n.node.spec.name))
        {
            for from in &edge.from {
                if let Some((id, _)) = node_names.iter().find(|(_, name)| **name == from)
                    && !nv.node.spec.dependencies.iter().any(|x| x == *id)
                {
                    nv.node.spec.dependencies.push(id.to_string());
                }
            }
        }
    }
    let dag = compute_dag_stats(&layout);

    let mut phases = Vec::with_capacity(proj.nodes.len());
    let mut workers = Vec::new();
    for nv in &layout {
        phases.push(project_phase(
            proj,
            nv,
            &node_names,
            &failed_nodes,
            &dag,
            is_draft,
        ));
        if nv.workers.is_empty() {
            for tpl in &nv.node.spec.root_workers {
                workers.push(preview_worker_from_template(
                    &nv.node,
                    tpl,
                    mount_previews,
                    is_draft,
                ));
            }
        } else {
            let titles: BTreeMap<&str, &str> = nv
                .workers
                .iter()
                .map(|wn| (wn.worker.meta.id.as_str(), wn.worker.spec.local_id.as_str()))
                .collect();
            for wn in &nv.workers {
                workers.push(project_worker(
                    &nv.node,
                    &wn.worker,
                    &wn.agents,
                    &titles,
                    memories,
                    mount_previews,
                ));
            }
        }
    }

    let settled_nodes = proj
        .nodes
        .iter()
        .filter(|n| n.node.status.phase.is_terminal())
        .count();
    let logs = build_worker_logs(&proj.recent_events);
    let seq = proj.recent_events.last().map(|e| e.seq).unwrap_or(0);
    let follow_target = pick_follow_target(&workers);

    LiveMetrics {
        parent_run_id: proj.run.spec.parent_run_id.clone(),
        edges: proj.run.spec.edges.clone(),
        children: proj.children.clone(),
        pending_gates: proj.pending_gates.clone(),
        seq,
        follow_target,
        run: LiveRunHeader {
            run_id: proj.run.meta.id.as_str().to_owned(),
            title: proj.run.spec.graph_name.as_str().to_owned(),
            alias: proj.run.spec.graph_alias.as_deref().map(str::to_owned),
            description: proj.run.spec.description.as_str().to_owned(),
            status: map_run_phase(proj.run.status.phase, is_draft).into(),
            node_settled: settled_nodes,
            node_total: proj.nodes.len(),
            elapsed_s: if is_draft {
                None
            } else {
                span_seconds(&proj.run.meta.created_at, &proj.run.meta.updated_at)
            },
            max_parallel_pods: proj.run.spec.max_parallel_pods,
            run_inputs: map_keys(&proj.run.spec.inputs),
            run_outputs: collect_target_outputs(&proj.run, &proj.nodes, &dag),
            output_edges: build_output_edges(&proj.run, &node_names),
        },
        phases,
        workers,
        logs,
    }
}

fn project_phase(
    proj: &super::RunTraceProjection,
    nv: &super::NodeTraceView,
    node_names: &BTreeMap<&str, &str>,
    failed_nodes: &BTreeSet<&str>,
    dag: &DagStats,
    is_draft: bool,
) -> LivePhase {
    let n = &nv.node;
    let total = if nv.workers.is_empty() {
        n.spec.root_workers.len()
    } else {
        nv.workers.len()
    };
    let settled = nv
        .workers
        .iter()
        .filter(|w| w.worker.status.phase.is_terminal())
        .count();
    let deps = n
        .spec
        .dependencies
        .iter()
        .map(|d| node_names.get(d.as_str()).copied().unwrap_or(d).to_owned())
        .collect();
    let upstream_failed = n
        .spec
        .dependencies
        .iter()
        .any(|d| failed_nodes.contains(d.as_str()));
    let out_deg = dag.out_deg.get(&n.meta.id).copied().unwrap_or(0);
    let layer = dag.layers.get(&n.meta.id).copied().unwrap_or(0);
    let is_bottleneck = out_deg >= 2
        || (node_names.len() > 1 && out_deg > 0 && out_deg == dag.max_out && layer == 0);
    let brief = current_brief(nv);
    let ref_versions = brief
        .into_iter()
        .flat_map(|b| {
            b.refs.iter().filter_map(|key| {
                resolve_ref(proj, nv, b, key).map(|art| (key.clone(), art.sha256))
            })
        })
        .collect();
    LivePhase {
        brief: brief.cloned(),
        ref_versions,
        rounds: n.status.rounds.clone(),
        phase_id: n.meta.id.as_str().to_owned(),
        title: n.spec.name.as_str().to_owned(),
        alias: n.spec.alias.as_deref().map(str::to_owned),
        status: if is_draft {
            "not_applied".into()
        } else {
            map_node_phase(n.status.phase).into()
        },
        is_active: !is_draft && n.status.phase == NodePhase::Running,
        worker_settled: settled,
        worker_total: total,
        dependencies: deps,
        upstream_failed,
        gate_waiting: proj.pending_gates.iter().any(|g| g.node_id == n.meta.id),
        join_rule: fmt_join(n.spec.root_join),
        required_outputs: copy_set(&n.spec.contract.required_outputs),
        verifier: n.spec.contract.verifier.as_deref().map(str::to_owned),
        contract_desc: n.spec.contract.description.as_str().to_owned(),
        gate_prompt: n
            .spec
            .start_gate
            .as_ref()
            .map(|g| g.prompt.as_str().to_owned()),
        input_bindings: project_input_bindings(&n.spec.inputs, node_names),
        out_degree: out_deg,
        is_bottleneck,
        on_tracer_path: dag.tracer.contains(&n.meta.id),
        topo_layer: layer,
    }
}

fn project_input_bindings(
    inputs: &BTreeMap<String, InputSource>,
    node_names: &BTreeMap<&str, &str>,
) -> Vec<LiveInputEdge> {
    inputs
        .iter()
        .map(|(slot, src)| {
            let (source_kind, from_label, from_phase_id, key) = match src {
                InputSource::RunInput(rk) => (
                    "run_input",
                    rk.as_str().to_owned(),
                    None,
                    rk.as_str().to_owned(),
                ),
                InputSource::NodeOutput { node_id, key } => (
                    "node_output",
                    node_names
                        .get(node_id.as_str())
                        .copied()
                        .unwrap_or(node_id)
                        .to_owned(),
                    Some(node_id.as_str().to_owned()),
                    key.as_str().to_owned(),
                ),
                InputSource::Literal(art) => (
                    "literal",
                    "literal".into(),
                    None,
                    art.id.as_str().to_owned(),
                ),
            };
            LiveInputEdge {
                slot: slot.as_str().to_owned(),
                source_kind: source_kind.into(),
                from_label,
                from_phase_id,
                key,
            }
        })
        .collect()
}

fn project_mounts(
    node: &Node,
    mounts: &BTreeMap<String, ArtifactRef>,
    previews: &BTreeMap<String, String>,
) -> Vec<LiveMountFile> {
    let mut files = Vec::new();
    if let (Some(vpath), Some(vref)) = (
        node.spec.contract.verifier.as_deref(),
        node.spec.contract.verifier_ref.as_ref(),
    ) {
        files.push(LiveMountFile {
            path: format!("[control-plane]/{vpath}"),
            size: vref.size,
            preview: previews.get(&vref.id).map(|s| s.as_str().to_owned()),
        });
    }
    for (path, art) in mounts {
        files.push(LiveMountFile {
            path: path.as_str().to_owned(),
            size: art.size,
            preview: previews.get(&art.id).map(|s| s.as_str().to_owned()),
        });
    }
    files
}

fn copy_vec(items: &[String]) -> Vec<String> {
    items.iter().map(|s| s.as_str().to_owned()).collect()
}

fn copy_set(items: &BTreeSet<String>) -> Vec<String> {
    items.iter().map(|s| s.as_str().to_owned()).collect()
}

fn map_keys<V>(map: &BTreeMap<String, V>) -> Vec<String> {
    map.keys().map(|k| k.as_str().to_owned()).collect()
}

fn project_routing(
    r: &PodRoutingPolicy,
) -> (Vec<String>, Vec<String>, BTreeMap<String, Vec<String>>) {
    let mentions = r
        .allowed_mentions
        .iter()
        .map(|(k, set)| (k.as_str().to_owned(), copy_set(set)))
        .collect();
    (copy_vec(&r.entry_agents), copy_set(&r.mergers), mentions)
}

fn project_worker(
    node: &Node,
    w: &Worker,
    agents: &[Agent],
    titles: &BTreeMap<&str, &str>,
    memories: &[MemoryEntry],
    mount_previews: &BTreeMap<String, String>,
) -> LiveWorkerNode {
    let deps = w
        .spec
        .depends_on
        .iter()
        .map(|d| titles.get(d.as_str()).copied().unwrap_or(d).to_owned())
        .collect();
    let parent_title = w
        .spec
        .parent_worker_id
        .as_deref()
        .and_then(|pid| titles.get(pid).copied())
        .map(str::to_owned);
    let conflicts = w
        .status
        .merge_conflicts
        .iter()
        .map(|c| {
            format!(
                "{}->{}: {}",
                c.source_branch,
                c.target_branch,
                c.conflicting_paths.join(",")
            )
        })
        .collect();
    let w_mems = memories
        .iter()
        .filter(|m| m.worker_id.as_deref() == Some(w.meta.id.as_str()))
        .take(8)
        .map(|m| LiveMemoryItem {
            tag: m.tag.as_str().to_owned(),
            summary: m.summary.as_str().to_owned(),
            branch: m.branch.as_deref().map(str::to_owned),
        })
        .collect();
    let (entry_agents, mergers, allowed_mentions) = project_routing(&w.spec.routing);
    LiveWorkerNode {
        worker_id: w.meta.id.as_str().to_owned(),
        phase_id: w.spec.node_id.as_str().to_owned(),
        parent_worker_id: w.spec.parent_worker_id.as_deref().map(str::to_owned),
        parent_title,
        title: w.spec.local_id.as_str().to_owned(),
        alias: w.spec.alias.as_deref().map(str::to_owned),
        goal: w.spec.goal.as_str().to_owned(),
        status: map_worker_phase(w.status.phase, w.spec.allocated).into(),
        duration_s: span_seconds(&w.meta.created_at, &w.meta.updated_at),
        depends_on: deps,
        child_join: fmt_join(w.spec.child_join),
        quota: quota_view(&w.spec.pod_quota, &w.spec.remaining_quota),
        usage: w.status.used_quota,
        budget_exceeded: w.spec.pod_quota.is_exhausted_by(&w.status.used_quota),
        branches: map_keys(&w.spec.branches),
        mounts: map_keys(&w.spec.mounts),
        mount_files: project_mounts(node, &w.spec.mounts, mount_previews),
        entry_agents,
        mergers,
        allowed_mentions,
        conflicts,
        inputs: map_keys(&w.spec.inputs),
        outputs: map_keys(&w.status.outputs),
        failure_reason: w.status.failure_reason.as_deref().map(str::to_owned),
        memories: w_mems,
        agents: agents
            .iter()
            .map(|a| project_agent(a, mount_previews))
            .collect(),
    }
}

fn preview_worker_from_template(
    node: &Node,
    tpl: &WorkerTemplate,
    mount_previews: &BTreeMap<String, String>,
    is_draft: bool,
) -> LiveWorkerNode {
    let wid = format!("{}:{}", node.meta.id, tpl.local_id);
    let st = if is_draft { "not_applied" } else { "pending" };
    let mut branches = BTreeSet::from(["main".to_string()]);
    for a in &tpl.agents {
        branches.insert(a.mount_branch.as_str().to_owned());
    }
    let agents = tpl
        .agents
        .iter()
        .map(|a| LiveAgentRow {
            agent_id: format!("{wid}:{}", a.name),
            name: a.name.as_str().to_owned(),
            alias: a.alias.as_deref().map(str::to_owned),
            role: a.role.as_str().to_owned(),
            backend: a.backend_ref.as_str().to_owned(),
            model: a.model.as_deref().map(str::to_owned),
            reasoning_effort: a.reasoning_effort.as_deref().map(str::to_owned),
            mount_branch: a.mount_branch.as_str().to_owned(),
            phase: st.into(),
            host_tools: copy_vec(&a.host_tools),
            primitives: copy_vec(&a.granted_tools),
            write_paths: copy_vec(&a.write_paths),
            io_inputs: copy_vec(&a.io_inputs),
            io_outputs: copy_vec(&a.io_outputs),
            instructions: a.instructions.as_str().to_owned(),
            ..LiveAgentRow::default()
        })
        .collect();
    let (entry_agents, mergers, allowed_mentions) = project_routing(&tpl.routing);
    LiveWorkerNode {
        worker_id: wid,
        phase_id: node.meta.id.as_str().to_owned(),
        title: tpl.local_id.as_str().to_owned(),
        alias: tpl.alias.as_deref().map(str::to_owned),
        goal: tpl.goal.as_str().to_owned(),
        status: st.into(),
        depends_on: copy_vec(&tpl.depends_on),
        child_join: "all".into(),
        quota: quota_view(&tpl.quota, &tpl.quota),
        branches: branches.into_iter().collect(),
        mounts: map_keys(&tpl.mounts),
        mount_files: project_mounts(node, &tpl.mounts, mount_previews),
        entry_agents,
        mergers,
        allowed_mentions,
        inputs: map_keys(&node.spec.inputs),
        agents,
        ..LiveWorkerNode::default()
    }
}

fn project_agent(a: &Agent, previews: &BTreeMap<String, String>) -> LiveAgentRow {
    let pending = a
        .spec
        .inbox
        .iter()
        .filter(|m| m.seq > a.status.delivered_seq)
        .count();
    let turns = a
        .status
        .turns
        .iter()
        .map(|t| LiveTurnView {
            seq: t.delivery_seq,
            phase: format!("{:?}", t.phase).to_lowercase(),
            reasoning_effort: t.reasoning_effort.clone(),
            input_size: t.input_ref.size,
            input_preview: previews.get(&t.input_ref.id).cloned(),
            events_size: t.events_ref.as_ref().map(|r| r.size),
            events_preview: t
                .events_ref
                .as_ref()
                .and_then(|r| previews.get(&r.id).cloned()),
            usage: t.usage,
            summary: t.summary.clone(),
            error: t.error.clone(),
        })
        .collect();
    LiveAgentRow {
        agent_id: a.meta.id.as_str().to_owned(),
        name: a.spec.name.as_str().to_owned(),
        alias: a.spec.alias.as_deref().map(str::to_owned),
        role: a.spec.role.as_str().to_owned(),
        backend: a.spec.backend_ref.as_str().to_owned(),
        model: a.spec.model.as_deref().map(str::to_owned),
        reasoning_effort: a.spec.reasoning_effort.as_deref().map(str::to_owned),
        mount_branch: a.spec.mount_branch.as_str().to_owned(),
        phase: format!("{:?}", a.status.phase).to_lowercase(),
        host_tools: copy_vec(&a.spec.host_tools),
        primitives: copy_vec(&a.spec.granted_tools),
        write_paths: copy_vec(&a.spec.write_paths),
        io_inputs: copy_vec(&a.spec.io_inputs),
        io_outputs: copy_vec(&a.spec.io_outputs),
        instructions: a.spec.instructions.as_str().to_owned(),
        inbox_pending: pending,
        delivered_seq: a.status.delivered_seq,
        usage: a.status.usage,
        turns,
        last_summary: a.status.last_summary.as_deref().map(str::to_owned),
        last_error: a.status.last_error.as_deref().map(str::to_owned),
    }
}

fn quota_view(total: &Quota, rem: &Quota) -> LiveQuotaView {
    LiveQuotaView {
        max_provider_calls: total.max_provider_calls,
        max_tool_calls: total.max_tool_calls,
        max_tokens: total.max_tokens,
        max_depth: total.max_depth,
        rem_provider_calls: rem.max_provider_calls,
        rem_depth: rem.max_depth,
    }
}

fn build_worker_logs(events: &[DomainEvent]) -> BTreeMap<String, Vec<LiveLogLine>> {
    let mut map: BTreeMap<String, Vec<LiveLogLine>> = BTreeMap::new();
    for ev in events {
        let Some(wid) = ev.worker_id.as_deref() else {
            continue;
        };
        let level = if ev.kind.contains("failed") || ev.kind.contains("rejected") {
            "err"
        } else if ev.kind.contains("succeeded") || ev.kind.contains("merged") {
            "ok"
        } else {
            "info"
        };
        map.entry(wid.to_owned()).or_default().push(LiveLogLine {
            seq: ev.seq,
            level: level.into(),
            text: format!("{}: {}", ev.kind, ev.summary),
        });
    }
    map
}

fn pick_follow_target(workers: &[LiveWorkerNode]) -> Option<String> {
    for st in ["running", "failed", "waiting", "pending"] {
        if let Some(w) = workers.iter().find(|w| w.status == st) {
            return Some(w.worker_id.as_str().to_owned());
        }
    }
    workers.first().map(|w| w.worker_id.as_str().to_owned())
}

fn map_run_phase(p: RunPhase, is_draft: bool) -> &'static str {
    if is_draft {
        return "not_applied";
    }
    match p {
        RunPhase::Pending => "pending",
        RunPhase::Running => "running",
        RunPhase::Paused => "waiting",
        RunPhase::Succeeded => "done",
        RunPhase::Failed => "failed",
        RunPhase::Cancelled => "skipped",
    }
}

fn map_node_phase(p: NodePhase) -> &'static str {
    match p {
        NodePhase::Pending => "pending",
        NodePhase::Running => "running",
        NodePhase::Succeeded => "done",
        NodePhase::Failed => "failed",
        NodePhase::Cancelled => "skipped",
    }
}

fn map_worker_phase(p: WorkerPhase, allocated: bool) -> &'static str {
    match (p, allocated) {
        (WorkerPhase::Pending, true) | (WorkerPhase::Ready | WorkerPhase::Running, _) => "running",
        (WorkerPhase::Pending, false) => "pending",
        (WorkerPhase::Waiting, _) => "waiting",
        (WorkerPhase::Succeeded, _) => "done",
        (WorkerPhase::Failed, _) => "failed",
        (WorkerPhase::Stopped, _) => "skipped",
    }
}

fn fmt_join(j: JoinRule) -> String {
    match j {
        JoinRule::All => "all".into(),
        JoinRule::Any(k) => format!("any({k})"),
    }
}

fn span_seconds(start_iso: &str, end_iso: &str) -> Option<f64> {
    let s = DateTime::parse_from_rfc3339(start_iso).ok()?;
    let e = DateTime::parse_from_rfc3339(end_iso).ok()?;
    Some(((e - s).num_milliseconds().max(0) as f64) / 1000.0)
}

use crate::core::protocol::entities::ControlBrief;
pub(super) fn current_brief(view: &super::NodeTraceView) -> Option<&ControlBrief> {
    view.node.status.brief.as_ref().or_else(|| {
        view.workers
            .iter()
            .filter(|w| w.worker.spec.epoch == view.node.status.epoch)
            .flat_map(|w| &w.agents)
            .filter_map(|a| a.status.sync.as_ref())
            .filter(|s| s.last_exit.is_some())
            .max_by_key(|s| s.state_since_ms)
            .and_then(|s| s.last_exit.as_ref())
            .map(|exit| &exit.output.brief)
    })
}

pub(super) fn resolve_ref(
    proj: &super::RunTraceProjection,
    view: &super::NodeTraceView,
    brief: &ControlBrief,
    key: &str,
) -> Option<ArtifactRef> {
    if !brief.refs.iter().any(|k| k == key) {
        return None;
    }
    let status = &view.node.status;
    if status.brief.is_some() {
        return status.brief_refs.get(key).cloned();
    }
    // Before adoption the preview and its body refer to the exact same receipt.
    for w in view
        .workers
        .iter()
        .filter(|w| w.worker.spec.epoch == status.epoch)
    {
        for a in &w.agents {
            if let Some(exit) = a.status.sync.as_ref().and_then(|s| s.last_exit.as_ref())
                && std::ptr::eq(&exit.output.brief, brief)
            {
                return proj
                    .run
                    .spec
                    .brief_artifacts(
                        &view.node.spec.name,
                        &w.worker.spec.local_id,
                        &a.spec.name,
                        &exit.output,
                    )
                    .remove(key);
            }
        }
    }
    None
}
