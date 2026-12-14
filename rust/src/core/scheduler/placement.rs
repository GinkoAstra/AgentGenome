use super::*;
use crate::core::protocol::cri::ContainerState;
pub(super) fn host(c: &ClusterView, p: &WorkloadPolicy) -> Option<String> {
    if p.host_selector.is_empty() {
        return Some(c.default_controller.clone());
    }
    c.healthy_controllers
        .iter()
        .find(|h| {
            p.host_selector
                .iter()
                .all(|(k, v)| h.labels.get(k) == Some(v))
        })
        .map(|h| h.controller_id.clone())
}

pub(super) fn guard(s: &RunSnapshot, c: &ClusterView) -> Vec<SpecPatch> {
    let mut usage = crate::core::protocol::model::Usage::default();
    for a in &s.agents {
        usage.accumulate(&a.status.usage);
    }
    for w in s.workers.iter().filter(|w| {
        w.spec.allocated && !w.status.phase.is_terminal() && w.spec.desired == DesiredState::Running
    }) {
        let unhealthy = !c
            .healthy_controllers
            .iter()
            .any(|h| h.controller_id == w.spec.controller_id);
        let mut used = crate::core::protocol::model::Usage::default();
        let mut expired = false;
        for a in s.agents_for(w) {
            used.accumulate(&a.status.usage);
            if unhealthy
                && a.spec.desired == DesiredState::Running
                && a.status.sync.is_none()
                && a.spec
                    .pending_input
                    .as_ref()
                    .is_some_and(|input| input.seq > a.status.delivered_seq)
                && chrono::DateTime::parse_from_rfc3339(&a.meta.updated_at)
                    .is_ok_and(|t| c.now_ms.saturating_sub(t.timestamp_millis()) > 15_000)
            {
                return lost(s, &w.spec.controller_id);
            }
            if let Some(obs) = &a.status.sync
                && matches!(
                    obs.state,
                    ContainerState::Created | ContainerState::Running | ContainerState::Idle
                )
            {
                let age = c.now_ms.saturating_sub(obs.state_since_ms).max(0) as u64;
                if unhealthy && age > 15_000 {
                    return lost(s, &w.spec.controller_id);
                }
                if s.run.spec.workload_kind != WorkloadKind::Daemon
                    && obs.state == ContainerState::Running
                    && w.spec.pod_quota.max_wall_secs > 0
                    && age >= w.spec.pod_quota.max_wall_secs.saturating_mul(1000)
                {
                    expired = true;
                }
            }
        }
        if expired
            || w.spec.pod_quota.is_exhausted_by(&used)
            || s.run.spec.global_quota.is_exhausted_by(&usage)
        {
            if !s.run.spec.policy.soft_quota {
                return graph_engine::fail(s, "hard quota exceeded");
            }
            if !w.spec.quota_warned {
                let mut next = w.clone();
                next.spec.quota_warned = true;
                return vec![SpecPatch::Worker(next, "soft_quota_exceeded")];
            }
        }
    }
    vec![]
}

pub(super) fn allocate(s: &RunSnapshot, c: &ClusterView) -> Result<Vec<SpecPatch>> {
    let pods = s
        .workers
        .iter()
        .filter(|w| {
            w.spec.allocated
                && w.spec.desired == DesiredState::Running
                && !w.spec.awaiting_children
                && !w.status.phase.is_terminal()
                && s.nodes
                    .iter()
                    .any(|n| n.meta.id == w.spec.node_id && n.status.phase == NodePhase::Running)
        })
        .count();
    for mut w in s
        .workers
        .iter()
        .filter(|w| !w.spec.allocated && w.spec.desired == DesiredState::Running)
        .cloned()
    {
        let deps: Vec<_> = s
            .workers
            .iter()
            .filter(|o| w.spec.depends_on.contains(&o.meta.id))
            .collect();
        if deps
            .iter()
            .any(|o| o.status.phase.is_terminal() && o.status.phase != WorkerPhase::Succeeded)
        {
            w.spec.desired = DesiredState::Stopped;
            return Ok(vec![SpecPatch::Worker(w, "dependency_failed")]);
        }
        if pods >= s.run.spec.max_parallel_pods
            || deps.len() != w.spec.depends_on.len()
            || deps
                .iter()
                .any(|o| o.status.phase != WorkerPhase::Succeeded)
        {
            continue;
        }
        if s.run
            .spec
            .policy
            .uses
            .iter()
            .any(|name| !c.services.contains_key(name))
        {
            continue;
        }
        let Some(host) = host(c, &s.run.spec.policy) else {
            continue;
        };
        w.spec.controller_id = host;
        for dep in deps {
            w.spec.inputs.extend(dep.status.outputs.clone());
        }
        for name in &s.run.spec.policy.uses {
            if let Some(url) = mesh_policy::pinned(s, name)
                && c.services.get(name).is_some_and(|current| current != url)
            {
                return Ok(graph_engine::fail(
                    s,
                    "service address changed; redeploy the consumer",
                ));
            }
        }
        // A policy advertises one socket. Keep its owner on the same root
        // worker and entry across epochs, even if placement order changes.
        let mut listener = if s.run.spec.workload_kind == WorkloadKind::Daemon
            && w.spec.parent_worker_id.is_none()
        {
            let previous = s.agents.iter().find(|a| a.spec.service_endpoint.is_some());
            s.run.spec.policy.endpoint.clone().filter(|_| {
                previous.is_none_or(|a| {
                    s.workers.iter().any(|old| {
                        old.meta.id == a.spec.worker_id
                            && old.spec.local_id == w.spec.local_id
                            && old.spec.node_id == w.spec.node_id
                    })
                })
            })
        } else {
            None
        };
        let entries = &w.spec.routing.entry_agents;
        let mut patches = vec![];
        for (idx, a) in s.agents_for(&w).enumerate() {
            if if entries.is_empty() {
                idx != 0
            } else {
                !entries.contains(&a.spec.name)
            } {
                continue;
            }
            let mut entry = a.clone();
            entry.spec.service_endpoint = listener.take();
            entry.spec.relation = Some(mesh_policy::relation(s, c, &w, a));
            let node = s
                .nodes
                .iter()
                .find(|n| n.meta.id == w.spec.node_id)
                .ok_or_else(|| Error::invalid("unknown node"))?;
            entry.spec.keep_alive =
                s.run.spec.workload_kind == WorkloadKind::Daemon
                    || a.spec.backend_ref != "script"
                    || node.spec.contract.verifier.is_some()
                    || a.spec
                        .granted_tools
                        .iter()
                        .any(|g| g.starts_with("invoke_sop:"))
                    || s.run.spec.edges.iter().any(|e| {
                        e.when == Some(BriefStatus::Revise) && e.to.contains(&node.spec.name)
                    });
            patches.push(graph_engine::wake(
                entry,
                &w,
                w.spec.goal.clone(),
                None,
                "wake_entry_agent",
            ));
        }
        if c.active_containers.saturating_add(patches.len()) > c.max_concurrent_containers {
            continue;
        }
        w.spec.allocated = true;
        patches.push(SpecPatch::Worker(w, "worker_allocated"));
        return Ok(patches);
    }
    Ok(vec![])
}

fn lost(s: &RunSnapshot, controller: &str) -> Vec<SpecPatch> {
    let mut patches = graph_engine::fail(s, "lost controller");
    for p in &mut patches {
        if let SpecPatch::Worker(w, _) = p
            && w.spec.controller_id == controller
        {
            w.spec.controller_lost = true;
        }
    }
    patches
}
