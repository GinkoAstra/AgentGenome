//! `Controller (Kubelet)`: watches `Worker (Pod)` Specs on `CoreApi`, manages Pod
//! Namespaces / Git Worktrees, drives `AgentRuntime (CRI)` containers, and reports `Status`.

pub mod namespace;

pub use namespace::{GitNamespaceManager, LocalWorktreeMaterializer};

use crate::core::api::CoreApi;
use crate::core::protocol::cri::{AgentRuntime, ContainerHandle, ContainerStartSpec, TurnInput};
use crate::core::protocol::entities::{
    Agent, AgentPhase, AgentStatus, DesiredState, MergeConflict, PendingMergeSpec, TurnRecord,
    Worker, WorkerPhase,
};
use crate::core::protocol::model::{Actor, ArtifactRef, Usage, new_id, now_rfc3339, now_unix_ms};
use crate::core::protocol::ports::{MergeOutcome, WorkspaceMaterializer};
use crate::core::protocol::primitives::{
    AgentBootstrapBundle, MailEnvelope, MemoryEntry, MemoryQuery,
};
use crate::core::protocol::{Error, ErrorCode, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct PodController {
    controller_id: String,
    api: Arc<CoreApi>,
    runtimes: BTreeMap<String, Arc<dyn AgentRuntime>>,
    tool_endpoint: Option<String>,
}

impl PodController {
    pub fn new(
        controller_id: impl Into<String>,
        api: Arc<CoreApi>,
        runtimes: BTreeMap<String, Arc<dyn AgentRuntime>>,
        tool_endpoint: Option<String>,
    ) -> Self {
        Self {
            controller_id: controller_id.into(),
            api,
            runtimes,
            tool_endpoint,
        }
    }

    fn actor(&self) -> Actor {
        Actor::controller(&self.controller_id)
    }

    fn verify_pod_contract(&self, worker: &Worker, pod_dir: &Path) -> Result<Option<String>> {
        let shared = pod_dir.join("shared");
        for agent in self.api.list_agents_by_worker(&worker.meta.id)? {
            for out_rel in &agent.spec.io_outputs {
                let f = shared.join(out_rel);
                let ok = std::fs::metadata(&f).is_ok_and(|m| m.is_file() && m.len() > 0);
                if !ok {
                    return Ok(Some(format!(
                        "agent `{}` missing or empty declared io.output `{out_rel}`",
                        agent.spec.name
                    )));
                }
            }
        }
        let node = self.api.get_node(&worker.spec.node_id)?;
        let Some(ref vpath) = node.spec.contract.verifier else {
            return Ok(None);
        };
        let script = shared.join(".genome").join(vpath);
        if !script.is_file() {
            return Ok(Some(format!(
                "declared verifier `{vpath}` not found in pod"
            )));
        }
        let timeout_secs = worker.spec.pod_quota.max_wall_secs.clamp(1, 120);
        run_verifier_with_timeout(&script, &shared, pod_dir, vpath, timeout_secs)
    }

    fn materialize_verified_outputs(
        &self,
        worker: &Worker,
        target_wt: &Path,
        declared_outputs: &BTreeMap<String, ArtifactRef>,
        output_files: &BTreeMap<String, String>,
        seal_pod: bool,
    ) -> Result<std::result::Result<BTreeMap<String, ArtifactRef>, String>> {
        let mut pod_io_digests = std::collections::BTreeSet::new();
        let mut has_pod_io_outputs = false;
        if seal_pod {
            for agent in self.api.list_agents_by_worker(&worker.meta.id)? {
                for out_rel in &agent.spec.io_outputs {
                    has_pod_io_outputs = true;
                    let (bytes, media) =
                        match LocalWorktreeMaterializer.read_output(target_wt, out_rel) {
                            Ok(pair) => pair,
                            Err(e) => {
                                return Ok(Err(format!(
                                    "cannot read declared io.output `{out_rel}`: {}",
                                    e.message
                                )));
                            }
                        };
                    let verified_art = self.api.put_artifact(&self.actor(), &bytes, &media)?;
                    pod_io_digests.insert(verified_art.sha256);
                }
            }
        }

        let mut resolved = BTreeMap::new();
        for (out_key, art) in declared_outputs {
            if output_files.contains_key(out_key) {
                continue;
            }
            if let Err(e) = art.validate() {
                return Ok(Err(format!(
                    "invalid declared artifact for `{out_key}`: {}",
                    e.message
                )));
            }
            if let Err(e) = self.api.get_artifact(&self.actor(), art) {
                return Ok(Err(format!(
                    "declared artifact `{}` for `{out_key}` missing in store: {}",
                    art.id, e.message
                )));
            }
            if target_wt.join(out_key).is_file() {
                let (bytes, media) = match LocalWorktreeMaterializer.read_output(target_wt, out_key)
                {
                    Ok(pair) => pair,
                    Err(e) => {
                        return Ok(Err(format!(
                            "cannot verify workspace output `{out_key}`: {}",
                            e.message
                        )));
                    }
                };
                let actual = self.api.put_artifact(&self.actor(), &bytes, &media)?;
                if actual.sha256 != art.sha256 {
                    return Ok(Err(format!(
                        "declared artifact for `{out_key}` ({}) does not match verified workspace file ({})",
                        art.sha256, actual.sha256
                    )));
                }
            } else if seal_pod && has_pod_io_outputs && !pod_io_digests.contains(&art.sha256) {
                return Ok(Err(format!(
                    "declared artifact for `{out_key}` ({}) does not match any verified pod io.output in workspace",
                    art.sha256
                )));
            }
            resolved.insert(out_key.clone(), art.clone());
        }
        for (out_key, rel_path) in output_files {
            let (bytes, media) = match LocalWorktreeMaterializer.read_output(target_wt, rel_path) {
                Ok(pair) => pair,
                Err(e) => {
                    return Ok(Err(format!(
                        "missing or invalid output_files.`{out_key}` (`{rel_path}`): {}",
                        e.message
                    )));
                }
            };
            let art = self.api.put_artifact(&self.actor(), &bytes, &media)?;
            resolved.insert(out_key.clone(), art);
        }
        Ok(Ok(resolved))
    }

    pub fn reconcile_run(&self, run_id: &str) -> Result<usize> {
        let mut touched = 0;
        for worker in self.api.list_workers_by_run(run_id)? {
            if worker.spec.controller_id != self.controller_id {
                continue;
            }
            if worker.status.phase.is_terminal() && worker.spec.desired == DesiredState::Stopped {
                continue;
            }
            if self.reconcile_pod(worker)? {
                touched += 1;
            }
        }
        Ok(touched)
    }

    pub fn reconcile_pod(&self, worker: Worker) -> Result<bool> {
        if worker.spec.desired == DesiredState::Stopped {
            return self.drain_pod(worker);
        }
        if !worker.spec.allocated || worker.status.phase.is_terminal() {
            return Ok(false);
        }
        let Some((mut worker, pod_dir)) = self.ensure_pod_ready(worker)? else {
            return Ok(true);
        };
        if let Some(pm) = worker.spec.pending_merge.take() {
            self.execute_pending_merge(worker, &pod_dir, pm)?;
            return Ok(true);
        }
        self.reconcile_pod_containers(worker, &pod_dir)
    }

    fn drain_pod(&self, mut worker: Worker) -> Result<bool> {
        let mut all_stopped = true;
        for agent in self.api.list_agents_by_worker(&worker.meta.id)? {
            all_stopped &= self.stop_agent_container(agent)?;
        }
        if all_stopped && !worker.status.phase.is_terminal() {
            let rev = worker.meta.revision;
            worker.status.phase = WorkerPhase::Stopped;
            self.api.report_worker_status(
                &self.actor(),
                &worker.meta.id,
                &worker.status,
                false,
                rev,
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Initializes Pod workspace, syncs branches, and aligns `Waiting` / `Running` phase + `joined_outputs`.
    fn ensure_pod_ready(&self, mut worker: Worker) -> Result<Option<(Worker, PathBuf)>> {
        let rev = worker.meta.revision;
        if worker.status.namespace_dir.is_none() {
            let mut raw_inputs = BTreeMap::new();
            for (k, art) in &worker.spec.inputs {
                raw_inputs.insert(
                    k.as_str().to_owned(),
                    self.api.get_artifact(&self.actor(), art)?,
                );
            }
            let mut raw_mounts = BTreeMap::new();
            for (rel, art) in &worker.spec.mounts {
                raw_mounts.insert(
                    rel.as_str().to_owned(),
                    self.api.get_artifact(&self.actor(), art)?,
                );
            }
            let (dir, head) =
                self.api
                    .namespaces()
                    .init_pod(&worker.meta.id, &raw_inputs, &raw_mounts)?;
            worker.status.namespace_dir = Some(dir.to_string_lossy().to_string());
            worker
                .status
                .branch_heads
                .insert("main".into(), head.as_str().to_owned());
            worker.status.main_head_rev = head;
            worker.status.phase = target_active_phase(&worker);
            let updated = self.api.report_worker_status(
                &self.actor(),
                &worker.meta.id,
                &worker.status,
                false,
                rev,
            )?;
            let _ = self.reconcile_pod(updated)?;
            return Ok(None);
        }
        let pod_dir = PathBuf::from(worker.status.namespace_dir.as_deref().unwrap_or_default());
        let mut dirty = sync_pod_spec_into_status(&self.api, &pod_dir, &mut worker)?;
        let expected_phase = target_active_phase(&worker);
        if worker.status.phase != expected_phase {
            worker.status.phase = expected_phase;
            dirty = true;
        }
        if dirty {
            let updated = self.api.report_worker_status(
                &self.actor(),
                &worker.meta.id,
                &worker.status,
                false,
                rev,
            )?;
            let _ = self.reconcile_pod(updated)?;
            return Ok(None);
        }
        Ok(Some((worker, pod_dir)))
    }

    fn execute_pending_merge(
        &self,
        mut worker: Worker,
        pod_dir: &Path,
        pm: PendingMergeSpec,
    ) -> Result<()> {
        let rev = worker.meta.revision;
        let outcome = self.api.namespaces().merge_branch(
            pod_dir,
            &pm.source_branch,
            &pm.target_branch,
            &pm.expected_main_rev,
            &pm.summary,
        );
        match outcome {
            Ok(MergeOutcome::Merged {
                prev_head_rev,
                new_head_rev,
            }) => {
                let target_wt = GitNamespaceManager::worktree_dir(pod_dir, &pm.target_branch);
                let gate_res =
                    (|| -> Result<std::result::Result<BTreeMap<String, ArtifactRef>, String>> {
                        if pm.seal_pod && pm.target_branch != "main" {
                            return Ok(Err(
                                "seal_pod=true requires target_branch to be `main`".into()
                            ));
                        }
                        if !pm.seal_pod && (!pm.outputs.is_empty() || !pm.output_files.is_empty()) {
                            return Ok(Err(
                                "outputs/output_files can only be published when seal_pod=true"
                                    .into(),
                            ));
                        }
                        if pm.seal_pod
                            && let Some(reason) = self.verify_pod_contract(&worker, pod_dir)?
                        {
                            return Ok(Err(reason));
                        }
                        self.materialize_verified_outputs(
                            &worker,
                            &target_wt,
                            &pm.outputs,
                            &pm.output_files,
                            pm.seal_pod,
                        )
                    })();
                let sealed_gate = match gate_res {
                    Ok(g) => g,
                    Err(err) => {
                        let _ = self.api.namespaces().revert_worktree(
                            pod_dir,
                            &pm.target_branch,
                            &prev_head_rev,
                        );
                        return Err(err);
                    }
                };
                match sealed_gate {
                    Err(reason) => {
                        let _ = self.api.namespaces().revert_worktree(
                            pod_dir,
                            &pm.target_branch,
                            &prev_head_rev,
                        );
                        worker.status.merge_conflicts = vec![MergeConflict {
                            source_branch: pm.source_branch,
                            target_branch: pm.target_branch,
                            conflicting_paths: vec![format!("VERIFIER_FAILED: {reason}")],
                        }];
                        worker.status.conflict_seq = worker.status.conflict_seq.saturating_add(1);
                        worker.status.last_conflict_agent_id = Some(pm.from_agent_id);
                    }
                    Ok(verified_outputs) => {
                        if pm.target_branch == "main" {
                            worker.status.main_head_rev = new_head_rev.as_str().to_owned();
                        }
                        worker
                            .status
                            .branch_heads
                            .insert(pm.target_branch.as_str().to_owned(), new_head_rev);
                        worker.status.merge_conflicts.clear();
                        worker.status.outputs.extend(verified_outputs);
                        if pm.seal_pod {
                            worker.status.phase = WorkerPhase::Succeeded;
                        }
                        let _ = self.api.put_memory(
                            &self.actor(),
                            MemoryEntry {
                                memory_id: new_id("mem"),
                                run_id: worker.spec.run_id.as_str().to_owned(),
                                node_id: worker.spec.node_id.as_str().to_owned(),
                                worker_id: Some(worker.meta.id.as_str().to_owned()),
                                agent_id: None,
                                branch: Some(pm.target_branch),
                                tag: "pod_merged".into(),
                                summary: pm.summary,
                                content_ref: None,
                                created_at: now_rfc3339(),
                            },
                        );
                    }
                }
            }
            Ok(MergeOutcome::Conflicted(conflict)) => {
                worker.status.merge_conflicts = vec![conflict];
                worker.status.conflict_seq = worker.status.conflict_seq.saturating_add(1);
                worker.status.last_conflict_agent_id = Some(pm.from_agent_id);
            }
            Err(err) if err.code == ErrorCode::RevisionConflict => {
                worker.status.merge_conflicts = vec![MergeConflict {
                    source_branch: pm.source_branch,
                    target_branch: pm.target_branch,
                    conflicting_paths: vec![format!("HEAD_MOVED: {}", err.message)],
                }];
                worker.status.conflict_seq = worker.status.conflict_seq.saturating_add(1);
                worker.status.last_conflict_agent_id = Some(pm.from_agent_id);
            }
            Err(err) => {
                worker.status.phase = WorkerPhase::Failed;
                worker.status.failure_reason = Some(err.message);
            }
        }
        self.api
            .report_worker_status(&self.actor(), &worker.meta.id, &worker.status, true, rev)?;
        Ok(())
    }

    fn reconcile_pod_containers(&self, mut worker: Worker, pod_dir: &Path) -> Result<bool> {
        let agents = self.api.list_agents_by_worker(&worker.meta.id)?;
        let peers: Vec<String> = agents
            .iter()
            .map(|a| a.spec.name.as_str().to_owned())
            .collect();
        let mut total_usage = Usage::default();
        let mut any_failed = None;
        for agent in agents {
            let latest = self.reconcile_agent(&worker, pod_dir, &peers, agent)?;
            total_usage.accumulate(&latest.status.usage);
            if latest.status.phase == AgentPhase::Failed {
                any_failed = Some(
                    latest
                        .status
                        .last_error
                        .unwrap_or_else(|| "agent failed".into()),
                );
            }
        }
        if any_failed.is_none() && worker.spec.pod_quota.is_exhausted_by(&total_usage) {
            for agent in self.api.list_agents_by_worker(&worker.meta.id)? {
                let _ = self.stop_agent_container(agent)?;
            }
            any_failed = Some("pod quota exhausted".into());
        }
        let mut changed = false;
        if worker.status.used_quota != total_usage {
            worker.status.used_quota = total_usage;
            changed = true;
        }
        if let Some(err) = any_failed
            && !worker.status.phase.is_terminal()
        {
            worker.status.phase = WorkerPhase::Failed;
            worker.status.failure_reason = Some(err);
            changed = true;
        }
        if changed {
            let rev = worker.meta.revision;
            self.api.report_worker_status(
                &self.actor(),
                &worker.meta.id,
                &worker.status,
                false,
                rev,
            )?;
        }
        Ok(changed)
    }

    fn stop_agent_container(&self, mut agent: Agent) -> Result<bool> {
        if agent.status.phase.is_stopped() {
            return Ok(true);
        }
        let Some(rt) = self.runtimes.get(&agent.spec.backend_ref) else {
            return Ok(true);
        };
        let handle = ContainerHandle {
            agent_id: agent.meta.id.as_str().to_owned(),
            backend_ref: agent.spec.backend_ref.as_str().to_owned(),
            worktree_path: agent
                .status
                .worktree_path
                .as_deref()
                .unwrap_or_default()
                .to_owned(),
            session_ref: agent.status.session_ref.as_deref().map(str::to_owned),
            pid: agent.status.pid,
        };
        let _ = rt.stop(&handle, &format!("stop:{}", agent.meta.id));
        let obs = rt.observe(&handle)?;
        let rev = agent.meta.revision;
        agent.status.phase = obs.phase;
        let updated =
            self.api
                .report_agent_status(&self.actor(), &agent.meta.id, &agent.status, rev)?;
        Ok(updated.status.phase.is_stopped())
    }

    fn reconcile_agent(
        &self,
        worker: &Worker,
        pod_dir: &Path,
        peers: &[String],
        mut agent: Agent,
    ) -> Result<Agent> {
        if agent.spec.desired == DesiredState::Stopped {
            if !agent.status.phase.is_stopped() {
                let aid = agent.meta.id.as_str().to_owned();
                let _ = self.stop_agent_container(agent)?;
                return self.api.get_agent(&aid);
            }
            return Ok(agent);
        }
        let rt = self.runtimes.get(&agent.spec.backend_ref).ok_or_else(|| {
            Error::new(
                ErrorCode::CapabilityUnsupported,
                format!("no runtime registered for `{}`", agent.spec.backend_ref),
            )
        })?;
        let (wt_path, _) = self.api.namespaces().ensure_branch(
            pod_dir,
            &agent.spec.mount_branch,
            &worker.status.main_head_rev,
        )?;
        if let Some(missing) = missing_agent_input(&wt_path, &agent.spec.io_inputs) {
            let rev = agent.meta.revision;
            agent.status.phase = AgentPhase::Failed;
            agent.status.last_error = Some(format!("missing required io.input `{missing}`"));
            return self
                .api
                .report_agent_status(&self.actor(), &agent.meta.id, &agent.status, rev);
        }
        let start_spec = self.build_start_spec(worker, &agent, &wt_path, peers)?;
        let mut handle = rt.start(&start_spec)?;
        handle.session_ref = agent.status.session_ref.clone();
        let prev_delivered_seq = agent.status.delivered_seq;
        let (mut agent, delivered_seq, failed_deliver) =
            self.deliver_pending_mail_spec_first(rt.as_ref(), &handle, &start_spec, agent)?;
        if failed_deliver {
            return Ok(agent);
        }
        handle.session_ref = agent.status.session_ref.clone();
        let mut obs = rt.observe(&handle)?;
        let wall_limit_ms = worker.spec.pod_quota.max_wall_secs.saturating_mul(1_000);
        let wall_timed_out = wall_limit_ms > 0
            && matches!(obs.phase, AgentPhase::Starting | AgentPhase::Active)
            && agent
                .status
                .turns
                .iter()
                .rev()
                .find(|t| t.delivery_seq == delivered_seq)
                .and_then(|t| t.started_at_ms)
                .is_some_and(|start_ms| now_unix_ms().saturating_sub(start_ms) > wall_limit_ms);
        if wall_timed_out {
            let _ = rt.stop(&handle, &format!("wall_timeout:{}", agent.meta.id));
            let _ = self.api.namespaces().revert_worktree(
                pod_dir,
                &agent.spec.mount_branch,
                &worker.status.main_head_rev,
            );
            obs.phase = AgentPhase::Failed;
            obs.pid = None;
            obs.error = Some(format!(
                "wall_time quota exceeded ({}s)",
                worker.spec.pod_quota.max_wall_secs
            ));
        }
        let turn_just_finished = !wall_timed_out
            && !matches!(
                obs.phase,
                AgentPhase::Waiting | AgentPhase::Starting | AgentPhase::Active
            )
            && (delivered_seq > prev_delivered_seq
                || matches!(
                    agent.status.phase,
                    AgentPhase::Starting | AgentPhase::Active
                ));
        if obs.phase == AgentPhase::Unknown {
            let _ = self.api.namespaces().revert_worktree(
                pod_dir,
                &agent.spec.mount_branch,
                &worker.status.main_head_rev,
            );
            obs.phase = AgentPhase::Failed;
            if obs.error.is_none() {
                obs.error =
                    Some("container exited with unclosed tool call (ToolEffectUnknown)".into());
            }
        } else if turn_just_finished {
            if let Some(violated) = check_write_sandbox(
                self.api.namespaces().as_ref(),
                pod_dir,
                &agent.spec.mount_branch,
                &worker.status.main_head_rev,
                &agent.spec.write_paths,
            )? {
                let _ = self.api.namespaces().revert_worktree(
                    pod_dir,
                    &agent.spec.mount_branch,
                    &worker.status.main_head_rev,
                );
                obs.phase = AgentPhase::Failed;
                obs.error = Some(format!("sandbox write_paths violation: `{violated}`"));
            } else if agent.spec.mount_branch != "main" {
                let _ = self
                    .api
                    .namespaces()
                    .sync_branch_head(pod_dir, &agent.spec.mount_branch);
            }
        }

        let mut next_turns = agent.status.turns.clone();
        if let Some(turn_rec) = next_turns
            .iter_mut()
            .find(|t| t.delivery_seq == delivered_seq)
        {
            turn_rec.phase = obs.phase;
            turn_rec.usage = obs.usage;
            turn_rec.summary = obs.summary.clone();
            turn_rec.error = obs.error.clone();
            if !matches!(
                obs.phase,
                AgentPhase::Waiting | AgentPhase::Starting | AgentPhase::Active
            ) && turn_rec.events_ref.is_none()
                && let Some(ref jsonl) = obs.events_jsonl
                && !jsonl.trim().is_empty()
            {
                turn_rec.events_ref = Some(self.api.put_artifact(
                    &self.actor(),
                    jsonl.as_bytes(),
                    "application/x-ndjson",
                )?);
            }
        }
        let total_usage = if next_turns.is_empty() {
            obs.usage
        } else {
            let mut acc = Usage::default();
            for t in &next_turns {
                acc.accumulate(&t.usage);
            }
            acc
        };

        let next_status = AgentStatus {
            phase: obs.phase,
            worktree_path: Some(handle.worktree_path),
            session_ref: obs.session_ref.or_else(|| agent.status.session_ref.clone()),
            pid: obs.pid,
            delivered_seq,
            usage: total_usage,
            turns: next_turns,
            last_summary: obs.summary,
            last_error: obs.error,
        };
        if next_status == agent.status {
            return Ok(agent);
        }
        let rev = agent.meta.revision;
        agent.status = next_status;
        self.api
            .report_agent_status(&self.actor(), &agent.meta.id, &agent.status, rev)
    }

    fn deliver_pending_mail_spec_first(
        &self,
        rt: &dyn AgentRuntime,
        handle: &ContainerHandle,
        start_spec: &ContainerStartSpec,
        mut agent: Agent,
    ) -> Result<(Agent, u64, bool)> {
        let delivered_seq = agent.status.delivered_seq;
        if matches!(
            agent.status.phase,
            AgentPhase::Starting | AgentPhase::Active
        ) {
            return Ok((agent, delivered_seq, false));
        }
        let pending: Vec<MailEnvelope> = agent
            .spec
            .inbox
            .iter()
            .filter(|m| m.seq > delivered_seq)
            .cloned()
            .collect();
        if pending.is_empty() {
            return Ok((agent, delivered_seq, false));
        }
        let max_seq = pending.iter().map(|m| m.seq).max().unwrap_or(delivered_seq);
        let rendered_prompt = render_turn_prompt(start_spec, &agent.spec.backend_ref, &pending);

        // Spec-first: freeze `input_ref` into `CoreApi` ArtifactStore & commit `Starting` + `delivered_seq`
        // BEFORE dispatching the OS process via `rt.deliver`!
        if agent.status.turns.iter().all(|t| t.delivery_seq != max_seq) {
            let input_ref = self.api.put_artifact(
                &self.actor(),
                rendered_prompt.as_bytes(),
                "text/markdown",
            )?;
            agent.status.turns.push(TurnRecord {
                delivery_seq: max_seq,
                phase: AgentPhase::Starting,
                input_ref,
                started_at_ms: Some(now_unix_ms()),
                events_ref: None,
                usage: Usage::default(),
                summary: None,
                error: None,
            });
            agent.status.phase = AgentPhase::Starting;
            agent.status.delivered_seq = max_seq;
            agent.status.worktree_path = Some(handle.worktree_path.clone());
            let rev = agent.meta.revision;
            agent =
                self.api
                    .report_agent_status(&self.actor(), &agent.meta.id, &agent.status, rev)?;
        }

        match rt.deliver(
            handle,
            &TurnInput {
                delivery_seq: max_seq,
                messages: pending,
                rendered_prompt,
                session_ref: agent.status.session_ref.clone(),
            },
        ) {
            Ok(receipt) if receipt.accepted => Ok((agent, max_seq, false)),
            Ok(_) => Ok((agent, delivered_seq, false)),
            Err(err) if err.code == ErrorCode::Busy => Ok((agent, delivered_seq, false)),
            Err(err) => {
                let msg = err.message;
                if let Some(tr) = agent
                    .status
                    .turns
                    .iter_mut()
                    .find(|t| t.delivery_seq == max_seq)
                {
                    tr.phase = AgentPhase::Failed;
                    tr.error = Some(msg.clone());
                }
                agent.status.phase = AgentPhase::Failed;
                agent.status.last_error = Some(msg);
                let rev = agent.meta.revision;
                let updated = self.api.report_agent_status(
                    &self.actor(),
                    &agent.meta.id,
                    &agent.status,
                    rev,
                )?;
                Ok((updated, max_seq, true))
            }
        }
    }

    fn build_start_spec(
        &self,
        worker: &Worker,
        agent: &Agent,
        wt_path: &Path,
        peers: &[String],
    ) -> Result<ContainerStartSpec> {
        let wt_str = wt_path.to_string_lossy().to_string();
        let node = self.api.get_node(&worker.spec.node_id)?;
        let mergers = &worker.spec.routing.mergers;
        let is_merger = mergers.is_empty()
            || mergers.contains(&agent.spec.name)
            || mergers.contains(&agent.spec.role);
        let memory_map = self.api.query_memory(&MemoryQuery {
            run_id: worker.spec.run_id.as_str().to_owned(),
            node_id: Some(worker.spec.node_id.as_str().to_owned()),
            worker_id: None,
            tag: None,
            keyword: None,
            limit: 16,
        })?;
        let copy_strs =
            |v: &[String]| -> Vec<String> { v.iter().map(|s| s.as_str().to_owned()).collect() };
        Ok(ContainerStartSpec {
            run_id: agent.spec.run_id.as_str().to_owned(),
            node_id: agent.spec.node_id.as_str().to_owned(),
            worker_id: agent.spec.worker_id.as_str().to_owned(),
            agent_id: agent.meta.id.as_str().to_owned(),
            agent_ref: agent.spec.agent_ref.as_str().to_owned(),
            model: agent.spec.model.as_deref().map(str::to_owned),
            instructions: agent.spec.instructions.as_str().to_owned(),
            worktree_path: wt_str.as_str().to_owned(),
            host_tools: copy_strs(&agent.spec.host_tools),
            granted_tools: copy_strs(&agent.spec.granted_tools),
            bootstrap: AgentBootstrapBundle {
                run_id: worker.spec.run_id.as_str().to_owned(),
                node_id: worker.spec.node_id.as_str().to_owned(),
                worker_id: worker.meta.id.as_str().to_owned(),
                agent_id: agent.meta.id.as_str().to_owned(),
                worker_goal: worker.spec.goal.as_str().to_owned(),
                mount_branch: agent.spec.mount_branch.as_str().to_owned(),
                worktree_path: wt_str,
                pod_peers: peers.to_vec(),
                io_inputs: copy_strs(&agent.spec.io_inputs),
                io_outputs: copy_strs(&agent.spec.io_outputs),
                write_paths: copy_strs(&agent.spec.write_paths),
                is_merger,
                node_required_outputs: node
                    .spec
                    .contract
                    .required_outputs
                    .iter()
                    .map(|s| s.as_str().to_owned())
                    .collect(),
                memory_map,
            },
            tool_endpoint: self.tool_endpoint.as_deref().map(str::to_owned),
            tool_token: Some(format!(
                "agent|{}|{}|{}",
                worker.spec.run_id, worker.meta.id, agent.meta.id
            )),
        })
    }
}

fn target_active_phase(worker: &Worker) -> WorkerPhase {
    if worker.spec.awaiting_children {
        WorkerPhase::Waiting
    } else {
        WorkerPhase::Running
    }
}

fn sync_pod_spec_into_status(api: &CoreApi, pod_dir: &Path, worker: &mut Worker) -> Result<bool> {
    let mut dirty = false;
    for (bname, bspec) in &worker.spec.branches {
        if !worker.status.branch_heads.contains_key(bname) {
            let (_, head) = api
                .namespaces()
                .ensure_branch(pod_dir, bname, &bspec.base_rev)?;
            worker
                .status
                .branch_heads
                .insert(bname.as_str().to_owned(), head);
            dirty = true;
        }
    }
    for (k, art) in &worker.spec.joined_outputs {
        if worker.status.outputs.get(k) != Some(art) {
            worker
                .status
                .outputs
                .insert(k.as_str().to_owned(), art.clone());
            dirty = true;
        }
    }
    Ok(dirty)
}

fn render_turn_prompt(
    spec: &ContainerStartSpec,
    backend_ref: &str,
    messages: &[MailEnvelope],
) -> String {
    let b = &spec.bootstrap;
    let mut buf = format!(
        "# Pod Goal\n{}\n\n# Sandbox & IO Contract\nbranch={} peers={:?}\nwrite_paths={:?}\nio.inputs={:?}\nio.outputs={:?}\nis_merger={} stage_required_outputs_across_pods={:?}\ngranted_primitives={:?}\n",
        b.worker_goal,
        b.mount_branch,
        b.pod_peers,
        b.write_paths,
        b.io_inputs,
        b.io_outputs,
        b.is_merger,
        b.node_required_outputs,
        spec.granted_tools,
    );
    if backend_ref == "pi"
        && !spec.granted_tools.is_empty()
        && spec.tool_endpoint.is_some()
        && let Ok(exe) = std::env::current_exe()
    {
        buf.push_str(&format!(
            "\n# Pod Primitives CLI Bridge\nInvoke granted Pod primitives via: `{}` agent-tool <tool_name> '<json_args>'\n",
            exe.display()
        ));
    }
    buf.push_str(&format!(
        "\n# Agent Instructions\n{}\n\n# Incoming Mail\n",
        spec.instructions
    ));
    for msg in messages {
        buf.push_str(&format!(
            "- [seq={}] from @{}: {}\n",
            msg.seq, msg.from, msg.summary
        ));
    }
    buf
}

fn missing_agent_input(wt_path: &Path, io_inputs: &[String]) -> Option<String> {
    io_inputs
        .iter()
        .find(|rel| !wt_path.join(rel).exists())
        .map(|s| s.as_str().to_owned())
}

fn run_verifier_with_timeout(
    script: &Path,
    shared: &Path,
    pod_dir: &Path,
    vpath: &str,
    timeout_secs: u64,
) -> Result<Option<String>> {
    use std::fs::{self, File};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let nonce = new_id("vfy");
    let out_path = pod_dir.join(format!(".{nonce}.stdout"));
    let err_path = pod_dir.join(format!(".{nonce}.stderr"));
    let out_file = File::create(&out_path)?;
    let err_file = match File::create(&err_path) {
        Ok(f) => f,
        Err(e) => {
            let _ = fs::remove_file(&out_path);
            return Err(Error::from(e));
        }
    };

    let mut cmd = Command::new("python3");
    cmd.arg(script)
        .arg(shared)
        .current_dir(shared)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            return Ok(Some(format!("failed to spawn verifier `{vpath}`: {e}")));
        }
    };

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    #[cfg(unix)]
                    unsafe {
                        let pgid = -(child.id() as i32);
                        let _ = libc::kill(pgid, libc::SIGTERM);
                        let _ = libc::kill(pgid, libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&out_path);
                let _ = fs::remove_file(&err_path);
                return Err(Error::from(e));
            }
        }
    };

    let stdout_raw = fs::read_to_string(&out_path).unwrap_or_default();
    let stderr_raw = fs::read_to_string(&err_path).unwrap_or_default();
    let _ = fs::remove_file(&out_path);
    let _ = fs::remove_file(&err_path);

    let Some(exit_status) = status else {
        return Ok(Some(format!(
            "verifier `{vpath}` timed out after {}s",
            timeout_secs.max(1)
        )));
    };
    if exit_status.success() {
        Ok(None)
    } else {
        let err = stderr_raw.trim().to_owned();
        let fallback = stdout_raw.trim().to_owned();
        Ok(Some(if err.is_empty() { fallback } else { err }))
    }
}

fn check_write_sandbox(
    ns: &dyn crate::core::protocol::ports::NamespaceManager,
    pod_dir: &Path,
    branch: &str,
    base_rev: &str,
    write_paths: &[String],
) -> Result<Option<String>> {
    let changed = ns.changed_paths(pod_dir, branch, base_rev)?;
    for path in changed {
        if path.starts_with(".genome/") || !matches_write_allowlist(&path, write_paths) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn matches_write_allowlist(path: &str, allow: &[String]) -> bool {
    if allow.is_empty() {
        return false;
    }
    allow.iter().any(|pat| {
        if pat == "*" || pat == "**" {
            true
        } else if let Some(prefix) = pat.strip_suffix("/**") {
            path == prefix || path.starts_with(&format!("{prefix}/"))
        } else {
            path == pat
        }
    })
}
