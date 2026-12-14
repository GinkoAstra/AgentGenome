//! `Controller (Kubelet)`: watches `Worker (Pod)` Specs on `CoreApi`, manages Pod
//! Namespaces / Git Worktrees, drives `AgentRuntime (CRI)` containers, and reports `Status`.

pub mod client;
pub mod namespace;
pub use client::{ControlPlaneClient, LocalControlPlaneClient};

pub use namespace::{GitNamespaceManager, LocalWorktreeMaterializer};

use crate::core::api::CoreApi;
use crate::core::protocol::cri::*;
use crate::core::protocol::entities::{
    Agent, AgentPhase, AgentStatus, DesiredState, MergeConflict, PendingMergeSpec,
    SERVICE_BIND_FAILURE, SessionMode, TurnRecord, Worker, WorkerPhase, WorkerStatus,
};
use crate::core::protocol::entities::{BriefKind, BriefStatus, MergeCandidate, WorkloadKind};
use crate::core::protocol::image::{AgentImage, EntrySpec, RuntimeSpec};
use crate::core::protocol::model::{Actor, ArtifactRef, Usage, now_rfc3339, now_unix_ms};
use crate::core::protocol::ports::{MergeOutcome, WorkspaceMaterializer};
use crate::core::protocol::primitives::{
    AgentBootstrapBundle, MailEnvelope, MemoryEntry, MemoryQuery,
};
use crate::core::protocol::{Error, ErrorCode, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// The scheduler commits the node failure and worker stop in the same batch.
// Preserve the cause even when the local runtime timeout has not fired yet.
fn drain_reason(completed: bool, phase: WorkerPhase, node_failure: Option<&str>) -> StopReason {
    if completed || phase == WorkerPhase::Succeeded {
        StopReason::Completed
    } else if node_failure == Some("hard quota exceeded") {
        StopReason::Timeout
    } else {
        StopReason::Cancelled
    }
}

pub struct PodController {
    controller_id: String,
    attached: std::sync::Mutex<std::collections::BTreeSet<String>>,
    api: Arc<dyn ControlPlaneClient>,
    agentd: Option<Arc<dyn AgentdRuntime>>,
    services: Option<Arc<dyn RuntimeServices>>,
    runtimes: BTreeMap<String, Arc<dyn AgentRuntime>>,
    tool_endpoint: Option<String>,
}

impl PodController {
    pub(crate) fn owns_service(&self, id: &str, url: &str) -> Result<Option<String>> {
        let a = self.api.get_agent(id)?;
        let proof = crate::core::api::invocation_token(&a.spec.run_id, &a.spec.worker_id, id);
        self.agentd
            .as_ref()
            .ok_or_else(|| Error::invalid("no service supervisor"))?
            .owns_service(id, url, &proof)
    }

    pub fn new(
        controller_id: impl Into<String>,
        api: Arc<CoreApi>,
        runtimes: BTreeMap<String, Arc<dyn AgentRuntime>>,
        tool_endpoint: Option<String>,
    ) -> Self {
        Self {
            attached: Default::default(),
            controller_id: controller_id.into(),
            api: Arc::new(LocalControlPlaneClient(api)),
            agentd: None,
            services: None,
            runtimes,
            tool_endpoint,
        }
    }

    pub fn connected(
        id: impl Into<String>,
        api: Arc<dyn ControlPlaneClient>,
        runtime: Arc<dyn AgentdRuntime>,
        endpoint: String,
        services: Arc<dyn RuntimeServices>,
    ) -> Self {
        Self {
            attached: Default::default(),
            controller_id: id.into(),
            api,
            agentd: Some(runtime),
            services: Some(services),
            runtimes: BTreeMap::new(),
            tool_endpoint: Some(endpoint),
        }
    }
    pub fn with_services(mut self, services: Arc<dyn RuntimeServices>) -> Self {
        self.services = Some(services);
        self
    }
    fn actor(&self) -> Actor {
        Actor::controller(&self.controller_id)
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
                let run = self.api.get_run(&worker.spec.run_id)?;
                let node = self.api.get_node(&worker.spec.node_id)?;
                let image = run.spec.images.iter().find(|b| {
                    b.worker == worker.spec.local_id
                        && b.node == node.spec.name
                        && b.image.name == agent.spec.name
                });
                for out_rel in &agent.spec.io_outputs {
                    if let Some(io) =
                        image.and_then(|b| b.image.outputs.iter().find(|x| &x.path == out_rel))
                    {
                        if io.path == "$stdout" {
                            if let Some(art) = agent
                                .status
                                .sync
                                .as_ref()
                                .and_then(|st| st.last_exit.as_ref())
                                .and_then(|ex| ex.output.artifacts.get(&io.key))
                            {
                                has_pod_io_outputs = true;
                                pod_io_digests.insert(art.sha256.clone());
                            } else if io.required {
                                return Ok(Err("missing stream receipt".into()));
                            }
                            continue;
                        }
                        if !io.required && !target_wt.join(out_rel).exists() {
                            continue;
                        }
                    }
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

    async fn heartbeat(self: Arc<Self>) -> Result<()> {
        let sessions = if let Some(rt) = self.agentd.clone() {
            tokio::task::spawn_blocking(move || rt.ps(&AgentdQuery::default()))
                .await
                .map_err(|e| Error::internal(e.to_string()))??
                .into_iter()
                .filter(|v| {
                    v.relation.parent == self.controller_id
                        && matches!(v.sync.state, ContainerState::Idle | ContainerState::Running)
                })
                .filter_map(|v| v.sync.session_id)
                .collect()
        } else {
            vec![]
        };
        tokio::task::spawn_blocking(move || {
            self.api.record_controller_heartbeat(
                &self.controller_id,
                BTreeMap::from([("host".into(), "local".into())]),
                sessions,
            )
        })
        .await
        .map_err(|e| Error::internal(e.to_string()))?
    }
    pub async fn run_watch_loop(self: Arc<Self>, stop: Arc<tokio::sync::Notify>) {
        use std::collections::BTreeSet;
        use tokio::time::{Duration, interval};
        let mut heartbeat = interval(Duration::from_secs(5));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Keep the in-flight probe across relists. The first tick is immediate.
        let mut beats = tokio::task::JoinSet::new();
        let mut inspect = interval(Duration::from_millis(50));
        loop {
            let Ok((since, workers)) = self.api.list_assigned_workers(&self.controller_id) else {
                tokio::select! {_=stop.notified()=>return,_=heartbeat.tick()=>continue}
            };
            let mut rx = self.api.watch_controller_specs(&self.controller_id, since);
            let mut pending: BTreeSet<_> = workers.into_iter().map(|w| w.meta.id).collect();
            let mut hot = BTreeSet::new();
            let mut busy = BTreeSet::new();
            let mut tasks = tokio::task::JoinSet::new();
            loop {
                // One writer for each Pod. A slow merge must not starve other Pods or node heartbeats.
                for id in std::mem::take(&mut pending) {
                    if !busy.insert(id.clone()) {
                        pending.insert(id);
                        continue;
                    }
                    let ctl = self.clone();
                    tasks.spawn_blocking(move || {
                        let result = ctl.observe_assignment(&id);
                        (id, result)
                    });
                }
                tokio::select! {
                   _=stop.notified()=>return,
                   _=heartbeat.tick()=>{
                       if beats.is_empty() { beats.spawn(self.clone().heartbeat()); }
                   }
                   _=beats.join_next(),if !beats.is_empty()=>{}
                   _=inspect.tick(),if !hot.is_empty()=>pending.extend(hot.iter().cloned()),
                   result=tasks.join_next(),if !tasks.is_empty()=>{
                      let Some(Ok((id,result)))=result else{break;};
                      busy.remove(&id);
                      match result{
                         Ok(false)=>{hot.remove(&id);}
                         Ok(true)=>{hot.insert(id);}
                         Err(e)=>{
                            if e.code!=ErrorCode::RevisionConflict{eprintln!("controller {id}: {e}");}
                            hot.insert(id);
                         }
                      }
                   }
                   update=rx.recv()=>{
                      let Ok(update)=update else{break;};
                      if update.snapshot{hot.clear();pending.clear();}
                      pending.extend(update.workers.into_iter().map(|w|w.meta.id));
                   }
                }
            }
        }
    }
    fn observe_assignment(&self, id: &str) -> Result<bool> {
        let w = self.api.get_worker(id)?;
        if w.spec.controller_id != self.controller_id {
            return Ok(false);
        }
        if let Err(e) = self.reconcile_pod(w.clone()) {
            if matches!(
                e.code,
                ErrorCode::RevisionConflict
                    | ErrorCode::Busy
                    | ErrorCode::BackendUnavailable
                    | ErrorCode::Io
            ) {
                return Err(e);
            }
            let mut status = w.status;
            status.failure_reason = Some(e.message);
            status.phase = WorkerPhase::Failed;
            self.api
                .report_worker_status(&self.actor(), id, &status, false, w.meta.revision)?;
            return Ok(false);
        }
        Ok(self.api.list_agents_by_worker(id)?.iter().any(|a| {
            matches!(a.status.phase, AgentPhase::Starting | AgentPhase::Active)
                || (a.spec.desired == DesiredState::Running
                    && a.spec
                        .pending_input
                        .as_ref()
                        .is_some_and(|i| i.seq > a.status.delivered_seq))
        }))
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
        let node = self.api.get_node(&worker.spec.node_id)?;
        let reason = drain_reason(
            worker.spec.completed.is_some(),
            worker.status.phase,
            node.status.failure_reason.as_deref(),
        );
        for agent in self.api.list_agents_by_worker(&worker.meta.id)? {
            all_stopped &= self.stop_agent_container(agent, reason)?;
        }
        if all_stopped && !worker.status.phase.is_terminal() {
            let rev = worker.meta.revision;
            worker.status.phase = if let Some(outputs) = worker.spec.completed {
                worker.status.outputs = outputs;
                WorkerPhase::Succeeded
            } else {
                WorkerPhase::Stopped
            };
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
            if self.agentd.is_some() {
                let run = self.api.get_run(&worker.spec.run_id)?;
                let node = self.api.get_node(&worker.spec.node_id)?;
                for b in run
                    .spec
                    .images
                    .iter()
                    .filter(|b| b.node == node.spec.name && b.worker == worker.spec.local_id)
                {
                    for d in &b.image.layers {
                        let layer = run
                            .spec
                            .layers
                            .get(d)
                            .ok_or_else(|| Error::invalid("missing layer"))?;
                        for (rel, art) in &layer.resources {
                            raw_mounts.insert(
                                format!(".genome/layers/{}/{rel}", layer.name),
                                self.api.get_artifact(&self.actor(), art)?,
                            );
                        }
                    }
                    for io in &b.image.inputs {
                        if let Some(bytes) = raw_inputs.get(&io.key)
                            && io.path
                                != format!("inputs/{}", GitNamespaceManager::safe_slug(&io.key))
                        {
                            raw_mounts
                                .entry(io.path.clone())
                                .or_insert_with(|| bytes.clone());
                        }
                    }
                }
            }
            let (dir, mut head) =
                self.api
                    .namespaces()
                    .init_pod(&worker.meta.id, &raw_inputs, &raw_mounts)?;
            if !worker.spec.volumes.is_empty() {
                head = self
                    .api
                    .namespaces()
                    .mount_volumes(&dir, &worker.spec.volumes)?;
            }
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
        let mut dirty =
            sync_pod_spec_into_status(self.api.as_ref(), &self.actor(), &pod_dir, &mut worker)?;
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

    fn execute_pending_merge(&self, mut w: Worker, pod: &Path, pm: PendingMergeSpec) -> Result<()> {
        let status = &mut w.status;
        let mut done = true;
        if let Some(candidate) = status.candidate.take() {
            if w.spec.check.is_some()
                && let Some(rt) = &self.agentd
            {
                match rt.rm(&format!("check-{}", pm.request_id)) {
                    Ok(()) => {}
                    Err(e) if e.code == ErrorCode::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            let Some(accepted) = w.spec.decision else {
                return Ok(());
            };
            if accepted {
                if pm.target_branch == "main" {
                    status.main_head_rev.clone_from(&candidate.head);
                }
                status
                    .branch_heads
                    .insert(pm.target_branch.clone(), candidate.head);
                status.merge_conflicts.clear();
                status.outputs.extend(candidate.outputs);
                if pm.seal_pod {
                    status.phase = WorkerPhase::Succeeded;
                }
                self.api.put_memory(
                    &self.actor(),
                    MemoryEntry {
                        memory_id: pm.request_id,
                        run_id: w.spec.run_id.clone(),
                        node_id: w.spec.node_id.clone(),
                        worker_id: Some(w.meta.id.clone()),
                        agent_id: None,
                        branch: Some(pm.target_branch),
                        tag: "pod_merged".into(),
                        summary: pm.summary,
                        content_ref: None,
                        created_at: now_rfc3339(),
                    },
                )?;
            } else {
                self.api.namespaces().revert_worktree(
                    pod,
                    &pm.target_branch,
                    &candidate.previous,
                )?;
                let reason = candidate.error.unwrap_or_default();
                status.merge_conflicts = vec![MergeConflict {
                    source_branch: pm.source_branch,
                    target_branch: pm.target_branch,
                    conflicting_paths: vec![format!("VERIFIER_FAILED: {reason}")],
                }];
                status.conflict_seq += 1;
                status.last_conflict_agent_id = Some(pm.from_agent_id);
            }
        } else {
            let outcome = if let Some((prev_head_rev, new_head_rev)) = status.checking_heads.clone()
            {
                Ok(MergeOutcome::Merged {
                    prev_head_rev,
                    new_head_rev,
                })
            } else {
                self.api.namespaces().merge_branch(
                    pod,
                    &pm.source_branch,
                    &pm.target_branch,
                    &pm.expected_main_rev,
                    &format!("{}\n\nAgentGenome-Request: {}", pm.summary, pm.request_id),
                )
            };
            match outcome {
                Ok(MergeOutcome::Merged {
                    prev_head_rev,
                    new_head_rev,
                }) => {
                    // A restarted controller can now attach to the same OneShot without repeating git merge.
                    if w.spec.check.is_some() && w.status.checking_heads.is_none() {
                        w.status.checking_heads =
                            Some((prev_head_rev.clone(), new_head_rev.clone()));
                        w.meta.revision = self
                            .api
                            .report_worker_status(
                                &self.actor(),
                                &w.meta.id,
                                &w.status,
                                false,
                                w.meta.revision,
                            )?
                            .meta
                            .revision;
                    }
                    let target = GitNamespaceManager::worktree_dir(pod, &pm.target_branch);
                    let result = (|| {
                        if let Some(check) = &w.spec.check
                            && let Some(path) = &check.verifier
                        {
                            let source = check
                                .verifier_ref
                                .as_ref()
                                .map(|r| self.api.get_artifact(&self.actor(), r))
                                .transpose()?;
                            let task = ScriptTask {
                                id: &pm.request_id,
                                parent: &self.controller_id,
                                workspace: &target,
                                path,
                                source,
                                timeout: w.spec.pod_quota.max_wall_secs.clamp(1, 120),
                            };
                            let services = self
                                .services
                                .as_ref()
                                .ok_or_else(|| Error::invalid("missing OneShot adapter"))?;
                            if let Some(reason) = services.one_shot(self.agentd.as_deref(), task)? {
                                return Ok(Err(reason));
                            }
                        }
                        self.materialize_verified_outputs(
                            &w,
                            &target,
                            &pm.outputs,
                            &pm.output_files,
                            pm.seal_pod,
                        )
                    })();
                    let (outputs, error) = match result {
                        Ok(Ok(outputs)) => (outputs, None),
                        Ok(Err(msg)) => (Default::default(), Some(msg)),
                        Err(e)
                            if matches!(
                                e.code,
                                ErrorCode::Io | ErrorCode::BackendUnavailable | ErrorCode::Busy
                            ) =>
                        {
                            return Err(e);
                        }
                        Err(e) => (Default::default(), Some(e.message)),
                    };
                    w.status.checking_heads = None;
                    w.status.candidate = Some(MergeCandidate {
                        previous: prev_head_rev,
                        head: new_head_rev,
                        outputs,
                        error,
                    });
                    done = false;
                }
                Ok(MergeOutcome::Conflicted(conflict)) => {
                    status.merge_conflicts = vec![conflict];
                    status.conflict_seq += 1;
                    status.last_conflict_agent_id = Some(pm.from_agent_id);
                }
                Err(err) if err.code == ErrorCode::RevisionConflict => {
                    status.merge_conflicts = vec![MergeConflict {
                        source_branch: pm.source_branch,
                        target_branch: pm.target_branch,
                        conflicting_paths: vec![format!("HEAD_MOVED: {}", err.message)],
                    }];
                    status.conflict_seq += 1;
                    status.last_conflict_agent_id = Some(pm.from_agent_id);
                }
                Err(err) => {
                    status.phase = WorkerPhase::Failed;
                    status.failure_reason = Some(err.message);
                }
            }
        }
        self.api.report_worker_status(
            &self.actor(),
            &w.meta.id,
            &w.status,
            done,
            w.meta.revision,
        )?;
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
        if self.agentd.is_none()
            && any_failed.is_none()
            && worker.spec.pod_quota.is_exhausted_by(&total_usage)
        {
            for agent in self.api.list_agents_by_worker(&worker.meta.id)? {
                let _ = self.stop_agent_container(agent, StopReason::Timeout)?;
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

    fn stop_agent_container(&self, mut agent: Agent, reason: StopReason) -> Result<bool> {
        if let Some(rt) = &self.agentd {
            let id = &agent.meta.id;
            let view = match rt.inspect(id) {
                Ok(v) => v,
                Err(e) if e.code == ErrorCode::NotFound => return Ok(true),
                Err(e) => return Err(e),
            };
            if matches!(
                view.sync.state,
                ContainerState::Idle | ContainerState::Running | ContainerState::Created
            ) {
                rt.stop(
                    id,
                    ContainerStop {
                        reason,
                        grace_secs: 1,
                    },
                )?;
            }
            let sync = rt.inspect(id)?.sync;
            self.api
                .sync_agent_state(&self.actor(), id, &sync, agent.meta.revision)?;
            rt.rm(id)?;
            self.attached
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id);
            return Ok(true);
        }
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

    fn drive(
        &self,
        rt: &dyn AgentdRuntime,
        w: &Worker,
        pod: &Path,
        peers: &[String],
        agent: Agent,
    ) -> Result<Agent> {
        let id = &agent.meta.id;
        let Some(input) = agent.spec.pending_input.as_ref() else {
            return Ok(agent);
        };
        let existing = match rt.inspect(id) {
            Ok(v) => Some(v),
            Err(e) if e.code == ErrorCode::NotFound => None,
            Err(e) => return Err(e),
        };
        if existing.is_none() && agent.status.sync.is_some() {
            return Err(Error::invalid(
                "recorded container disappeared; refusing duplicate execution",
            ));
        }
        let mut v = if let Some(view) = existing
            && ((self.bound(id)
                && !view.needs_context
                && Some(&view.relation) == agent.spec.relation.as_ref()
                && view.mount_branch.as_ref() == Some(&agent.spec.mount_branch))
                || matches!(
                    view.sync.state,
                    ContainerState::Exited
                        | ContainerState::Failed
                        | ContainerState::Stopped
                        | ContainerState::Timeout
                )) {
            view
        } else {
            let run = self.api.get_run(&w.spec.run_id)?;
            let node = self.api.get_node(&w.spec.node_id)?;
            let daemon = run.spec.workload_kind == WorkloadKind::Daemon;
            let (path, _) = self.api.namespaces().ensure_branch(
                pod,
                &agent.spec.mount_branch,
                &w.status.main_head_rev,
            )?;
            let path = path.canonicalize()?;
            let mut context = self.build_start_spec(w, &agent, &path, peers)?;
            // Dynamic memory is sent in activations. Keep reattachment metadata stable.
            context.bootstrap.memory_map.clear();
            let image = match run.spec.images.iter().find(|b| {
                b.node == node.spec.name
                    && b.worker == w.spec.local_id
                    && b.image.name == agent.spec.name
            }) {
                Some(binding) => binding.image.clone(),
                None => {
                    if agent.spec.backend_ref == "script" {
                        return Err(Error::invalid("no script image"));
                    }
                    let instructions = self.api.put_artifact(
                        &self.actor(),
                        agent.spec.instructions.as_bytes(),
                        "text/markdown",
                    )?;
                    AgentImage {
                        digest: String::new(),
                        name: agent.spec.name.clone(),
                        version: "1".into(),
                        index: None,
                        tags: vec![],
                        summary: String::new(),
                        layers: vec![],
                        inputs: vec![],
                        outputs: vec![],
                        entry: EntrySpec::Llm {
                            instructions,
                            runtime: None,
                        },
                    }
                }
            };
            let mut image = image;
            if let EntrySpec::Llm { runtime, .. } = &mut image.entry
                && runtime.is_none()
            {
                *runtime = Some(RuntimeSpec {
                    backend: agent.spec.backend_ref.clone(),
                    model: agent.spec.model.clone(),
                    reasoning_effort: agent.spec.reasoning_effort.clone(),
                    require_exact_model: false,
                });
            }
            for d in &image.layers {
                rt.put_layer(
                    run.spec
                        .layers
                        .get(d)
                        .ok_or_else(|| Error::invalid("missing layer"))?
                        .clone(),
                )?;
            }
            image.digest = image.content_digest()?;
            let lifecycle = if agent.spec.keep_alive {
                LifecycleMode::LongRunning {
                    auto_restart: false,
                    restart_backoff_secs: 1,
                }
            } else {
                LifecycleMode::OneShot
            };
            let timeout = w.spec.pod_quota.max_wall_secs;
            let timeout_secs =
                (!daemon && !run.spec.policy.soft_quota && timeout > 0).then_some(timeout);
            let req = ContainerStart {
                image: rt.put_image(image)?,
                input: agent
                    .spec
                    .initial_input
                    .clone()
                    .unwrap_or_else(|| input.clone()),
                workspace: WorkspaceMount {
                    workdir: context.worktree_path.clone(),
                    volumes: w
                        .spec
                        .volumes
                        .iter()
                        .map(|name| (name.clone(), format!("volumes/{name}")))
                        .collect(),
                },
                relation: agent
                    .spec
                    .relation
                    .clone()
                    .ok_or_else(|| Error::invalid("missing relation"))?,
                control: RunControl {
                    lifecycle,
                    timeout_secs,
                    env: {
                        let mut env = BTreeMap::new();
                        if let Some(endpoint) = &agent.spec.service_endpoint {
                            if !daemon || run.spec.policy.endpoint.as_ref() != Some(endpoint) {
                                return Err(Error::invalid(
                                    "service endpoint differs from deployment",
                                ));
                            }
                            let addr =
                                crate::core::protocol::entities::WorkloadPolicy::service_address(
                                    endpoint,
                                )?;
                            env.insert("AG_SERVICE_ENDPOINT".into(), endpoint.clone());
                            env.insert("AG_SERVICE_NAME".into(), run.spec.graph_name.clone());
                            env.insert("AG_SERVICE_HOST".into(), addr.ip().to_string());
                            env.insert("AG_SERVICE_PORT".into(), addr.port().to_string());
                        }
                        if !run.spec.policy.uses.is_empty() {
                            env.insert("AG_MANAGED_SERVICES".into(), "1".into());
                        }
                        env
                    },
                },
            };
            let view = rt.start_named(id, req, Some(context))?;
            self.attached
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone());
            view
        };
        if v.sync.state == ContainerState::Idle
            && input.seq > v.sync.input_seq
            && agent.status.sync.as_ref() == Some(&v.sync)
        {
            rt.send(id, input.clone())?;
            v = rt.inspect(id)?;
        }
        if agent.status.sync.as_ref() == Some(&v.sync) {
            return Ok(agent);
        }
        if v.sync.last_exit.is_some() && v.sync.state != ContainerState::Running {
            let branch = &agent.spec.mount_branch;
            let base = &w.status.main_head_rev;
            let paths = self.api.namespaces().changed_paths(pod, branch, base)?;
            let mut violation = paths
                .iter()
                .find(|path| {
                    path.starts_with(".genome/")
                        || path.starts_with("inputs/")
                        || agent.spec.io_inputs.contains(path)
                        || !matches_write_allowlist(path, &agent.spec.write_paths)
                })
                .cloned();
            if violation.is_none()
                && !w.spec.volumes.is_empty()
                && v.sync.last_exit.as_ref().is_some_and(|exit| exit.code == 0)
                && let Err(e) = self.api.namespaces().publish_volumes(
                    pod,
                    branch,
                    &w.spec.volumes,
                    &paths,
                    &agent.spec.write_paths,
                )
            {
                violation = Some(e.message);
            }
            if let Some(bad) = violation {
                self.api.namespaces().revert_worktree(pod, branch, base)?;
                v.sync.state = ContainerState::Failed;
                if let Some(exit) = &mut v.sync.last_exit {
                    let violation = format!("sandbox write_paths violation: {bad}");
                    let message = if agent.spec.service_endpoint.is_some()
                        && exit.code == SERVICE_BIND_FAILURE
                    {
                        format!(
                            "{}. {violation}",
                            exit.reason.as_deref().unwrap_or("listener check failed")
                        )
                    } else {
                        exit.code = 1;
                        violation
                    };
                    exit.state = ContainerState::Failed;
                    exit.reason = Some(message.clone());
                    exit.output.brief.kind = BriefKind::Report;
                    exit.output.brief.status = BriefStatus::Failed;
                    exit.output.brief.summary = message.chars().take(200).collect();
                    exit.output.artifacts.clear();
                }
            }
        }
        self.api
            .sync_agent_state(&self.actor(), id, &v.sync, agent.meta.revision)
    }
    fn bound(&self, id: &str) -> bool {
        self.attached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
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
                // A quota stop or successful drain may have committed between
                // reading the worker and listing its agents. Reconcile the new
                // worker before treating this as an individual preemption.
                let current = self.api.get_worker(&worker.meta.id)?;
                if current.meta.revision != worker.meta.revision {
                    return Err(Error::conflict(
                        &worker.meta.id,
                        worker.meta.revision,
                        current.meta.revision,
                    ));
                }
                let aid = agent.meta.id.as_str().to_owned();
                let _ = self.stop_agent_container(agent, StopReason::Cancelled)?;
                return self.api.get_agent(&aid);
            }
            return Ok(agent);
        }
        if let Some(rt) = &self.agentd {
            return self.drive(rt.as_ref(), worker, pod_dir, peers, agent);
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
        handle.session_ref = match agent.spec.session_mode {
            SessionMode::Stateless => None,
            SessionMode::Resumable => agent.status.session_ref.clone(),
        };
        let prev_delivered_seq = agent.status.delivered_seq;
        let (mut agent, delivered_seq, failed_deliver) = self.deliver_pending_mail_spec_first(
            rt.as_ref(),
            &handle,
            &start_spec,
            worker,
            pod_dir,
            &wt_path,
            agent,
        )?;
        if failed_deliver {
            return Ok(agent);
        }
        handle.session_ref = match agent.spec.session_mode {
            SessionMode::Stateless => None,
            SessionMode::Resumable => agent.status.session_ref.clone(),
        };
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

        let next_session_ref = match agent.spec.session_mode {
            SessionMode::Stateless => obs.session_ref,
            SessionMode::Resumable => obs.session_ref.or_else(|| agent.status.session_ref.clone()),
        };
        let next_status = AgentStatus {
            sync: None,
            phase: obs.phase,
            worktree_path: Some(handle.worktree_path),
            session_ref: next_session_ref,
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

    #[allow(clippy::too_many_arguments)]
    fn deliver_pending_mail_spec_first(
        &self,
        rt: &dyn AgentRuntime,
        handle: &ContainerHandle,
        start_spec: &ContainerStartSpec,
        worker: &Worker,
        pod_dir: &Path,
        wt_path: &Path,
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
        let worktree_changes =
            if delivered_seq > 0 && agent.spec.session_mode == SessionMode::Stateless {
                collect_stateless_worktree_changes(
                    self.api.namespaces().as_ref(),
                    pod_dir,
                    wt_path,
                    &agent.spec.mount_branch,
                    &worker.status.main_head_rev,
                    &agent.spec.io_outputs,
                )
            } else {
                Vec::new()
            };
        let rendered_prompt = self.services.as_ref().map_or_else(
            || start_spec.instructions.clone(),
            |svc| {
                svc.render(
                    start_spec,
                    &agent.spec.backend_ref,
                    &pending,
                    &worktree_changes,
                )
            },
        );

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
                reasoning_effort: agent.spec.reasoning_effort.clone(),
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

        let effective_session_ref = match agent.spec.session_mode {
            SessionMode::Stateless => None,
            SessionMode::Resumable => agent.status.session_ref.clone(),
        };
        match rt.deliver(
            handle,
            &TurnInput {
                delivery_seq: max_seq,
                messages: pending,
                rendered_prompt,
                session_ref: effective_session_ref,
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
            reasoning_effort: agent.spec.reasoning_effort.as_deref().map(str::to_owned),
            session_mode: agent.spec.session_mode,
            instructions: agent.spec.instructions.as_str().to_owned(),
            worktree_path: wt_str.as_str().to_owned(),
            allow_shell: worker.spec.permissions.allow_shell,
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
            tool_token: Some(
                if agent.spec.service_endpoint.is_some()
                    || agent
                        .spec
                        .granted_tools
                        .iter()
                        .any(|t| t.starts_with("invoke_sop:"))
                {
                    crate::core::api::invocation_token(
                        &worker.spec.run_id,
                        &worker.meta.id,
                        &agent.meta.id,
                    )
                } else {
                    format!(
                        "agent|{}|{}|{}",
                        worker.spec.run_id, worker.meta.id, agent.meta.id
                    )
                },
            ),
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

fn sync_pod_spec_into_status(
    api: &dyn ControlPlaneClient,
    actor: &Actor,
    pod_dir: &Path,
    worker: &mut Worker,
) -> Result<bool> {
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
    let mut new_joined_blobs = BTreeMap::new();
    for (k, art) in &worker.spec.joined_outputs {
        if worker.status.outputs.get(k) != Some(art) {
            new_joined_blobs.insert(k.as_str().to_owned(), api.get_artifact(actor, art)?);
            worker
                .status
                .outputs
                .insert(k.as_str().to_owned(), art.clone());
            dirty = true;
        }
    }
    if !new_joined_blobs.is_empty() {
        let main_head =
            GitNamespaceManager::materialize_joined_inputs(pod_dir, "main", &new_joined_blobs)?;
        worker.status.main_head_rev.clone_from(&main_head);
        worker.status.branch_heads.insert("main".into(), main_head);
        let extra_branches: Vec<String> = worker
            .status
            .branch_heads
            .keys()
            .filter(|b| b.as_str() != "main")
            .cloned()
            .collect();
        for bname in extra_branches {
            let bhead =
                GitNamespaceManager::materialize_joined_inputs(pod_dir, &bname, &new_joined_blobs)?;
            worker.status.branch_heads.insert(bname, bhead);
        }
    }
    Ok(dirty)
}

fn collect_stateless_worktree_changes(
    ns: &dyn crate::core::protocol::ports::NamespaceManager,
    pod_dir: &Path,
    wt_path: &Path,
    branch: &str,
    base_rev: &str,
    io_outputs: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(changed) = ns.changed_paths(pod_dir, branch, base_rev) {
        for p in changed {
            if !p.starts_with(".genome/") && out.len() < 24 {
                out.push(format!("modified: {p}"));
            }
        }
    }
    for rel in io_outputs {
        if out.len() >= 32 {
            break;
        }
        let f = wt_path.join(rel);
        let state = match std::fs::metadata(&f) {
            Ok(m) if m.is_file() => format!("io.output `{rel}` present ({} bytes)", m.len()),
            _ => format!("io.output `{rel}` missing"),
        };
        out.push(state);
    }
    out
}

fn missing_agent_input(wt_path: &Path, io_inputs: &[String]) -> Option<String> {
    io_inputs
        .iter()
        .find(|rel| !wt_path.join(rel).exists())
        .map(|s| s.as_str().to_owned())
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

#[cfg(test)]
mod stop_tests {
    use super::*;
    #[test]
    fn task005_committed_quota_failure_is_timeout() {
        assert_eq!(
            drain_reason(false, WorkerPhase::Running, Some("hard quota exceeded")),
            StopReason::Timeout
        );
        assert_eq!(
            drain_reason(false, WorkerPhase::Failed, Some("lost controller")),
            StopReason::Cancelled
        );
        assert_eq!(
            drain_reason(true, WorkerPhase::Running, None),
            StopReason::Completed
        );
        assert_eq!(
            drain_reason(false, WorkerPhase::Succeeded, None),
            StopReason::Completed
        );
    }
}
