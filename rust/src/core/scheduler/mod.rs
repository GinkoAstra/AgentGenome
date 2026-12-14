//! Event-driven host. Plugins own policy. The API commits each decision as one transaction.
mod graph_engine;
mod intents;
mod mesh_policy;
mod placement;
pub mod plugin;
use crate::core::{
    api::CoreApi,
    protocol::{Error, ErrorCode, Result, entities::*, model::Actor},
};
pub use plugin::*;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Notify;

pub struct SchedulerRunner {
    actor: Actor,
    api: Arc<CoreApi>,
    controller: String,
    plugins: BTreeMap<String, Arc<dyn SchedulerPlugin>>,
    limit: usize,
}
pub type Scheduler = SchedulerRunner;
impl SchedulerRunner {
    pub fn new(id: impl Into<String>, controller: impl Into<String>, api: Arc<CoreApi>) -> Self {
        let mut host = Self {
            actor: Actor::scheduler(id),
            api,
            controller: controller.into(),
            plugins: BTreeMap::new(),
            limit: 8,
        };
        host.register(Arc::new(DefaultScheduler));
        host
    }
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }
    pub fn register(&mut self, plugin: Arc<dyn SchedulerPlugin>) {
        self.plugins.insert(plugin.name().to_string(), plugin);
    }
    fn service_ready(&self, run: &Run, endpoint: &str) -> Result<bool> {
        use crate::core::protocol::cri::ContainerState;
        for w in self.api.list_workers_by_run(&run.meta.id)? {
            if !w.spec.allocated
                || w.spec.desired != DesiredState::Running
                || w.status.phase.is_terminal()
            {
                continue;
            }
            if self.api.list_agents_by_worker(&w.meta.id)?.iter().any(|a| {
                a.spec.service_endpoint.as_deref() == Some(endpoint)
                    && a.spec.desired == DesiredState::Running
                    && a.status
                        .sync
                        .as_ref()
                        .is_some_and(|sync| sync.state == ContainerState::Running)
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub fn snapshot(&self, run_id: &str) -> Result<(RunSnapshot, ClusterView)> {
        let run = self.api.get_run(run_id)?;
        let nodes = self.api.list_nodes(run_id)?;
        let workers = self.api.list_workers_by_run(run_id)?;
        let mut agents = vec![];
        for w in &workers {
            agents.extend(self.api.list_agents_by_worker(&w.meta.id)?);
        }
        let intents = self.api.list_pending_intents(run_id)?;
        let mut children = vec![];
        let mut services = BTreeMap::new();
        for r in self.api.list_runs(usize::MAX)? {
            if r.spec.parent_run_id.as_deref() == Some(run_id) {
                children.push(r);
            } else if r.spec.workload_kind == WorkloadKind::Daemon
                && r.spec.desired == DesiredRunState::Running
                && r.status.phase == RunPhase::Running
                && run.spec.policy.uses.contains(&r.spec.graph_name)
                && let Some(url) = r.spec.policy.endpoint.as_ref()
                && self.service_ready(&r, url)?
            {
                services.insert(r.spec.graph_name, url.clone());
            }
        }
        let cluster = ClusterView {
            now_ms: chrono::Utc::now().timestamp_millis(),
            default_controller: self.controller.clone(),
            healthy_controllers: self.api.list_healthy_controllers(15_000)?,
            active_containers: self.api.count_active_containers()?,
            max_concurrent_containers: self.limit,
            services,
        };
        Ok((
            RunSnapshot {
                run,
                nodes,
                workers,
                agents,
                intents,
                children,
            },
            cluster,
        ))
    }
    pub fn reconcile_run(&self, id: &str, max: usize) -> Result<usize> {
        for pass in 0..max {
            let (snap, cluster) = self.snapshot(id)?;
            let mut decided = false;
            for child in snap
                .children
                .iter()
                .filter(|r| r.spec.desired == DesiredRunState::Draft)
            {
                let Some(inv) = &child.spec.invocation else {
                    continue;
                };
                let Some(worker) = snap.workers.iter().find(|w| w.meta.id == inv.worker_id) else {
                    continue;
                };
                let Some(agent) = snap.agents.iter().find(|a| a.meta.id == inv.agent_id) else {
                    continue;
                };
                let desired = inv.decision(&snap.run, worker, agent);
                if desired != DesiredRunState::Draft {
                    self.api
                        .decide_invocation(&self.actor, child.clone(), desired)?;
                    decided = true;
                }
            }
            if decided {
                continue;
            }
            if snap.run.status.phase.is_terminal()
                || snap.run.spec.desired == DesiredRunState::Draft
            {
                return Ok(pass);
            }
            let plugin = self
                .plugins
                .get(&snap.run.spec.scheduler_name)
                .ok_or_else(|| Error::invalid("unknown scheduler"))?;
            let patches = plugin.reconcile(&snap, &cluster)?;
            if patches.is_empty() {
                return Ok(pass);
            }
            if let Err(e) = self
                .api
                .apply_schedule(&self.actor, &snap, &patches, self.limit)
            {
                if matches!(e.code, ErrorCode::Busy | ErrorCode::RevisionConflict) {
                    return Ok(pass);
                }
                return Err(e);
            }
        }
        Ok(max)
    }
    pub async fn run_watch_loop(self: Arc<Self>, stop: Arc<Notify>) {
        let mut rx = self.api.subscribe();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            tokio::select! {
              _=stop.notified()=>break,
              ev=rx.recv()=>{if matches!(ev,Err(tokio::sync::broadcast::error::RecvError::Closed)){break;}while rx.try_recv().is_ok(){}}
              _=tick.tick()=>{}
            }
            let host = self.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(runs) = host.api.list_runs(usize::MAX) {
                    // Oldest ready run gets the next available slot, including one released by another run.
                    // A cancelled or terminal parent may still have a draft when the service recovers.
                    let pending: std::collections::BTreeSet<_> = runs
                        .iter()
                        .filter(|r| {
                            r.spec.invocation.is_some() && r.spec.desired == DesiredRunState::Draft
                        })
                        .filter_map(|r| r.spec.parent_run_id.as_ref())
                        .collect();
                    for run in runs.iter().rev().filter(|r| {
                        pending.contains(&r.meta.id)
                            || !r.status.phase.is_terminal()
                                && r.spec.desired != DesiredRunState::Draft
                    }) {
                        if let Err(e) = host.reconcile_run(&run.meta.id, 32) {
                            eprintln!("scheduler {}: {}", run.meta.id, e);
                        }
                    }
                }
            })
            .await;
        }
    }
}
