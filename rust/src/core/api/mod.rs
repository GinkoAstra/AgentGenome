//! API Server: Single Source of Truth enforcing `Spec` vs `Status` authority,
//! CAS revisions, idempotency, and broadcasting monotonic `DomainEvent`s.

pub(crate) mod teacher;
use crate::core::protocol::cri::{AgentSyncState, ContainerState};
use crate::core::protocol::entities::{
    Agent, AgentPhase, AgentSpec, AgentStatus, BranchSpec, DesiredRunState, DesiredState, JoinRule,
    Node, NodePhase, NodeSpec, NodeStatus, OutputBinding, Run, RunPhase, RunSpec, RunStatus,
    Worker, WorkerPhase, WorkerSpec, WorkerStatus, WorkerTemplate, WorkloadKind, default_scheduler,
};
use crate::core::protocol::graph::{GraphDefinition, RouteEdge};
use crate::core::protocol::model::{
    Actor, ArtifactRef, ObjectMeta, Role, Usage, new_id, now_rfc3339,
};
use crate::core::protocol::ports::{
    ArtifactStore, ControllerNode, NamespaceManager, StateRepository,
};
use crate::core::protocol::primitives::{
    DiffView, DomainEvent, IntentRecord, MemoryEntry, MemoryQuery, PrimitiveIntent,
};
use crate::core::protocol::{Error, Result};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::broadcast;

#[derive(Default)]
pub(crate) struct Submission {
    pub invocation: Option<super::protocol::entities::Invocation>,
    pub policy: crate::core::protocol::entities::WorkloadPolicy,
    pub parent_run_id: Option<String>,
    pub waiting_agent_id: Option<String>,
}

pub struct CoreApi {
    repo: Arc<dyn StateRepository>,
    artifacts: Arc<dyn ArtifactStore>,
    namespaces: Arc<dyn NamespaceManager>,
    watch_tx: broadcast::Sender<DomainEvent>,
}

