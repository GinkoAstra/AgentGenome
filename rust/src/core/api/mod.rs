//! API Server: Single Source of Truth enforcing `Spec` vs `Status` authority,
//! CAS revisions, idempotency, and broadcasting monotonic `DomainEvent`s.

use crate::core::protocol::entities::{
    Agent, AgentPhase, AgentSpec, AgentStatus, BranchSpec, DesiredRunState, DesiredState, JoinRule,
    Node, NodePhase, NodeSpec, NodeStatus, OutputBinding, Run, RunPhase, RunSpec, RunStatus,
    Worker, WorkerPhase, WorkerSpec, WorkerStatus, WorkerTemplate,
};
use crate::core::protocol::graph::GraphDefinition;
use crate::core::protocol::model::{
    Actor, ArtifactRef, ObjectMeta, Role, Usage, new_id, now_rfc3339,
};
use crate::core::protocol::ports::{ArtifactStore, NamespaceManager, StateRepository};
use crate::core::protocol::primitives::{
    DiffView, DomainEvent, IntentRecord, MemoryEntry, MemoryQuery, PrimitiveIntent,
};
use crate::core::protocol::{Error, Result};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::broadcast;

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
        actor.require_spec_writer()?;
        if let Some(cached) = self.repo.get_idempotency(request_id)? {
            return serde_json::from_str(&cached)
                .map_err(|e| Error::internal(format!("cached run decode: {e}")));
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
        self.repo.create_run(&run, &nodes)?;
        self.emit(&run_id, None, None, None, "run_created", &graph_title)?;
        if let Ok(raw) = serde_json::to_string(&run) {
            let _ = self.repo.put_idempotency(request_id, &raw);
        }
        Ok(run)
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

    pub fn approve_node_gate(
        &self,
        actor: &Actor,
        node_id: &str,
        expected_revision: u64,
    ) -> Result<Node> {
        if actor.role != Role::Publisher {
            return Err(Error::unauthorized(
                "only publisher may approve a human gate",
            ));
        }
        let mut node = self.repo.get_node(node_id)?;
        if node.spec.start_gate.is_none() {
            return Err(Error::invalid("node has no human start_gate"));
        }
        node.status.gate_approved = true;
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
            meta: ObjectMeta::new(&worker_id),
            spec: WorkerSpec {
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
            .map(|at| build_initial_agent(run_id, node_id, &worker_id, at))
            .collect();
        self.repo.create_worker(&worker, &agents)?;
        self.emit(
            run_id,
            Some(node_id),
            Some(&worker_id),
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
        let updated = self
            .repo
            .update_worker_spec(worker_id, spec, expected_rev)?;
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

    pub fn report_agent_status(
        &self,
        actor: &Actor,
        agent_id: &str,
        status: &AgentStatus,
        expected_rev: u64,
    ) -> Result<Agent> {
        actor.require_status_writer()?;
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
) -> Agent {
    let aid = format!("{worker_id}:{}", at.name);
    Agent {
        meta: ObjectMeta::new(aid),
        spec: AgentSpec {
            run_id: run_id.to_owned(),
            node_id: node_id.to_owned(),
            worker_id: worker_id.to_owned(),
            name: at.name,
            alias: at.alias,
            role: at.role,
            backend_ref: at.backend_ref,
            agent_ref: at.agent_ref,
            model: at.model,
            instructions: at.instructions,
            mount_branch: at.mount_branch,
            host_tools: at.host_tools,
            granted_tools: at.granted_tools,
            write_paths: at.write_paths,
            io_inputs: at.io_inputs,
            io_outputs: at.io_outputs,
            inbox: Vec::new(),
            desired: DesiredState::Stopped,
        },
        status: AgentStatus {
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
