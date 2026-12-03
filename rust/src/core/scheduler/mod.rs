//! Pure logic `Scheduler`: watches `CoreApi`, evaluates `Node` breadth DAG + `Worker`
//! depth decomposition tree & sibling `depends_on` DAG, enforces quotas, and writes `Spec`.

mod intents;

use crate::core::api::CoreApi;
use crate::core::protocol::Result;
use crate::core::protocol::entities::{
    DesiredRunState, DesiredState, InputSource, JoinRule, Node, NodePhase, Run, RunPhase, Worker,
    WorkerPhase,
};
use crate::core::protocol::model::{Actor, ArtifactRef};
use intents::wake_envelope;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::sync::Notify;

pub struct Scheduler {
    scheduler_id: String,
    pub(super) default_controller_id: String,
    pub(super) api: Arc<CoreApi>,
}

impl Scheduler {
    pub fn new(
        scheduler_id: impl Into<String>,
        default_controller_id: impl Into<String>,
        api: Arc<CoreApi>,
    ) -> Self {
        Self {
            scheduler_id: scheduler_id.into(),
            default_controller_id: default_controller_id.into(),
            api,
        }
    }

    pub(super) fn actor(&self) -> Actor {
        Actor::scheduler(&self.scheduler_id)
    }

    /// Event-driven asynchronous watch loop with Lagged rescan recovery.
    pub async fn run_watch_loop(self: Arc<Self>, stop: Arc<Notify>) {
        let mut rx = self.api.subscribe();
        loop {
            tokio::select! {
                _ = stop.notified() => break,
                msg = rx.recv() => {
                    match msg {
                        Ok(ev) => {
                            let sched = Arc::clone(&self);
                            let run_id = ev.run_id;
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = sched.reconcile_run(&run_id, 32);
                            }).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let sched = Arc::clone(&self);
                            let _ = tokio::task::spawn_blocking(move || {
                                if let Ok(runs) = sched.api.list_runs(100) {
                                    for r in runs {
                                        if !r.status.phase.is_terminal() {
                                            let _ = sched.reconcile_run(&r.meta.id, 32);
                                        }
                                    }
                                }
                            }).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    pub fn reconcile_run(&self, run_id: &str, max_passes: usize) -> Result<usize> {
        let mut passes = 0;
        for _ in 0..max_passes {
            if !self.step_once(run_id)? {
                break;
            }
            passes += 1;
        }
        Ok(passes)
    }

    fn step_once(&self, run_id: &str) -> Result<bool> {
        let mut run = self.api.get_run(run_id)?;
        if run.status.phase.is_terminal() || run.spec.desired == DesiredRunState::Draft {
            return Ok(false);
        }
        if run.spec.desired != DesiredRunState::Running {
            return self.reconcile_pause_or_cancel(run);
        }
        let mut changed = false;
        if matches!(run.status.phase, RunPhase::Pending | RunPhase::Paused) {
            let rev = run.meta.revision;
            run.status.phase = RunPhase::Running;
            run = self.api.save_run(&self.actor(), &run, rev, "run_started")?;
            changed = true;
        }
        changed |= self.process_intents(run_id)?;
        changed |= self.promote_ready_nodes(&run)?;
        changed |= self.allocate_ready_workers(&run)?;
        changed |= self.reconcile_pod_feedback_and_stalls(&run.meta.id)?;
        changed |= self.join_waiting_parents(&run.meta.id)?;
        changed |= self.converge_nodes_and_run(&run.meta.id)?;
        Ok(changed)
    }

    fn reconcile_pod_feedback_and_stalls(&self, run_id: &str) -> Result<bool> {
        let pending_intents = self.api.list_pending_intents(run_id)?;
        let workers_with_intents: BTreeSet<&str> = pending_intents
            .iter()
            .map(|r| r.worker_id.as_str())
            .collect();
        let mut changed = false;

        for mut w in self.api.list_workers_by_run(run_id)? {
            if !w.spec.allocated
                || w.spec.desired != DesiredState::Running
                || w.spec.awaiting_children
                || w.status.phase != WorkerPhase::Running
            {
                continue;
            }
            let agents = self.api.list_agents_by_worker(&w.meta.id)?;
            if agents.is_empty() {
                continue;
            }

            // 1. Negative-feedback transition: wake merger when a merge or verifier gate was rejected
            if w.status.conflict_seq > w.spec.ack_conflict_seq {
                let diag: Vec<String> = w
                    .status
                    .merge_conflicts
                    .iter()
                    .map(|c| {
                        format!(
                            "{}->{} [{}]",
                            c.source_branch,
                            c.target_branch,
                            c.conflicting_paths.join("; ")
                        )
                    })
                    .collect();
                let target_idx = select_feedback_agent_idx(&w, &agents);
                let mut target = agents[target_idx].clone();
                let arev = target.meta.revision;
                let seq = target.spec.inbox.last().map(|m| m.seq + 1).unwrap_or(1);
                target.spec.inbox.push(wake_envelope(
                    seq,
                    "scheduler",
                    format!(
                        "merge/verifier rejected (reverted): {}. Fix on worktree or @mention author, then retry merge.",
                        diag.join(" | ")
                    ),
                ));
                target.spec.desired = DesiredState::Running;
                self.api.update_agent_spec(
                    &self.actor(),
                    &target.meta.id,
                    &target.spec,
                    arev,
                    "merge_feedback_wake",
                )?;

                let wrev = w.meta.revision;
                w.spec.ack_conflict_seq = w.status.conflict_seq;
                self.api.update_worker_spec(
                    &self.actor(),
                    &w.meta.id,
                    &w.spec,
                    wrev,
                    "ack_merge_conflict",
                )?;
                changed = true;
                continue;
            }

            // 2. Stall transition: all containers quiescent with zero unread mail/intents before sealing
            let Some(max_nudges) = w.spec.max_unsealed_idle_nudges else {
                continue;
            };
            if w.spec.pending_merge.is_some() || workers_with_intents.contains(w.meta.id.as_str()) {
                continue;
            }
            let any_ran = agents.iter().any(|a| a.status.delivered_seq > 0);
            let all_quiescent = agents.iter().all(|a| {
                a.status.phase.is_quiescent()
                    && a.spec.inbox.last().map_or(0, |m| m.seq) <= a.status.delivered_seq
            });
            if !any_ran || !all_quiescent {
                continue;
            }

            let wrev = w.meta.revision;
            if w.spec.idle_nudges_sent < max_nudges
                && !w.spec.pod_quota.is_exhausted_by(&w.status.used_quota)
            {
                let target_idx = select_feedback_agent_idx(&w, &agents);
                let mut target = agents[target_idx].clone();
                let arev = target.meta.revision;
                let seq = target.spec.inbox.last().map(|m| m.seq + 1).unwrap_or(1);
                target.spec.inbox.push(wake_envelope(
                    seq,
                    "scheduler",
                    "pod containers are idle but stage contract is not sealed yet; @mention peer or call merge(seal_pod=true) once outputs are ready.".into(),
                ));
                target.spec.desired = DesiredState::Running;
                self.api.update_agent_spec(
                    &self.actor(),
                    &target.meta.id,
                    &target.spec,
                    arev,
                    "stall_nudge_wake",
                )?;
                w.spec.idle_nudges_sent += 1;
                self.api.update_worker_spec(
                    &self.actor(),
                    &w.meta.id,
                    &w.spec,
                    wrev,
                    "record_stall_nudge",
                )?;
            } else {
                w.spec.desired = DesiredState::Stopped;
                self.api.update_worker_spec(
                    &self.actor(),
                    &w.meta.id,
                    &w.spec,
                    wrev,
                    "reclaim_stalled_pod",
                )?;
            }
            changed = true;
        }
        Ok(changed)
    }

    fn reconcile_pause_or_cancel(&self, mut run: Run) -> Result<bool> {
        let mut changed = false;
        if run.spec.desired == DesiredRunState::Cancelled {
            for mut w in self.api.list_workers_by_run(&run.meta.id)? {
                if w.spec.desired != DesiredState::Stopped {
                    let rev = w.meta.revision;
                    w.spec.desired = DesiredState::Stopped;
                    self.api.update_worker_spec(
                        &self.actor(),
                        &w.meta.id,
                        &w.spec,
                        rev,
                        "cancel_reclaim",
                    )?;
                    changed = true;
                }
            }
            let all_stopped = self
                .api
                .list_workers_by_run(&run.meta.id)?
                .iter()
                .all(|w| w.status.phase.is_terminal());
            if all_stopped {
                for mut n in self.api.list_nodes(&run.meta.id)? {
                    if !n.status.phase.is_terminal() {
                        let nrev = n.meta.revision;
                        n.status.phase = NodePhase::Cancelled;
                        self.api
                            .save_node(&self.actor(), &n, nrev, "node_cancelled")?;
                    }
                }
                let rrev = run.meta.revision;
                run.status.phase = RunPhase::Cancelled;
                self.api
                    .save_run(&self.actor(), &run, rrev, "run_cancelled")?;
                changed = true;
            }
        } else if run.status.phase != RunPhase::Paused {
            let rrev = run.meta.revision;
            run.status.phase = RunPhase::Paused;
            self.api.save_run(&self.actor(), &run, rrev, "run_paused")?;
            changed = true;
        }
        Ok(changed)
    }

    fn promote_ready_nodes(&self, run: &Run) -> Result<bool> {
        let nodes = self.api.list_nodes(&run.meta.id)?;
        let succeeded_outputs: BTreeMap<&str, &BTreeMap<String, ArtifactRef>> = nodes
            .iter()
            .filter(|n| n.status.phase == NodePhase::Succeeded)
            .map(|n| (n.meta.id.as_str(), &n.status.outputs))
            .collect();
        let pending_ids: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.status.phase == NodePhase::Pending
                    && (n.spec.start_gate.is_none() || n.status.gate_approved)
                    && n.spec
                        .dependencies
                        .iter()
                        .all(|d| succeeded_outputs.contains_key(d.as_str()))
            })
            .map(|(i, _)| i)
            .collect();
        if pending_ids.is_empty() {
            return Ok(false);
        }
        for idx in pending_ids {
            self.promote_single_node(run, &nodes[idx], &succeeded_outputs)?;
        }
        Ok(true)
    }

    fn promote_single_node(
        &self,
        run: &Run,
        node: &Node,
        upstream: &BTreeMap<&str, &BTreeMap<String, ArtifactRef>>,
    ) -> Result<()> {
        let mut frozen = BTreeMap::new();
        for (k, src) in &node.spec.inputs {
            let art = match src {
                InputSource::RunInput(rk) => run
                    .spec
                    .inputs
                    .get(rk)
                    .ok_or_else(|| crate::Error::invalid(format!("missing run input `{rk}`")))?,
                InputSource::NodeOutput { node_id, key } => upstream
                    .get(node_id.as_str())
                    .and_then(|m| m.get(key))
                    .ok_or_else(|| {
                        crate::Error::invalid(format!("missing upstream output `{node_id}.{key}`"))
                    })?,
                InputSource::Literal(a) => a,
            };
            frozen.insert(k.as_str().to_owned(), art.clone());
        }
        let id_map: BTreeMap<&str, String> = node
            .spec
            .root_workers
            .iter()
            .map(|w| {
                (
                    w.local_id.as_str(),
                    format!("{}:{}", node.meta.id, w.local_id),
                )
            })
            .collect();
        for tpl in &node.spec.root_workers {
            let deps = tpl
                .depends_on
                .iter()
                .filter_map(|d| {
                    id_map
                        .get(d.as_str())
                        .map(String::as_str)
                        .map(str::to_owned)
                })
                .collect();
            self.api.spawn_worker_pod(
                &self.actor(),
                &run.meta.id,
                &node.meta.id,
                None,
                None,
                tpl.clone(),
                deps,
                frozen.clone(),
                &self.default_controller_id,
            )?;
        }
        let mut next = node.clone();
        let nrev = next.meta.revision;
        next.status.phase = NodePhase::Running;
        next.status.frozen_inputs = Some(frozen);
        self.api
            .save_node(&self.actor(), &next, nrev, "node_promoted")?;
        Ok(())
    }

    fn allocate_ready_workers(&self, run: &Run) -> Result<bool> {
        let workers = self.api.list_workers_by_run(&run.meta.id)?;
        let mut active_pods = workers
            .iter()
            .filter(|w| {
                w.spec.allocated
                    && w.spec.desired == DesiredState::Running
                    && !w.spec.awaiting_children
                    && !w.status.phase.is_terminal()
            })
            .count();
        let worker_phases: BTreeMap<String, WorkerPhase> = workers
            .iter()
            .map(|w| (w.meta.id.as_str().to_owned(), w.status.phase))
            .collect();
        let done_outputs: BTreeMap<String, BTreeMap<String, ArtifactRef>> = workers
            .iter()
            .filter(|w| w.status.phase == WorkerPhase::Succeeded)
            .map(|w| (w.meta.id.as_str().to_owned(), w.status.outputs.clone()))
            .collect();
        let mut changed = false;
        for mut w in workers {
            if w.spec.allocated || w.spec.desired == DesiredState::Stopped {
                continue;
            }
            if w.spec.depends_on.iter().any(|d| {
                worker_phases
                    .get(d)
                    .is_some_and(|p| p.is_terminal() && *p != WorkerPhase::Succeeded)
            }) {
                let rev = w.meta.revision;
                w.spec.desired = DesiredState::Stopped;
                self.api.update_worker_spec(
                    &self.actor(),
                    &w.meta.id,
                    &w.spec,
                    rev,
                    "upstream_dependency_failed",
                )?;
                changed = true;
                continue;
            }
            if active_pods >= run.spec.max_parallel_pods {
                break;
            }
            if !w
                .spec
                .depends_on
                .iter()
                .all(|d| done_outputs.contains_key(d))
            {
                continue;
            }
            let rev = w.meta.revision;
            for dep_id in &w.spec.depends_on {
                if let Some(outs) = done_outputs.get(dep_id) {
                    for (k, v) in outs {
                        w.spec.inputs.insert(k.as_str().to_owned(), v.clone());
                    }
                }
            }
            w.spec.allocated = true;
            self.api.update_worker_spec(
                &self.actor(),
                &w.meta.id,
                &w.spec,
                rev,
                "worker_allocated",
            )?;
            self.wake_entry_agents(&w)?;
            active_pods += 1;
            changed = true;
        }
        Ok(changed)
    }

    fn join_waiting_parents(&self, run_id: &str) -> Result<bool> {
        let workers = self.api.list_workers_by_run(run_id)?;
        let waiting: Vec<String> = workers
            .iter()
            .filter(|w| w.spec.awaiting_children && !w.status.phase.is_terminal())
            .map(|w| w.meta.id.as_str().to_owned())
            .collect();
        let mut changed = false;
        for pid in waiting {
            let mut parent = self.api.get_worker(&pid)?;
            let children: Vec<&Worker> = workers
                .iter()
                .filter(|c| c.spec.parent_worker_id.as_deref() == Some(pid.as_str()))
                .collect();
            let Some(merged_outputs) = check_join(&children, parent.spec.child_join) else {
                if !children.is_empty() && children.iter().all(|c| c.status.phase.is_terminal()) {
                    let prev = parent.meta.revision;
                    parent.spec.awaiting_children = false;
                    let paid = children
                        .iter()
                        .find_map(|c| c.spec.parent_agent_id.as_deref())
                        .map(str::to_owned);
                    self.api.update_worker_spec(
                        &self.actor(),
                        &parent.meta.id,
                        &parent.spec,
                        prev,
                        "join_sub_workers_failed",
                    )?;
                    if let Some(paid) = paid {
                        let mut agent = self.api.get_agent(&paid)?;
                        let arev = agent.meta.revision;
                        let seq = agent.spec.inbox.last().map(|m| m.seq + 1).unwrap_or(1);
                        agent.spec.inbox.push(wake_envelope(
                            seq,
                            "scheduler",
                            "sub-workers terminated without satisfying join rule".into(),
                        ));
                        agent.spec.desired = DesiredState::Running;
                        self.api.update_agent_spec(
                            &self.actor(),
                            &agent.meta.id,
                            &agent.spec,
                            arev,
                            "resume_after_failed_join",
                        )?;
                    }
                    changed = true;
                }
                continue;
            };
            self.preempt_siblings(&children, "preempt_sibling")?;
            let out_count = merged_outputs.len();
            let prev = parent.meta.revision;
            parent.spec.awaiting_children = false;
            parent.spec.joined_outputs.extend(merged_outputs);
            let paid = children
                .iter()
                .find_map(|c| c.spec.parent_agent_id.as_deref())
                .map(str::to_owned);
            self.api.update_worker_spec(
                &self.actor(),
                &parent.meta.id,
                &parent.spec,
                prev,
                "join_sub_workers",
            )?;
            if let Some(paid) = paid {
                let mut agent = self.api.get_agent(&paid)?;
                let arev = agent.meta.revision;
                let seq = agent.spec.inbox.last().map(|m| m.seq + 1).unwrap_or(1);
                agent.spec.inbox.push(wake_envelope(
                    seq,
                    "scheduler",
                    format!("sub-workers joined ({out_count} outputs)"),
                ));
                agent.spec.desired = DesiredState::Running;
                self.api.update_agent_spec(
                    &self.actor(),
                    &agent.meta.id,
                    &agent.spec,
                    arev,
                    "resume_after_join",
                )?;
            }
            changed = true;
        }
        Ok(changed)
    }

    fn preempt_siblings(&self, siblings: &[&Worker], reason: &str) -> Result<()> {
        for sib in siblings {
            if !sib.status.phase.is_terminal() && sib.spec.desired != DesiredState::Stopped {
                let mut stop_w = self.api.get_worker(&sib.meta.id)?;
                let srev = stop_w.meta.revision;
                stop_w.spec.desired = DesiredState::Stopped;
                self.api.update_worker_spec(
                    &self.actor(),
                    &stop_w.meta.id,
                    &stop_w.spec,
                    srev,
                    reason,
                )?;
            }
        }
        Ok(())
    }

    fn wake_entry_agents(&self, worker: &Worker) -> Result<()> {
        let agents = self.api.list_agents_by_worker(&worker.meta.id)?;
        let entries: BTreeSet<&str> = worker
            .spec
            .routing
            .entry_agents
            .iter()
            .map(String::as_str)
            .collect();
        for (idx, mut agent) in agents.into_iter().enumerate() {
            let is_entry = if entries.is_empty() {
                idx == 0
            } else {
                entries.contains(agent.spec.name.as_str())
            };
            if is_entry {
                let arev = agent.meta.revision;
                agent.spec.desired = DesiredState::Running;
                agent.spec.inbox.push(wake_envelope(
                    1,
                    "scheduler",
                    worker.spec.goal.as_str().to_owned(),
                ));
                self.api.update_agent_spec(
                    &self.actor(),
                    &agent.meta.id,
                    &agent.spec,
                    arev,
                    "wake_entry_agent",
                )?;
            }
        }
        Ok(())
    }

    fn converge_nodes_and_run(&self, run_id: &str) -> Result<bool> {
        let workers = self.api.list_workers_by_run(run_id)?;
        let mut changed = false;
        for mut node in self.api.list_nodes(run_id)? {
            if node.status.phase != NodePhase::Running {
                continue;
            }
            let roots: Vec<&Worker> = workers
                .iter()
                .filter(|w| w.spec.node_id == node.meta.id && w.spec.parent_worker_id.is_none())
                .collect();
            if let Some(outputs) = check_join(&roots, node.spec.root_join)
                && node
                    .spec
                    .contract
                    .required_outputs
                    .iter()
                    .all(|k| outputs.contains_key(k))
            {
                self.preempt_siblings(&roots, "preempt_competitive")?;
                let nrev = node.meta.revision;
                node.status.outputs = outputs;
                node.status.phase = NodePhase::Succeeded;
                self.api
                    .save_node(&self.actor(), &node, nrev, "node_succeeded")?;
                changed = true;
                continue;
            }
            if !roots.is_empty() && roots.iter().all(|w| w.status.phase.is_terminal()) {
                let nrev = node.meta.revision;
                node.status.phase = NodePhase::Failed;
                node.status.failure_reason =
                    Some("root workers terminated without satisfying contract".into());
                self.api
                    .save_node(&self.actor(), &node, nrev, "node_failed")?;
                changed = true;
            }
        }
        let refreshed_nodes = self.api.list_nodes(run_id)?;
        let mut run = self.api.get_run(run_id)?;
        if !run.status.phase.is_terminal() {
            if refreshed_nodes
                .iter()
                .all(|n| n.status.phase == NodePhase::Succeeded)
            {
                let rrev = run.meta.revision;
                if let Some(outs) = resolve_run_outputs(&run, refreshed_nodes) {
                    run.status.outputs = outs;
                    run.status.phase = RunPhase::Succeeded;
                    self.api
                        .save_run(&self.actor(), &run, rrev, "run_succeeded")?;
                } else {
                    run.status.phase = RunPhase::Failed;
                    self.api.save_run(&self.actor(), &run, rrev, "run_failed")?;
                }
                changed = true;
            } else if refreshed_nodes
                .iter()
                .any(|n| n.status.phase == NodePhase::Failed)
            {
                let rrev = run.meta.revision;
                run.status.phase = RunPhase::Failed;
                self.api.save_run(&self.actor(), &run, rrev, "run_failed")?;
                changed = true;
            }
        }
        Ok(changed)
    }
}

fn resolve_run_outputs(run: &Run, nodes: Vec<Node>) -> Option<BTreeMap<String, ArtifactRef>> {
    if !run.spec.output_bindings.is_empty() {
        let by_id: BTreeMap<&str, &BTreeMap<String, ArtifactRef>> = nodes
            .iter()
            .map(|n| (n.meta.id.as_str(), &n.status.outputs))
            .collect();
        let mut mapped = BTreeMap::new();
        for (out_name, bind) in &run.spec.output_bindings {
            let art = by_id
                .get(bind.from_node.as_str())
                .and_then(|m| m.get(&bind.key))?;
            mapped.insert(out_name.as_str().to_owned(), art.clone());
        }
        return Some(mapped);
    }
    Some(
        nodes
            .into_iter()
            .last()
            .map(|n| n.status.outputs)
            .unwrap_or_default(),
    )
}

fn select_feedback_agent_idx(
    w: &Worker,
    agents: &[crate::core::protocol::entities::Agent],
) -> usize {
    if let Some(ref cid) = w.status.last_conflict_agent_id
        && let Some(pos) = agents.iter().position(|a| &a.meta.id == cid)
    {
        return pos;
    }
    if let Some(pos) = agents.iter().position(|a| {
        w.spec.routing.mergers.contains(&a.spec.name)
            || w.spec.routing.mergers.contains(&a.spec.role)
    }) {
        return pos;
    }
    0
}

fn check_join(workers: &[&Worker], rule: JoinRule) -> Option<BTreeMap<String, ArtifactRef>> {
    if workers.is_empty() {
        return None;
    }
    let succeeded: Vec<&&Worker> = workers
        .iter()
        .filter(|w| w.status.phase == WorkerPhase::Succeeded)
        .collect();
    let met = match rule {
        JoinRule::All => succeeded.len() == workers.len(),
        JoinRule::Any(k) => succeeded.len() >= (k.max(1) as usize),
    };
    if !met {
        return None;
    }
    let mut out = BTreeMap::new();
    for w in succeeded {
        for (k, v) in &w.status.outputs {
            out.insert(k.as_str().to_owned(), v.clone());
        }
    }
    Some(out)
}