impl CoreApi {
    pub fn new(
        repo: Arc<dyn StateRepository>,
        artifacts: Arc<dyn ArtifactStore>,
        namespaces: Arc<dyn NamespaceManager>,
    ) -> Self {
        let (watch_tx, _) = broadcast::channel(1024);
        Self {
            repo,
            artifacts,
            namespaces,
            watch_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DomainEvent> {
        self.watch_tx.subscribe()
    }

    pub fn namespaces(&self) -> &Arc<dyn NamespaceManager> {
        &self.namespaces
    }

    fn emit(
        &self,
        run_id: &str,
        node_id: Option<&str>,
        worker_id: Option<&str>,
        agent_id: Option<&str>,
        kind: &str,
        summary: &str,
    ) -> Result<DomainEvent> {
        let ev = self
            .repo
            .append_event(run_id, node_id, worker_id, agent_id, kind, summary)?;
        let _ = self.watch_tx.send(ev.clone());
        Ok(ev)
    }

    // ── Artifacts ───────────────────────────────────────────────────────────

    pub fn put_artifact(
        &self,
        _actor: &Actor,
        data: &[u8],
        media_type: &str,
    ) -> Result<ArtifactRef> {
        self.artifacts.put(data, media_type)
    }

    pub fn get_artifact(&self, _actor: &Actor, reference: &ArtifactRef) -> Result<Vec<u8>> {
        self.artifacts.get(reference)
    }

    // ── Runs & Seed Graph Creation ──────────────────────────────────────────

    pub fn create_run(
        &self,
        actor: &Actor,
        graph: GraphDefinition,
        inputs: BTreeMap<String, ArtifactRef>,
        request_id: &str,
    ) -> Result<Run> {
        self.create_run_with_desired(actor, graph, inputs, DesiredRunState::Running, request_id)
    }

    pub fn create_run_with_desired(
        &self,
        actor: &Actor,
        graph: GraphDefinition,
        inputs: BTreeMap<String, ArtifactRef>,
        desired: DesiredRunState,
        request_id: &str,
    ) -> Result<Run> {
        self.create_workload(
            actor,
            graph,
            inputs,
            desired,
            request_id,
            WorkloadKind::Run,
            default_scheduler(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_workload(
        &self,
        actor: &Actor,
        graph: GraphDefinition,
        inputs: BTreeMap<String, ArtifactRef>,
        desired: DesiredRunState,
        request_id: &str,
        workload_kind: WorkloadKind,
        scheduler_name: String,
    ) -> Result<Run> {
        self.submit(
            actor,
            graph,
            inputs,
            desired,
            request_id,
            workload_kind,
            scheduler_name,
            Submission::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn submit(
        &self,
        actor: &Actor,
        graph: GraphDefinition,
        inputs: BTreeMap<String, ArtifactRef>,
        desired: DesiredRunState,
        request_id: &str,
        workload_kind: WorkloadKind,
        scheduler_name: String,
        opts: Submission,
    ) -> Result<Run> {
        actor.require_spec_writer()?;
        opts.policy.validate()?;
        if scheduler_name.trim().is_empty() || request_id.trim().is_empty() {
            return Err(Error::invalid("scheduler_name and request_id are required"));
        }
        graph.validate()?;
        for art in inputs.values() {
            art.validate()?;
        }
        let run_id = new_id("run");
        let graph_title = graph.name;
        let mapped_outputs: BTreeMap<String, OutputBinding> = graph
            .output_bindings
            .into_iter()
            .map(|(out_k, b)| {
                (
                    out_k,
                    OutputBinding {
                        from_node: format!("{run_id}:{}", b.from_node),
                        key: b.key,
                    },
                )
            })
            .collect();
        let run = Run {
            meta: ObjectMeta::new(&run_id),
            spec: RunSpec {
                invocation: opts.invocation,
                policy: opts.policy,
                parent_run_id: opts.parent_run_id,
                waiting_agent_id: opts.waiting_agent_id,
                workload_kind,
                scheduler_name,
                edges: if graph.edges.is_empty() {
                    RouteEdge::from_dependencies(&graph.nodes)
                } else {
                    graph.edges
                },
                images: graph.images,
                layers: graph.layers,
                graph_name: graph_title.as_str().to_owned(),
                graph_alias: graph.alias,
                description: graph.description,
                global_quota: graph.quota,
                max_parallel_pods: graph.max_parallel_pods,
                inputs,
                output_bindings: mapped_outputs,
                desired,
            },
            status: RunStatus {
                phase: RunPhase::Pending,
                remaining_quota: graph.quota,
                used_quota: Usage::default(),
                outputs: BTreeMap::new(),
                event_seq: 0,
            },
        };
        let nodes = build_seed_nodes(&run_id, graph.nodes);
        let (saved, event) = self.repo.create_run_once(request_id, &run, &nodes)?;
        if saved.spec.workload_kind != run.spec.workload_kind
            || saved.spec.scheduler_name != run.spec.scheduler_name
            || saved.spec.invocation != run.spec.invocation
            || saved.spec.policy != run.spec.policy
            || saved.spec.parent_run_id != run.spec.parent_run_id
            || saved.spec.waiting_agent_id != run.spec.waiting_agent_id
        {
            return Err(Error::new(
                crate::core::protocol::ErrorCode::IdempotencyConflict,
                "request already used by a different workload",
            ));
        }
        if let Some(event) = event {
            let _ = self.watch_tx.send(event);
        }
        Ok(saved)
    }

    pub fn get_run(&self, run_id: &str) -> Result<Run> {
        self.repo.get_run(run_id)
    }

    pub fn list_runs(&self, limit: usize) -> Result<Vec<Run>> {
        self.repo.list_runs(limit)
    }

    pub fn set_run_desired(
        &self,
        actor: &Actor,
        run_id: &str,
        desired: DesiredRunState,
        expected_revision: u64,
    ) -> Result<Run> {
        self.set_run_desired_with_inputs(actor, run_id, desired, None, expected_revision)
    }

    pub fn set_run_desired_with_inputs(
        &self,
        actor: &Actor,
        run_id: &str,
        desired: DesiredRunState,
        inputs: Option<BTreeMap<String, ArtifactRef>>,
        expected_revision: u64,
    ) -> Result<Run> {
        actor.require_spec_writer()?;
        let mut run = self.repo.get_run(run_id)?;
        if run.spec.invocation.is_some() {
            return Err(Error::unauthorized(
                "only the scheduler may activate an invocation",
            ));
        }
        if let Some(new_inputs) = inputs {
            for art in new_inputs.values() {
                art.validate()?;
            }
            run.spec.inputs.extend(new_inputs);
        }
        run.spec.desired = desired;
        let updated = self.repo.update_run(&run, expected_revision)?;
        self.emit(
            run_id,
            None,
            None,
            None,
            "run_desired_changed",
            &format!("{desired:?}"),
        )?;
        Ok(updated)
    }

    pub(crate) fn decide_invocation(
        &self,
        actor: &Actor,
        mut child: Run,
        desired: DesiredRunState,
    ) -> Result<()> {
        if actor.role != Role::Scheduler
            || child.spec.invocation.is_none()
            || child.spec.desired != DesiredRunState::Draft
            || !matches!(
                desired,
                DesiredRunState::Running | DesiredRunState::Cancelled
            )
        {
            return Err(Error::unauthorized("invalid invocation decision"));
        }
        child.spec.desired = desired;
        if desired == DesiredRunState::Cancelled {
            child.spec.waiting_agent_id = None;
        }
        self.repo.update_run(&child, child.meta.revision)?;
        self.emit(
            &child.meta.id,
            None,
            None,
            None,
            "invocation_decided",
            &format!("{desired:?}"),
        )?;
        Ok(())
    }

    pub fn gate_ready(run: &Run, n: &Node, nodes: &[Node]) -> bool {
        run.spec.desired == DesiredRunState::Running
            && !run.status.phase.is_terminal()
            && !n.status.phase.is_terminal()
            && !n.status.gate_approved
            && n.spec.dependencies.iter().all(|id| {
                nodes
                    .iter()
                    .any(|p| p.meta.id == *id && p.status.phase == NodePhase::Succeeded)
            })
            && run
                .spec
                .edges
                .iter()
                .filter(|e| {
                    matches!(
                        e.when,
                        None | Some(super::protocol::entities::BriefStatus::Ok)
                    ) && e.to.contains(&n.spec.name)
                })
                .all(|e| {
                    e.from.iter().all(|name| {
                        nodes
                            .iter()
                            .any(|p| p.spec.name == *name && p.status.phase == NodePhase::Succeeded)
                    })
                })
    }

    pub fn approve_node_gate(
        &self,
        actor: &Actor,
        node_id: &str,
        expected_revision: u64,
    ) -> Result<Node> {
        let node = self.prepare_gate(actor, node_id, expected_revision)?;
        let updated = self.repo.update_node(&node, expected_revision)?;
        self.emit(
            &updated.spec.run_id,
            Some(node_id),
            None,
            None,
            "node_gate_approved",
            &updated.spec.name,
        )?;
        Ok(updated)
    }
    fn prepare_gate(&self, actor: &Actor, node_id: &str, expected_revision: u64) -> Result<Node> {
        if actor.role != Role::Publisher {
            return Err(Error::unauthorized(
                "only publisher may approve a human gate",
            ));
        }
        let mut node = self.repo.get_node(node_id)?;
        if node.spec.start_gate.is_none()
            && !node
                .status
                .brief
                .as_ref()
                .is_some_and(|b| b.status == super::protocol::entities::BriefStatus::Blocked)
        {
            return Err(Error::invalid("node has no human start_gate"));
        }
        // A revised container can be Idle just before the controller and scheduler
        // publish its accepted outputs. Never approve until those dependencies commit.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !Self::gate_ready(
            &self.get_run(&node.spec.run_id)?,
            &node,
            &self.list_nodes(&node.spec.run_id)?,
        ) {
            if !node
                .status
                .brief
                .as_ref()
                .is_some_and(|b| b.status == super::protocol::entities::BriefStatus::Revise)
                || std::time::Instant::now() >= deadline
            {
                return Err(Error::invalid("gate not ready"));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            node = self.repo.get_node(node_id)?;
            if node.meta.revision != expected_revision {
                return Err(Error::conflict(
                    node_id,
                    expected_revision,
                    node.meta.revision,
                ));
            }
        }
        if node.meta.revision != expected_revision {
            return Err(Error::conflict(
                node_id,
                expected_revision,
                node.meta.revision,
            ));
        }
        node.status.gate_approved = true;
        Ok(node)
    }
    // ── Read Queries & Diff ─────────────────────────────────────────────────

    pub fn list_nodes(&self, run_id: &str) -> Result<Vec<Node>> {
        self.repo.list_nodes(run_id)
    }

    pub fn get_node(&self, node_id: &str) -> Result<Node> {
        self.repo.get_node(node_id)
    }

    pub fn list_workers_by_run(&self, run_id: &str) -> Result<Vec<Worker>> {
        self.repo.list_workers_by_run(run_id)
    }

    pub fn list_workers_by_node(&self, node_id: &str) -> Result<Vec<Worker>> {
        self.repo.list_workers_by_node(node_id)
    }

    pub fn get_worker(&self, worker_id: &str) -> Result<Worker> {
        self.repo.get_worker(worker_id)
    }

    pub fn list_agents_by_worker(&self, worker_id: &str) -> Result<Vec<Agent>> {
        self.repo.list_agents_by_worker(worker_id)
    }

    pub fn get_agent(&self, agent_id: &str) -> Result<Agent> {
        self.repo.get_agent(agent_id)
    }

    pub fn diff_branches(
        &self,
        worker_id: &str,
        base_ref: &str,
        head_ref: &str,
    ) -> Result<DiffView> {
        let worker = self.repo.get_worker(worker_id)?;
        let Some(ns_dir) = &worker.status.namespace_dir else {
            return Err(Error::invalid(
                "worker pod namespace is not initialized yet",
            ));
        };
        self.namespaces
            .diff(Path::new(ns_dir), worker_id, base_ref, head_ref)
    }

    pub fn watch_events(
        &self,
        run_id: Option<&str>,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<DomainEvent>> {
        self.repo.watch_events(run_id, after_seq, limit)
    }

    pub fn recent_run_events(&self, run_id: &str, limit: usize) -> Result<Vec<DomainEvent>> {
        self.repo.recent_run_events(run_id, limit)
    }

    pub fn record_tool_audit(
        &self,
        run_id: &str,
        node_id: Option<&str>,
        worker_id: Option<&str>,
        agent_id: Option<&str>,
        kind: &str,
        summary: &str,
    ) -> Result<()> {
        self.emit(run_id, node_id, worker_id, agent_id, kind, summary)
            .map(|_| ())
    }

    // ── Agent Intents & Memory Index ────────────────────────────────────────

    pub fn submit_intent(&self, actor: &Actor, intent: PrimitiveIntent) -> Result<IntentRecord> {
        let worker_id = match &intent {
            PrimitiveIntent::Fork { worker_id, .. }
            | PrimitiveIntent::Merge { worker_id, .. }
            | PrimitiveIntent::Mention { worker_id, .. }
            | PrimitiveIntent::Expand { worker_id, .. } => worker_id.as_str(),
        };
        let worker = self.repo.get_worker(worker_id)?;
        if actor.role == Role::Agent && actor.worker_id.as_deref() != Some(worker_id) {
            return Err(Error::unauthorized(
                "agent cannot submit intent to foreign worker pod",
            ));
        }
        let record = IntentRecord {
            intent_id: new_id("intent"),
            run_id: worker.spec.run_id.clone(),
            node_id: worker.spec.node_id.clone(),
            worker_id: worker_id.to_string(),
            intent,
            applied: false,
            rejected_reason: None,
            created_at: now_rfc3339(),
        };
        self.repo.append_intent(&record)?;
        self.emit(
            &record.run_id,
            Some(&record.node_id),
            Some(&record.worker_id),
            actor.agent_id.as_deref(),
            "intent_submitted",
            &record.intent_id,
        )?;
        Ok(record)
    }

    pub fn put_memory(&self, _actor: &Actor, entry: MemoryEntry) -> Result<MemoryEntry> {
        self.repo.put_memory(&entry)?;
        Ok(entry)
    }

    pub fn query_memory(&self, query: &MemoryQuery) -> Result<Vec<MemoryEntry>> {
        self.repo.query_memory(query)
    }

    // ── Scheduler Spec Transitions & Controller Status Transitions ──────────

    pub fn list_pending_intents(&self, run_id: &str) -> Result<Vec<IntentRecord>> {
        self.repo.list_pending_intents(run_id)
    }

    pub fn resolve_intent(
        &self,
        actor: &Actor,
        intent_id: &str,
        rejected: Option<&str>,
    ) -> Result<()> {
        actor.require_spec_writer()?;
        self.repo.mark_intent_resolved(intent_id, rejected)
    }

    pub fn save_run(
        &self,
        actor: &Actor,
        run: &Run,
        expected_rev: u64,
        reason: &str,
    ) -> Result<Run> {
        actor.require_spec_writer()?;
        if run.spec.invocation.is_some()
            || self.repo.get_run(&run.meta.id)?.spec.invocation.is_some()
        {
            return Err(Error::unauthorized(
                "invocation is managed by the scheduler",
            ));
        }
        let updated = self.repo.update_run(run, expected_rev)?;
        self.emit(&updated.meta.id, None, None, None, "run_updated", reason)?;
        Ok(updated)
    }

    pub fn save_node(
        &self,
        actor: &Actor,
        node: &Node,
        expected_rev: u64,
        reason: &str,
    ) -> Result<Node> {
        actor.require_spec_writer()?;
        let updated = self.repo.update_node(node, expected_rev)?;
        self.emit(
            &updated.spec.run_id,
            Some(&updated.meta.id),
            None,
            None,
            "node_updated",
            reason,
        )?;
        Ok(updated)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_worker_pod(
        &self,
        actor: &Actor,
        run_id: &str,
        node_id: &str,
        parent_worker_id: Option<String>,
        parent_agent_id: Option<String>,
        tpl: WorkerTemplate,
        resolved_deps: Vec<String>,
        inputs: BTreeMap<String, ArtifactRef>,
        controller_id: &str,
    ) -> Result<Worker> {
        actor.require_spec_writer()?;
        let (worker, agents) = build_pod(
            run_id,
            node_id,
            parent_worker_id,
            parent_agent_id,
            tpl,
            resolved_deps,
            inputs,
            controller_id,
            &now_rfc3339(),
        );
        self.repo.create_worker(&worker, &agents)?;
        self.emit(
            run_id,
            Some(node_id),
            Some(&worker.meta.id),
            None,
            "worker_spawned",
            &worker.spec.goal,
        )?;
        Ok(worker)
    }

    pub fn update_worker_spec(
        &self,
        actor: &Actor,
        worker_id: &str,
        spec: &WorkerSpec,
        expected_rev: u64,
        reason: &str,
    ) -> Result<Worker> {
        actor.require_spec_writer()?;
        let former = self.repo.get_worker(worker_id)?.spec.controller_id;
        let updated = self
            .repo
            .update_worker_spec(worker_id, spec, expected_rev)?;
        if former != updated.spec.controller_id {
            self.emit(
                &updated.spec.run_id,
                Some(&updated.spec.node_id),
                Some(worker_id),
                None,
                "worker_unassigned",
                &former,
            )?;
        }
        self.emit(
            &updated.spec.run_id,
            Some(&updated.spec.node_id),
            Some(&updated.meta.id),
            None,
            "worker_spec_updated",
            reason,
        )?;
        Ok(updated)
    }

    pub fn update_agent_spec(
        &self,
        actor: &Actor,
        agent_id: &str,
        spec: &AgentSpec,
        expected_rev: u64,
        reason: &str,
    ) -> Result<Agent> {
        actor.require_spec_writer()?;
        validate_agent_binding(&self.repo.get_agent(agent_id)?, spec)?;
        let updated = self.repo.update_agent_spec(agent_id, spec, expected_rev)?;
        self.emit(
            &updated.spec.run_id,
            Some(&updated.spec.node_id),
            Some(&updated.spec.worker_id),
            Some(&updated.meta.id),
            "agent_spec_updated",
            reason,
        )?;
        Ok(updated)
    }

    pub fn report_worker_status(
        &self,
        actor: &Actor,
        worker_id: &str,
        status: &WorkerStatus,
        clear_pending_merge: bool,
        expected_rev: u64,
    ) -> Result<Worker> {
        actor.require_status_writer()?;
        let updated =
            self.repo
                .update_worker_status(worker_id, status, clear_pending_merge, expected_rev)?;
        self.emit(
            &updated.spec.run_id,
            Some(&updated.spec.node_id),
            Some(&updated.meta.id),
            None,
            "worker_status_reported",
            &format!("{:?}", updated.status.phase),
        )?;
        Ok(updated)
    }

    pub fn list_assigned_workers(&self, id: &str) -> Result<(u64, Vec<Worker>)> {
        self.repo.list_workers_by_controller(id)
    }

    pub fn apply_schedule(
        &self,
        actor: &Actor,
        snap: &crate::core::scheduler::RunSnapshot,
        patches: &[crate::core::scheduler::SpecPatch],
        limit: usize,
    ) -> Result<()> {
        use crate::core::scheduler::SpecPatch::*;
        if actor.role != Role::Scheduler {
            return Err(Error::unauthorized("scheduler only"));
        }
        let id = &snap.run.meta.id;
        for patch in patches {
            let scoped = match patch {
                Run(r, _) => {
                    // Plugins propose transitions. Only the API can accept a terminal projection.
                    let permitted = match r.status.phase {
                        RunPhase::Succeeded => {
                            snap.run.status.phase == RunPhase::Running
                                && !snap.nodes.is_empty()
                                && snap
                                    .nodes
                                    .iter()
                                    .all(|n| n.status.phase == NodePhase::Succeeded)
                                && r.status.outputs.values().all(|art| {
                                    snap.nodes
                                        .iter()
                                        .any(|n| n.status.outputs.values().any(|v| v == art))
                                })
                        }
                        RunPhase::Failed => {
                            snap.nodes
                                .iter()
                                .any(|n| n.status.phase == NodePhase::Failed)
                                || patches.iter().any(
                                    |p| matches!(p,Node(n,_) if n.status.phase==NodePhase::Failed),
                                )
                                || snap
                                    .nodes
                                    .iter()
                                    .all(|n| n.status.phase == NodePhase::Succeeded)
                        }
                        RunPhase::Cancelled => {
                            snap.run.spec.desired == DesiredRunState::Cancelled
                                && snap.workers.iter().all(|w| w.status.phase.is_terminal())
                        }
                        RunPhase::Paused => snap.run.spec.desired == DesiredRunState::Paused,
                        RunPhase::Running => snap.run.spec.desired == DesiredRunState::Running,
                        RunPhase::Pending => false,
                    };
                    if !permitted {
                        return Err(Error::invalid("unsubstantiated run transition"));
                    }
                    r.meta.id == *id
                }
                Node(n, _) => {
                    if let Some(b) = &n.status.brief {
                        b.validate()?;
                    }
                    if n.status.phase == NodePhase::Succeeded {
                        let previous = snap
                            .nodes
                            .iter()
                            .find(|x| x.meta.id == n.meta.id)
                            .ok_or_else(|| Error::invalid("foreign node"))?;
                        let roots: Vec<_> = snap.roots(previous).collect();
                        let accepted=roots.iter().filter(|w|{
                            if w.status.phase==WorkerPhase::Succeeded{return w.spec.allocated && w.status.namespace_dir.is_some();}
                            if w.spec.pending_merge.is_some() || previous.spec.contract.verifier.is_some() || !w.spec.allocated{return false;}
                            let mut live=snap.agents_for(w).filter(|a|a.spec.desired==super::protocol::entities::DesiredState::Running).peekable();
                            live.peek().is_some() && live.all(|a|a.status.sync.as_ref().is_some_and(|st|{
                               if !matches!(st.state,ContainerState::Idle|ContainerState::Exited) ||
                                  a.spec.pending_input.as_ref().is_none_or(|input|input.seq!=st.input_seq){return false;}
                               st.last_exit.as_ref().is_some_and(|exit|exit.code==0 &&
                                    (exit.output.brief.status==super::protocol::entities::BriefStatus::Ok ||
                                      (exit.output.brief.status==super::protocol::entities::BriefStatus::Blocked && previous.status.gate_approved)))
                            }))
                        }).count();
                        let min = match previous.spec.root_join {
                            JoinRule::All => roots.len(),
                            JoinRule::Any(k) => k.max(1) as usize,
                        };
                        if previous.status.phase != NodePhase::Running
                            || min == 0
                            || accepted < min
                            || !previous
                                .spec
                                .contract
                                .required_outputs
                                .iter()
                                .all(|k| n.status.outputs.contains_key(k))
                        {
                            return Err(Error::invalid("no accepted root evidence"));
                        }
                    }
                    n.spec.run_id == *id && snap.nodes.iter().any(|x| x.meta.id == n.meta.id)
                }
                Spawn(w, agents) => {
                    if w.status.phase != WorkerPhase::Pending
                        || w.status.namespace_dir.is_some()
                        || !w.status.outputs.is_empty()
                        || w.status.candidate.is_some()
                        || w.status.checking_heads.is_some()
                        || w.spec.completed.is_some()
                        || w.spec.decision.is_some()
                        || w.spec.allocated
                        || agents.is_empty()
                        || agents.iter().any(|a| {
                            a.status.phase != AgentPhase::Waiting
                                || a.status.sync.is_some()
                                || a.status.delivered_seq != 0
                                || !a.status.turns.is_empty()
                                || a.status.session_ref.is_some()
                        })
                    {
                        return Err(Error::invalid("spawn requires pristine status"));
                    }
                    w.spec.run_id == *id
                        && snap.nodes.iter().any(|n| n.meta.id == w.spec.node_id)
                        && agents
                            .iter()
                            .all(|a| a.spec.worker_id == w.meta.id && a.spec.run_id == *id)
                }
                Worker(w, _) => {
                    if w.spec.completed.is_some() && !snap.nodes.iter().any(|n|n.meta.id==w.spec.node_id && n.status.phase==NodePhase::Succeeded)
                       && !patches.iter().any(|p|matches!(p,Node(n,_) if n.meta.id==w.spec.node_id && n.status.phase==NodePhase::Succeeded)){
                       return Err(Error::invalid("unapproved worker completion"));
                    }
                    if let Some(decision) = w.spec.decision
                        && w.spec.pending_merge.is_some()
                        && snap
                            .workers
                            .iter()
                            .find(|x| x.meta.id == w.meta.id)
                            .and_then(|x| x.status.candidate.as_ref())
                            .is_none_or(|v| v.error.is_none() != decision)
                    {
                        return Err(Error::invalid("no matching candidate"));
                    }
                    w.spec.run_id == *id && snap.workers.iter().any(|x| x.meta.id == w.meta.id)
                }
                Agent(a, _) | StopContainer(a) => {
                    if let Some(old) = snap.agents.iter().find(|x| x.meta.id == a.meta.id) {
                        validate_agent_binding(old, &a.spec)?;
                    }
                    if a.spec.service_endpoint.is_some()
                        && (snap.run.spec.workload_kind != WorkloadKind::Daemon
                            || a.spec.service_endpoint != snap.run.spec.policy.endpoint)
                    {
                        return Err(Error::invalid("service binding differs from deployment"));
                    }
                    if let Some(v) = &a.spec.pending_input {
                        v.brief.validate()?;
                    }
                    a.spec.run_id == *id
                        && snap
                            .agents
                            .iter()
                            .any(|x| x.meta.id == a.meta.id && x.spec.worker_id == a.spec.worker_id)
                }
                Resolve(i, _) => snap.intents.iter().any(|x| x.intent_id == *i),
                Memory(m) => m.run_id == *id,
            };
            if !scoped {
                return Err(Error::unauthorized("cross-run schedule"));
            }
        }
        for ev in self.repo.apply_schedule(snap, patches, limit)? {
            let _ = self.watch_tx.send(ev);
        }
        Ok(())
    }
    pub fn count_active_containers(&self) -> Result<usize> {
        self.repo.count_active_containers()
    }

    pub fn record_controller_heartbeat(
        &self,
        id: &str,
        labels: BTreeMap<String, String>,
        active_sessions: Vec<String>,
    ) -> Result<()> {
        if id.trim().is_empty() {
            return Err(Error::invalid("empty controller ID"));
        }
        self.repo.record_controller_heartbeat(&ControllerNode {
            controller_id: id.to_owned(),
            labels,
            active_sessions,
            last_heartbeat_ms: chrono::Utc::now().timestamp_millis(),
        })
    }

    pub fn list_healthy_controllers(&self, stale_ms: i64) -> Result<Vec<ControllerNode>> {
        if stale_ms < 0 {
            return Err(Error::invalid("negative heartbeat window"));
        }
        self.repo.healthy_controllers(
            chrono::Utc::now()
                .timestamp_millis()
                .saturating_sub(stale_ms),
        )
    }

    pub fn watch_controller_specs(&self, id: &str, since_seq: u64) -> SpecWatchStream {
        SpecWatchStream {
            controller_id: id.into(),
            since_seq,
            repo: self.repo.clone(),
            rx: self.subscribe(),
        }
    }

    pub fn sync_agent_state(
        &self,
        actor: &Actor,
        agent_id: &str,
        sync: &AgentSyncState,
        expected_rev: u64,
    ) -> Result<Agent> {
        use ContainerState::*;
        actor.require_status_writer()?;
        if let Some(exit) = &sync.last_exit {
            exit.output.brief.validate()?;
            for art in exit
                .output
                .artifacts
                .values()
                .chain(&exit.metrics.events_ref)
            {
                art.validate()?;
            }
        }
        // A container has the stable Agent ID. A completed sequence is immutable.
        let active = matches!(sync.state, Created | Running);
        if !active && sync.last_exit.is_none() {
            return Err(Error::invalid("completed turn requires an exit receipt"));
        }
        let mut retries = 0;
        loop {
            let mut agent = self.repo.get_agent(agent_id)?;
            if self
                .repo
                .get_worker(&agent.spec.worker_id)?
                .spec
                .controller_id
                != actor.actor_id
            {
                return Err(Error::unauthorized("unassigned controller"));
            }
            if expected_rev > agent.meta.revision {
                return Err(Error::conflict(agent_id, expected_rev, agent.meta.revision));
            }
            let mut charged = false;
            if let Some(prev) = &agent.status.sync {
                if sync.input_seq < prev.input_seq || sync == prev {
                    return Ok(agent);
                }
                if sync.input_seq == prev.input_seq {
                    if sync.state_since_ms < prev.state_since_ms
                        || matches!(prev.state, Exited | Stopped | Failed | Timeout)
                        || (prev.state == Idle && sync.state != Stopped)
                        || (prev.state == Running && sync.state == Created)
                    {
                        return Ok(agent);
                    }
                    charged = prev.state == Idle && prev.last_exit.is_some();
                } else if matches!(prev.state, Exited | Stopped | Failed | Timeout) {
                    return Err(Error::invalid("cannot reactivate terminal container"));
                }
            }
            let status = &mut agent.status;
            let mut summary = format!("{:?}", sync.state);
            if let Some(exit) = sync.last_exit.as_ref().filter(|_| !active) {
                if !charged {
                    status.usage.accumulate(&exit.metrics.usage);
                }
                summary = serde_json::to_string(&exit.output.brief)
                    .map_err(|e| Error::invalid(e.to_string()))?;
                status.last_summary = Some(exit.output.brief.summary.clone());
                status.last_error = exit.reason.clone();
            }
            status.phase = match sync.state {
                Created => AgentPhase::Starting,
                Running => AgentPhase::Active,
                Idle => AgentPhase::Idle,
                Exited | Stopped => AgentPhase::Stopped,
                Failed | Timeout => AgentPhase::Failed,
            };
            status.delivered_seq = sync.input_seq;
            status.session_ref = sync.session_id.clone();
            status.sync = Some(sync.clone());
            match self
                .repo
                .sync_status_event(&actor.actor_id, &agent, &summary)
            {
                Ok((saved, ev)) => {
                    let _ = self.watch_tx.send(ev);
                    return Ok(saved);
                }
                Err(e)
                    if e.code == crate::core::protocol::ErrorCode::RevisionConflict
                        && retries < 8 =>
                {
                    retries += 1
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn report_agent_status(
        &self,
        actor: &Actor,
        agent_id: &str,
        status: &AgentStatus,
        expected_rev: u64,
    ) -> Result<Agent> {
        actor.require_status_writer()?;
        if status.sync.is_some() || self.repo.get_agent(agent_id)?.status.sync.is_some() {
            return Err(Error::invalid("use sync_agent_state for agentd containers"));
        }
        let updated = self
            .repo
            .update_agent_status(agent_id, status, expected_rev)?;
        self.emit(
            &updated.spec.run_id,
            Some(&updated.spec.node_id),
            Some(&updated.spec.worker_id),
            Some(&updated.meta.id),
            "agent_status_reported",
            &format!("{:?}", updated.status.phase),
        )?;
        Ok(updated)
    }
}

/// The broadcast is only a wakeup. Replay the committed log in sequence order
/// so a late subscription or out-of-order notifications cannot lose a patch.
pub struct SpecWatchStream {
    controller_id: String,
    since_seq: u64,
    repo: Arc<dyn StateRepository>,
    rx: broadcast::Receiver<DomainEvent>,
}

pub struct SpecUpdate {
    pub version: u64,
    /// Replace the entire local assignment only when true.
    pub snapshot: bool,
    pub workers: Vec<Worker>,
}

impl SpecWatchStream {
    fn relist(&mut self) -> Result<SpecUpdate> {
        let (version, workers) = self.repo.list_workers_by_controller(&self.controller_id)?;
        self.since_seq = version;
        Ok(SpecUpdate {
            version,
            snapshot: true,
            workers,
        })
    }
    pub async fn recv(&mut self) -> Result<SpecUpdate> {
        loop {
            let events = self.repo.watch_events(None, self.since_seq, 128)?;
            if events.is_empty() {
                match self.rx.recv().await {
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        return self.relist();
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(Error::internal("controller watch closed"));
                    }
                }
            }
            let mut updates = BTreeMap::new();
            let mut seq = self.since_seq;
            for ev in events {
                seq = ev.seq;
                if ev.kind == "worker_unassigned" && ev.summary == self.controller_id {
                    return self.relist();
                }
                if matches!(
                    ev.kind.as_str(),
                    "worker_spawned" | "worker_spec_updated" | "agent_spec_updated"
                ) && let Some(id) = ev.worker_id
                {
                    let worker = self.repo.get_worker(&id)?;
                    if worker.spec.controller_id == self.controller_id {
                        updates.insert(id, worker);
                    }
                }
            }
            self.since_seq = seq;
            if !updates.is_empty() {
                return Ok(SpecUpdate {
                    version: seq,
                    snapshot: false,
                    workers: updates.into_values().collect(),
                });
            }
        }
    }
}

fn validate_agent_binding(previous: &Agent, next: &AgentSpec) -> Result<()> {
    let old = &previous.spec;
    if (old.initial_input.is_some() || previous.status.sync.is_some())
        && (old.initial_input != next.initial_input
            || old.relation != next.relation
            || old.keep_alive != next.keep_alive
            || old.service_endpoint != next.service_endpoint)
    {
        return Err(Error::invalid(
            "running agent routes and lifecycle are fixed until redeployment",
        ));
    }
    Ok(())
}

fn build_seed_nodes(
    run_id: &str,
    node_defs: Vec<crate::core::protocol::graph::NodeDefinition>,
) -> Vec<Node> {
    let mut nodes = Vec::with_capacity(node_defs.len());
    let name_to_id: BTreeMap<String, String> = node_defs
        .iter()
        .map(|n| (n.name.as_str().to_owned(), format!("{run_id}:{}", n.name)))
        .collect();
    for nd in node_defs {
        let nid = name_to_id[&nd.name].as_str().to_owned();
        let deps = nd
            .dependencies
            .iter()
            .filter_map(|d| name_to_id.get(d).map(|s| s.as_str().to_owned()))
            .collect();
        let mapped_inputs = nd
            .inputs
            .into_iter()
            .map(|(k, src)| {
                let mapped = match src {
                    crate::core::protocol::entities::InputSource::NodeOutput { node_id, key } => {
                        let target = name_to_id
                            .get(&node_id)
                            .map(|s| s.as_str().to_owned())
                            .unwrap_or(node_id);
                        crate::core::protocol::entities::InputSource::NodeOutput {
                            node_id: target,
                            key,
                        }
                    }
                    other => other,
                };
                (k, mapped)
            })
            .collect();
        nodes.push(Node {
            meta: ObjectMeta::new(nid),
            spec: NodeSpec {
                run_id: run_id.to_owned(),
                name: nd.name,
                alias: nd.alias,
                dependencies: deps,
                inputs: mapped_inputs,
                contract: nd.contract,
                start_gate: nd.start_gate,
                root_workers: nd.workers,
                root_join: nd.join_rule,
                desired: DesiredState::Running,
            },
            status: NodeStatus {
                brief_refs: Default::default(),
                epoch: 0,
                rounds: Default::default(),
                brief: None,
                phase: NodePhase::Pending,
                gate_approved: false,
                frozen_inputs: None,
                outputs: BTreeMap::new(),
                failure_reason: None,
            },
        });
    }
    nodes
}

fn build_initial_agent(
    run_id: &str,
    node_id: &str,
    worker_id: &str,
    at: crate::core::protocol::entities::AgentTemplate,
    stamp: &str,
) -> Agent {
    let aid = format!("{worker_id}:{}", at.name);
    Agent {
        meta: meta_for(&aid, stamp),
        spec: AgentSpec {
            service_endpoint: None,
            relation: None,
            pending_input: None,
            initial_input: None,
            keep_alive: false,
            resumed_children: Default::default(),
            run_id: run_id.to_owned(),
            node_id: node_id.to_owned(),
            worker_id: worker_id.to_owned(),
            name: at.name,
            alias: at.alias,
            role: at.role,
            backend_ref: at.backend_ref,
            agent_ref: at.agent_ref,
            model: at.model,
            reasoning_effort: at.reasoning_effort,
            session_mode: at.session_mode,
            instructions: at.instructions,
            mount_branch: at.mount_branch,
            host_tools: at.host_tools,
            granted_tools: at.granted_tools,
            write_paths: at.write_paths,
            io_inputs: at.io_inputs,
            io_outputs: at.io_outputs,
            teacher_queue: Default::default(),
            teacher_undelivered: vec![],
            teacher_unconfirmed: vec![],
            inbox: Vec::new(),
            desired: DesiredState::Stopped,
        },
        status: AgentStatus {
            sync: None,
            phase: AgentPhase::Waiting,
            worktree_path: None,
            session_ref: None,
            pid: None,
            delivered_seq: 0,
            usage: Usage::default(),
            turns: Vec::new(),
            last_summary: None,
            last_error: None,
        },
    }
}

fn meta_for(id: &str, stamp: &str) -> ObjectMeta {
    ObjectMeta {
        id: id.into(),
        revision: 1,
        created_at: stamp.into(),
        updated_at: stamp.into(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_pod(
    run_id: &str,
    node_id: &str,
    parent_worker_id: Option<String>,
    parent_agent_id: Option<String>,
    tpl: WorkerTemplate,
    resolved_deps: Vec<String>,
    inputs: BTreeMap<String, ArtifactRef>,
    controller_id: &str,
    stamp: &str,
) -> (Worker, Vec<Agent>) {
    let worker_id = format!("{node_id}:{}", tpl.local_id);
    let mut branches = BTreeMap::new();
    branches.insert(
        "main".to_string(),
        BranchSpec {
            name: "main".to_string(),
            base_rev: "HEAD".to_string(),
            owner_agent_id: None,
        },
    );
    for a in &tpl.agents {
        if a.mount_branch != "main" {
            branches
                .entry(a.mount_branch.as_str().to_owned())
                .or_insert_with(|| BranchSpec {
                    name: a.mount_branch.as_str().to_owned(),
                    base_rev: "main".to_string(),
                    owner_agent_id: Some(format!("{worker_id}:{}", a.name)),
                });
        }
    }
    let worker = Worker {
        meta: meta_for(&worker_id, stamp),
        spec: WorkerSpec {
            controller_lost: false,
            epoch: 0,
            volumes: vec![],
            check: None,
            decision: None,
            completed: None,
            quota_warned: false,
            run_id: run_id.to_string(),
            node_id: node_id.to_string(),
            local_id: tpl.local_id,
            alias: tpl.alias,
            goal: tpl.goal,
            parent_worker_id,
            parent_agent_id,
            depends_on: resolved_deps,
            child_join: JoinRule::All,
            inputs,
            mounts: tpl.mounts,
            pod_quota: tpl.quota,
            remaining_quota: tpl.quota,
            permissions: tpl.permissions,
            routing: tpl.routing,
            branches,
            pending_merge: None,
            ack_conflict_seq: 0,
            idle_nudges_sent: 0,
            max_unsealed_idle_nudges: tpl.max_unsealed_idle_nudges,
            allocated: false,
            awaiting_children: false,
            joined_outputs: BTreeMap::new(),
            controller_id: controller_id.to_string(),
            desired: DesiredState::Running,
        },
        status: WorkerStatus {
            checking_heads: None,
            candidate: None,
            phase: WorkerPhase::Pending,
            namespace_dir: None,
            main_head_rev: String::new(),
            branch_heads: BTreeMap::new(),
            merge_conflicts: Vec::new(),
            conflict_seq: 0,
            last_conflict_agent_id: None,
            used_quota: Usage::default(),
            outputs: BTreeMap::new(),
            failure_reason: None,
        },
    };
    let agents: Vec<Agent> = tpl
        .agents
        .into_iter()
        .map(|at| build_initial_agent(run_id, node_id, &worker_id, at, stamp))
        .collect();

    (worker, agents)
}

/// Process-scoped HMAC-SHA256. Only the controller and the local API share this key.
pub fn invocation_token(run: &str, worker: &str, agent: &str) -> String {
    use sha2::{Digest, Sha256};
    static KEY: std::sync::OnceLock<[u8; 16]> = std::sync::OnceLock::new();
    let key = KEY.get_or_init(|| *uuid::Uuid::new_v4().as_bytes());
    let subject = format!("scoped|{run}|{worker}|{agent}");
    let mut inner = [0x36u8; 64];
    let mut outer = [0x5cu8; 64];
    for (i, b) in key.iter().enumerate() {
        inner[i] ^= b;
        outer[i] ^= b;
    }
    let digest = Sha256::new()
        .chain_update(inner)
        .chain_update(subject.as_bytes())
        .finalize();
    let mac = Sha256::new()
        .chain_update(outer)
        .chain_update(digest)
        .finalize();
    format!("{subject}|{mac:x}")
}
