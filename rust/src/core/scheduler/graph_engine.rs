//! Pure graph transitions. A patch batch is a single atomic state transition.
use super::*;
use crate::core::protocol::{
    cri::{ActivationInput, ContainerState},
    model::ArtifactRef,
};
use std::collections::BTreeSet;

impl SchedulerPlugin for DefaultScheduler {
    fn name(&self) -> &str {
        "default"
    }
    fn reconcile(&self, s: &RunSnapshot, c: &ClusterView) -> Result<Vec<SpecPatch>> {
        let mut run = s.run.clone();
        if run.status.phase.is_terminal() || run.spec.desired == DesiredRunState::Draft {
            return Ok(vec![]);
        }
        if run.spec.desired == DesiredRunState::Cancelled {
            let mut p = stop_all(s);
            if s.workers.iter().all(|w| w.status.phase.is_terminal()) {
                for mut n in s
                    .nodes
                    .iter()
                    .filter(|n| !n.status.phase.is_terminal())
                    .cloned()
                {
                    n.status.phase = NodePhase::Cancelled;
                    p.push(SpecPatch::Node(n, "node_cancelled"));
                }
                run.status.phase = RunPhase::Cancelled;
                p.push(SpecPatch::Run(run, "run_cancelled"));
            }
            return Ok(p);
        }
        if run.spec.desired == DesiredRunState::Paused {
            if run.status.phase == RunPhase::Paused {
                return Ok(vec![]);
            }
            run.status.phase = RunPhase::Paused;
            return Ok(vec![SpecPatch::Run(run, "run_paused")]);
        }
        if run.status.phase != RunPhase::Running {
            run.status.phase = RunPhase::Running;
            return Ok(vec![SpecPatch::Run(run, "run_started")]);
        }
        let guard = placement::guard(s, c);
        if !guard.is_empty() {
            return Ok(guard);
        }
        if let Some(patch) = undeliverable(s) {
            return Ok(vec![patch]);
        }
        let effects = intents::next(s, c)?;
        if !effects.is_empty() {
            return Ok(effects);
        }
        if let Some(patch) = teacher_step(s) {
            return Ok(vec![patch]);
        }
        let work = worker_step(s);
        if !work.is_empty() {
            return Ok(work);
        }
        for n in &s.nodes {
            if n.status.phase == NodePhase::Running {
                let effects = advance(s, n, c)?;
                if !effects.is_empty() {
                    return Ok(effects);
                }
            }
        }
        if s.nodes
            .iter()
            .all(|n| n.status.phase == NodePhase::Succeeded)
        {
            let Some(outputs) = resolve_run_outputs(&run, s.nodes.clone()) else {
                return Ok(fail(s, "missing run output"));
            };
            run.status.phase = RunPhase::Succeeded;
            run.status.outputs = outputs;
            for a in &s.agents {
                run.status.used_quota.accumulate(&a.status.usage);
            }
            return Ok(vec![SpecPatch::Run(run, "run_succeeded")]);
        }
        for n in &s.nodes {
            if n.status.phase == NodePhase::Pending && ready(s, n) {
                return promote(s, n, c);
            }
        }
        placement::allocate(s, c)
    }
}
// A receipt acknowledges admission only. Close queued messages explicitly
// when a gate, seal or stop precludes another safe turn.
fn pending_teacher(a: &Agent) -> bool {
    a.spec.pending_input.as_ref().is_some_and(|input| {
        input.seq > a.status.delivered_seq
            && a.status
                .sync
                .as_ref()
                .is_none_or(|sync| sync.input_seq < input.seq)
            && input.brief.action_hint.as_deref() == Some("teacher")
            && a.spec
                .inbox
                .last()
                .is_some_and(|mail| mail.seq == input.seq && mail.from == "teacher")
    })
}
fn retire_mail(a: &mut Agent) {
    // A wake has a sequence, but is not acknowledged until controller sync.
    if pending_teacher(a)
        && let Some(input) = a.spec.pending_input.take()
    {
        // The turn may already be inside agentd while status sync is in flight.
        a.spec
            .teacher_unconfirmed
            .extend(input.brief.refs.into_iter().map(|id| (input.seq, id)));
        a.spec.inbox.pop();
        // Preserve the high-water mark for the next scheduler wake.
        a.spec.inbox.push(intents::wake_envelope(
            input.seq,
            "scheduler",
            "teacher_undelivered".into(),
        ));
    }
    for msg in a.spec.teacher_queue.drain(..) {
        a.spec.teacher_undelivered.extend(msg.refs);
    }
}

fn undeliverable(s: &RunSnapshot) -> Option<SpecPatch> {
    for a in &s.agents {
        if a.spec.teacher_queue.is_empty() && !pending_teacher(a) {
            continue;
        }
        let sealed = s.workers.iter().any(|w| {
            w.meta.id == a.spec.worker_id
                && (w.status.phase.is_terminal()
                    || w.spec.pending_merge.as_ref().is_some_and(|pm| pm.seal_pod))
        });
        let blocked = a.status.sync.as_ref().is_some_and(|v| {
            v.state != ContainerState::Running
                && v.last_exit
                    .as_ref()
                    .is_some_and(|x| x.code != 0 || x.output.brief.status == BriefStatus::Blocked)
        });
        if sealed
            || blocked
            || s.nodes
                .iter()
                .any(|n| n.meta.id == a.spec.node_id && n.status.phase.is_terminal())
        {
            let mut next = a.clone();
            retire_mail(&mut next);
            return Some(SpecPatch::Agent(next, "teacher_undelivered"));
        }
    }
    None
}

// Do not displace scheduler feedback, a waiting child, or a failed/gated receipt.
fn teacher_step(s: &RunSnapshot) -> Option<SpecPatch> {
    for a in &s.agents {
        if a.spec.teacher_queue.is_empty()
            || !s
                .nodes
                .iter()
                .any(|n| n.meta.id == a.spec.node_id && n.status.phase == NodePhase::Running)
            || a.spec.desired != DesiredState::Running
            || !a.spec.keep_alive
        {
            continue;
        }
        let Some(sync) = &a.status.sync else { continue };
        if sync.state != ContainerState::Idle
            || a.spec
                .pending_input
                .as_ref()
                .is_some_and(|i| i.seq > sync.input_seq)
            || sync.last_exit.as_ref().is_some_and(|x| {
                x.code != 0
                    || !matches!(x.output.brief.status, BriefStatus::Ready | BriefStatus::Ok)
            })
            || s.children.iter().any(|ch| {
                ch.spec.waiting_agent_id.as_ref() == Some(&a.meta.id)
                    && !a.spec.resumed_children.contains(&ch.meta.id)
            })
        {
            continue;
        }
        let w = s.workers.iter().find(|w| w.meta.id == a.spec.worker_id)?;
        if !w.spec.allocated
            || w.spec.desired != DesiredState::Running
            || w.status.phase.is_terminal()
            || w.spec.pending_merge.is_some()
            || w.spec.awaiting_children
            || w.status.conflict_seq > w.spec.ack_conflict_seq
        {
            continue;
        }
        let mut next = a.clone();
        let msg = next.spec.teacher_queue.pop_front()?;
        let mut patch = wake(next, w, msg.summary.clone(), Some(msg), "teacher_wake");
        if let SpecPatch::Agent(agent, _) = &mut patch
            && let Some(mail) = agent.spec.inbox.last_mut()
        {
            mail.from = "teacher".into();
        }
        return Some(patch);
    }
    None
}

fn brief(kind: BriefKind, status: BriefStatus, msg: &str) -> ControlBrief {
    ControlBrief {
        kind,
        status,
        summary: msg.chars().take(200).collect(),
        action_hint: None,
        checkpoints: vec![],
        refs: vec![],
    }
}
pub(super) fn wake(
    mut a: Agent,
    w: &Worker,
    msg: String,
    control: Option<ControlBrief>,
    reason: &'static str,
) -> SpecPatch {
    let seq = a
        .spec
        .inbox
        .last()
        .map_or(0, |m| m.seq)
        .max(a.status.delivered_seq)
        .saturating_add(1);
    let input = ActivationInput {
        seq,
        brief: control.unwrap_or_else(|| brief(BriefKind::Dispatch, BriefStatus::Ready, &msg)),
        artifacts: w
            .spec
            .inputs
            .iter()
            .chain(&w.spec.joined_outputs)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };
    a.spec.initial_input.get_or_insert_with(|| input.clone());
    a.spec.pending_input = Some(input);
    a.spec
        .inbox
        .push(intents::wake_envelope(seq, "scheduler", msg));
    a.spec.desired = DesiredState::Running;
    SpecPatch::Agent(a, reason)
}
fn stop(s: &RunSnapshot, w: &Worker, why: &'static str) -> Vec<SpecPatch> {
    let mut p = vec![];
    if w.spec.desired != DesiredState::Stopped {
        let mut next = w.clone();
        next.spec.desired = DesiredState::Stopped;
        p.push(SpecPatch::Worker(next, why));
    }
    for mut a in s
        .agents_for(w)
        .filter(|a| a.spec.desired != DesiredState::Stopped)
        .cloned()
    {
        retire_mail(&mut a);
        a.spec.desired = DesiredState::Stopped;
        p.push(SpecPatch::StopContainer(a));
    }
    p
}
fn stop_tree(s: &RunSnapshot, w: &Worker, why: &'static str) -> Vec<SpecPatch> {
    let mut patches = stop(s, w, why);
    for child in s
        .workers
        .iter()
        .filter(|ch| ch.spec.parent_worker_id.as_ref() == Some(&w.meta.id))
    {
        patches.extend(stop_tree(s, child, why));
    }
    patches
}
fn stop_all(s: &RunSnapshot) -> Vec<SpecPatch> {
    s.workers
        .iter()
        .flat_map(|w| stop(s, w, "reclaim"))
        .collect()
}
pub(super) fn fail(s: &RunSnapshot, why: &str) -> Vec<SpecPatch> {
    let mut p = stop_all(s);
    for mut n in s
        .nodes
        .iter()
        .filter(|n| !n.status.phase.is_terminal())
        .cloned()
    {
        n.status.phase = NodePhase::Failed;
        n.status.failure_reason = Some(why.into());
        n.status.brief_refs.clear();
        n.status.brief = Some(brief(BriefKind::Report, BriefStatus::Failed, why));
        p.push(SpecPatch::Node(n, "node_failed"));
    }
    let mut r = s.run.clone();
    r.status.phase = RunPhase::Failed;
    p.push(SpecPatch::Run(r, "run_failed"));
    p
}
fn worker_step(s: &RunSnapshot) -> Vec<SpecPatch> {
    for mut w in s
        .workers
        .iter()
        .filter(|w| {
            w.spec.desired == DesiredState::Running
                && w.spec.allocated
                && !w.status.phase.is_terminal()
        })
        .cloned()
    {
        if let Some(candidate) = &w.status.candidate
            && w.spec.decision.is_none()
        {
            w.spec.decision = Some(candidate.error.is_none());
            return vec![SpecPatch::Worker(w, "judge_candidate")];
        }
        if w.spec.pending_merge.is_some() {
            continue;
        }
        let agents: Vec<_> = s.agents_for(&w).cloned().collect();
        if agents.is_empty() {
            continue;
        }
        if s.nodes
            .iter()
            .any(|n| n.meta.id == w.spec.node_id && n.status.phase == NodePhase::Succeeded)
        {
            continue;
        }
        if w.spec.awaiting_children {
            let children: Vec<_> = s
                .workers
                .iter()
                .filter(|ch| ch.spec.parent_worker_id.as_ref() == Some(&w.meta.id))
                .collect();
            let mut p = vec![];
            let msg = if let Some(outputs) = check_join(&children, w.spec.child_join) {
                for ch in children.iter().filter(|ch| !ch.status.phase.is_terminal()) {
                    p.extend(stop_tree(s, ch, "preempt_sibling"));
                }
                let paths: Vec<_> = outputs
                    .keys()
                    .map(|k| format!("inputs/joined/{}", safe_join_slug(k)))
                    .collect();
                w.spec.joined_outputs.extend(outputs);
                format!("sub-workers joined: {paths:?}")
            } else if !children.is_empty()
                && children.iter().all(|ch| ch.status.phase.is_terminal())
            {
                "sub-workers terminated without satisfying join rule".into()
            } else {
                continue;
            };
            w.spec.awaiting_children = false;
            if let Some(a) = agents.iter().find(|a| {
                children
                    .iter()
                    .any(|ch| ch.spec.parent_agent_id.as_ref() == Some(&a.meta.id))
            }) {
                p.push(wake(a.clone(), &w, msg, None, "resume_after_join"));
            }
            p.push(SpecPatch::Worker(w, "join_sub_workers"));
            return p;
        }
        if w.status.phase != WorkerPhase::Running {
            continue;
        }
        for a in &agents {
            if let Some(child) = s.children.iter().find(|ch| {
                ch.spec.waiting_agent_id.as_ref() == Some(&a.meta.id)
                    && ch.status.phase.is_terminal()
                    && !a.spec.resumed_children.contains(&ch.meta.id)
            }) && a.status.phase.is_quiescent()
            {
                let mut a = a.clone();
                a.spec.resumed_children.insert(child.meta.id.clone());
                let msg = format!("{} {:?}", child.meta.id, child.status.phase);
                let status = if child.status.phase == RunPhase::Succeeded {
                    BriefStatus::Ok
                } else {
                    BriefStatus::Failed
                };
                w.spec.joined_outputs.extend(child.status.outputs.clone());
                return vec![
                    wake(
                        a,
                        &w,
                        msg.clone(),
                        Some(brief(BriefKind::Report, status, &msg)),
                        "child_run_completed",
                    ),
                    SpecPatch::Worker(w, "join_child_run"),
                ];
            }
        }
        if s.children.iter().any(|ch| {
            !ch.status.phase.is_terminal()
                && agents
                    .iter()
                    .any(|a| ch.spec.waiting_agent_id.as_ref() == Some(&a.meta.id))
        }) {
            continue;
        }
        let target = agents[select_feedback_agent_idx(&w, &agents)].clone();
        if w.status.conflict_seq > w.spec.ack_conflict_seq {
            if target
                .status
                .sync
                .as_ref()
                .is_some_and(|v| v.state != ContainerState::Idle)
            {
                return fail(s, "merge rejected on terminal session");
            }
            if w.spec.ack_conflict_seq >= w.spec.max_unsealed_idle_nudges.unwrap_or(3) as u64
                && target.status.sync.is_some()
            {
                return fail(s, "repair budget exhausted");
            }
            let diag = w
                .status
                .merge_conflicts
                .iter()
                .flat_map(|x| x.conflicting_paths.iter().cloned())
                .collect::<Vec<_>>()
                .join(" | ");
            w.spec.ack_conflict_seq = w.status.conflict_seq;
            return vec![
                wake(
                    target,
                    &w,
                    format!("merge rejected (reverted): {diag}"),
                    Some(brief(BriefKind::Verdict, BriefStatus::Revise, &diag)),
                    "merge_feedback_wake",
                ),
                SpecPatch::Worker(w, "ack_merge_conflict"),
            ];
        }
        let Some(max) = w.spec.max_unsealed_idle_nudges else {
            continue;
        };
        if s.intents.iter().any(|i| i.worker_id == w.meta.id)
            || !agents.iter().any(|a| a.status.delivered_seq > 0)
            || agents.iter().any(|a| {
                !a.status.phase.is_quiescent()
                    || a.spec
                        .inbox
                        .last()
                        .is_some_and(|m| m.seq > a.status.delivered_seq)
                    || a.spec.backend_ref == "script"
            })
        {
            continue;
        }
        if w.spec.idle_nudges_sent >= max {
            return stop_tree(s, &w, "reclaim_stalled_pod");
        }
        w.spec.idle_nudges_sent += 1;
        return vec![
            wake(
                target,
                &w,
                "Stage not sealed. Contact a peer or merge(seal_pod=true).".into(),
                None,
                "stall_nudge_wake",
            ),
            SpecPatch::Worker(w, "record_stall_nudge"),
        ];
    }
    vec![]
}
fn forward(edge: &crate::core::protocol::graph::RouteEdge) -> bool {
    matches!(edge.when, None | Some(BriefStatus::Ok))
}
fn ready(s: &RunSnapshot, n: &Node) -> bool {
    (n.spec.start_gate.is_none() || n.status.gate_approved)
        && n.spec.dependencies.iter().all(|id| {
            s.nodes
                .iter()
                .any(|x| x.meta.id == *id && x.status.phase == NodePhase::Succeeded)
        })
        && s.run
            .spec
            .edges
            .iter()
            .filter(|e| forward(e) && e.to.contains(&n.spec.name))
            .all(|e| {
                e.from.iter().all(|name| {
                    s.node(name)
                        .is_some_and(|x| x.status.phase == NodePhase::Succeeded)
                })
            })
}
fn promote(s: &RunSnapshot, n: &Node, c: &ClusterView) -> Result<Vec<SpecPatch>> {
    let mut inputs = BTreeMap::new();
    for (k, src) in &n.spec.inputs {
        let val = match src {
            InputSource::Literal(a) => Some(a),
            InputSource::RunInput(key) => s.run.spec.inputs.get(key),
            InputSource::NodeOutput { node_id, key } => s
                .nodes
                .iter()
                .find(|x| x.meta.id == *node_id)
                .and_then(|x| x.status.outputs.get(key)),
        };
        let Some(val) = val else {
            return Ok(fail(s, "missing input"));
        };
        inputs.insert(k.clone(), val.clone());
    }
    for e in s
        .run
        .spec
        .edges
        .iter()
        .filter(|e| forward(e) && e.to.contains(&n.spec.name))
    {
        for name in &e.from {
            if let Some(up) = s.node(name) {
                for (key, art) in &up.status.outputs {
                    if e.key_map.is_empty() || e.key_map.contains_key(key) {
                        inputs
                            .entry(e.key_map.get(key).unwrap_or(key).clone())
                            .or_insert_with(|| art.clone());
                    }
                }
            }
        }
    }
    let Some(host) = placement::host(c, &s.run.spec.policy) else {
        return Ok(vec![]);
    };
    let mut p = vec![];
    let suffix = if n.status.epoch == 0 {
        String::new()
    } else {
        format!(":epoch{}", n.status.epoch)
    };
    for mut tpl in n.spec.root_workers.clone() {
        let deps = tpl
            .depends_on
            .iter()
            .map(|id| format!("{}:{id}{suffix}", n.meta.id))
            .collect();
        let local = tpl.local_id.clone();
        tpl.local_id.push_str(&suffix);
        let (mut w, mut agents) = crate::core::api::build_pod(
            &s.run.meta.id,
            &n.meta.id,
            None,
            None,
            tpl,
            deps,
            inputs.clone(),
            &host,
            &s.run.meta.created_at,
        );
        w.spec.epoch = n.status.epoch;
        w.spec.local_id = local;
        w.spec.volumes = s.run.spec.policy.volumes.clone();
        for a in &mut agents {
            a.spec.relation = Some(mesh_policy::relation(s, c, &w, a));
        }
        p.push(SpecPatch::Spawn(w, agents));
    }
    let mut next = n.clone();
    next.status.frozen_inputs = Some(inputs);
    next.status.phase = NodePhase::Running;
    p.push(SpecPatch::Node(next, "node_promoted"));
    Ok(p)
}
fn downstream(s: &RunSnapshot, scope: &mut BTreeSet<String>) {
    loop {
        let count = scope.len();
        for e in s.run.spec.edges.iter().filter(|e| forward(e)) {
            if e.from.iter().any(|name| scope.contains(name)) {
                scope.extend(e.to.iter().cloned());
            }
        }
        for node in &s.nodes {
            if node.spec.dependencies.iter().any(|id| {
                s.nodes
                    .iter()
                    .any(|p| p.meta.id == *id && scope.contains(&p.spec.name))
            }) {
                scope.insert(node.spec.name.clone());
            }
        }
        if count == scope.len() {
            break;
        }
    }
}
fn active_loop(s: &RunSnapshot, target: &str, finished: &str) -> bool {
    // Any live judge can revive an earlier judge. Follow all such return paths.
    let mut live: BTreeSet<_> = s
        .nodes
        .iter()
        .filter(|n| n.spec.name != finished && !n.status.phase.is_terminal())
        .map(|n| n.spec.name.clone())
        .collect();
    loop {
        let old = live.len();
        for (i, e) in
            s.run.spec.edges.iter().enumerate().filter(|(_, e)| {
                matches!(e.when, Some(BriefStatus::Revise | BriefStatus::Rollback))
            })
        {
            if e.from.iter().any(|src| {
                live.contains(src.as_str())
                    && s.node(src).is_some_and(|n| {
                        n.status.rounds.get(&i).copied().unwrap_or(0) < e.max_rounds.unwrap_or(1)
                    })
            }) {
                if e.when == Some(BriefStatus::Revise) && e.to.iter().any(|name| name == target) {
                    return true;
                }
                live.extend(e.to.iter().cloned());
            }
        }
        downstream(s, &mut live);
        if live.len() == old {
            return false;
        }
    }
}
fn advance(s: &RunSnapshot, n: &Node, c: &ClusterView) -> Result<Vec<SpecPatch>> {
    let mut roots: Vec<Worker> = s.roots(n).cloned().collect();
    let mut report = None;
    let mut report_refs = BTreeMap::new();
    // A short-lived sibling must not reset the whole node before the
    // service has finished checking its listener or reported a bind failure.
    if s.run.spec.workload_kind == WorkloadKind::Daemon
        && let Some((worker, owner)) = roots
            .iter()
            .filter(|w| w.spec.desired == DesiredState::Running)
            .find_map(|w| {
                s.agents_for(w)
                    .find(|a| {
                        a.spec.service_endpoint.is_some() && a.spec.desired == DesiredState::Running
                    })
                    .map(|a| (w, a))
            })
    {
        if let Some(exit) = owner
            .status
            .sync
            .as_ref()
            .and_then(|state| state.last_exit.as_ref())
            && exit.code == SERVICE_BIND_FAILURE
            && let Some(reason) = &exit.reason
        {
            return Ok(fail(s, reason));
        }
        if owner
            .status
            .sync
            .as_ref()
            .is_none_or(|state| state.state == ContainerState::Created)
        {
            // Terminal workers are no longer polled by the controller.
            if worker.status.phase.is_terminal() {
                return Ok(fail(
                    s,
                    worker
                        .status
                        .failure_reason
                        .as_deref()
                        .unwrap_or("worker stopped before service readiness"),
                ));
            }
            return Ok(vec![]);
        }
    }
    let mut waiting_backoff = false;
    for w in &mut roots {
        if s.run.spec.workload_kind == WorkloadKind::Daemon {
            // An exited daemon has no next turn. Recreate its sandbox after a short backoff.
            if w.spec.desired == DesiredState::Running {
                let entries = &w.spec.routing.entry_agents;
                for (idx, agent) in s.agents_for(w).enumerate() {
                    let is_entry = if entries.is_empty() {
                        idx == 0
                    } else {
                        entries.contains(&agent.spec.name)
                    };
                    let Some(state) = agent.status.sync.as_ref() else {
                        continue;
                    };
                    if matches!(
                        state.state,
                        ContainerState::Running | ContainerState::Created
                    ) || (!is_entry
                        && state.state == ContainerState::Idle
                        && state.last_exit.as_ref().is_some_and(|e| {
                            e.code == 0
                                && matches!(
                                    e.output.brief.status,
                                    BriefStatus::Ready | BriefStatus::Ok
                                )
                        }))
                    {
                        continue;
                    }
                    if c.now_ms.saturating_sub(state.state_since_ms) >= 1000 {
                        return Ok(reset_node(s, n));
                    }
                    waiting_backoff = true;
                }
            }
            continue;
        }
        if w.status.phase.is_terminal()
            || !w.spec.allocated
            || w.spec.pending_merge.is_some()
            || w.spec.awaiting_children
            || w.spec.desired == DesiredState::Stopped
        {
            continue;
        }
        let agents: Vec<_> = s
            .agents_for(w)
            .filter(|a| a.spec.desired == DesiredState::Running)
            .cloned()
            .collect();
        if agents.is_empty() {
            continue;
        }
        if s.children.iter().any(|ch| {
            !ch.status.phase.is_terminal()
                && agents
                    .iter()
                    .any(|a| ch.spec.waiting_agent_id.as_ref() == Some(&a.meta.id))
        }) {
            continue;
        }
        if agents.iter().any(|a| {
            a.status.sync.as_ref().is_none_or(|v| {
                a.spec
                    .pending_input
                    .as_ref()
                    .is_some_and(|i| v.input_seq < i.seq)
                    || matches!(v.state, ContainerState::Running | ContainerState::Created)
            })
        }) {
            continue;
        }
        let mut outputs = BTreeMap::new();
        let mut complete = true;
        for a in &agents {
            let Some(exit) = a.status.sync.as_ref().and_then(|v| v.last_exit.as_ref()) else {
                complete = false;
                break;
            };
            let control = &exit.output.brief;
            let refs = s.run.spec.brief_artifacts(
                &n.spec.name,
                &w.spec.local_id,
                &a.spec.name,
                &exit.output,
            );
            match control.status {
                BriefStatus::Failed => return Ok(fail(s, &control.summary)),
                BriefStatus::Ready => {
                    complete = false;
                    break;
                }
                BriefStatus::Blocked => {
                    if n.status.brief.as_ref() != Some(control) {
                        let mut node = n.clone();
                        node.status.gate_approved = false;
                        node.status.brief = Some(control.clone());
                        node.status.brief_refs = refs;
                        return Ok(vec![SpecPatch::Node(node, "gate_blocked")]);
                    }
                    if !n.status.gate_approved {
                        return Ok(vec![]);
                    }
                    report_refs.clear();
                    report = Some(brief(BriefKind::Verdict, BriefStatus::Ok, "gate approved"));
                }
                BriefStatus::Revise | BriefStatus::Rollback => {
                    return route_back(s, n, control, c, refs);
                }
                BriefStatus::Ok => {
                    report = Some(control.clone());
                    report_refs = refs;
                }
            }
            outputs.extend(exit.output.artifacts.clone());
            if a.spec.backend_ref != "script"
                && control.kind != BriefKind::Verdict
                && w.spec.permissions.allow_merge
                && a.spec
                    .granted_tools
                    .iter()
                    .any(|t| t == "merge" || t == "*")
            {
                complete = false;
            }
        }
        if complete {
            if n.spec.contract.verifier.is_some() {
                let mut candidate = w.clone();
                candidate.spec.decision = None;
                candidate.spec.check = Some(n.spec.contract.clone());
                candidate.spec.pending_merge = Some(PendingMergeSpec {
                    request_id: format!("{}-{}", agents[0].meta.id, agents[0].status.delivered_seq),
                    from_agent_id: agents[0].meta.id.clone(),
                    source_branch: agents[0].spec.mount_branch.clone(),
                    target_branch: "main".into(),
                    expected_main_rev: w.status.main_head_rev.clone(),
                    summary: "check outputs".into(),
                    outputs,
                    output_files: Default::default(),
                    seal_pod: true,
                });
                return Ok(vec![SpecPatch::Worker(candidate, "schedule_check")]);
            }
            // Project receipts into a local join view only. Only the controller publishes WorkerStatus.
            w.status.phase = WorkerPhase::Succeeded;
            w.status.outputs = outputs;
        }
    }
    if waiting_backoff {
        // A failed worker with a recorded exit will be replaced, not joined.
        return Ok(vec![]);
    }
    let refs: Vec<_> = roots.iter().collect();
    if let Some(outputs) = check_join(&refs, n.spec.root_join)
        && n.spec
            .contract
            .required_outputs
            .iter()
            .all(|k| outputs.contains_key(k))
    {
        let mut p = vec![];
        let mut node = n.clone();
        node.status.phase = NodePhase::Succeeded;
        node.status.outputs = outputs.clone();
        node.status.brief_refs = report_refs;
        node.status.brief =
            report.or_else(|| Some(brief(BriefKind::Verdict, BriefStatus::Ok, "accepted")));
        p.push(SpecPatch::Node(node, "node_succeeded"));
        for done in s
            .nodes
            .iter()
            .filter(|x| x.meta.id == n.meta.id || x.status.phase == NodePhase::Succeeded)
        {
            let keep = active_loop(s, &done.spec.name, &n.spec.name);
            for w in s
                .roots(done)
                .filter(|w| w.spec.desired != DesiredState::Stopped)
            {
                let winner = done.meta.id != n.meta.id
                    || roots.iter().any(|x| {
                        x.meta.id == w.meta.id && x.status.phase == WorkerPhase::Succeeded
                    });
                if keep && winner {
                    continue;
                }
                let mut effects = stop_tree(s, w, "release_scope");
                if winner
                    && !w.status.phase.is_terminal()
                    && let Some(SpecPatch::Worker(next, _)) = effects.first_mut()
                {
                    next.spec.completed = Some(if done.meta.id == n.meta.id {
                        outputs.clone()
                    } else {
                        done.status.outputs.clone()
                    });
                }
                p.extend(effects);
            }
        }
        return Ok(p);
    }
    if !roots.is_empty() && roots.iter().all(|w| w.status.phase.is_terminal()) {
        return Ok(fail(s, "root workers did not satisfy contract"));
    }
    Ok(vec![])
}
fn reset_node(s: &RunSnapshot, n: &Node) -> Vec<SpecPatch> {
    let mut p = vec![];
    for w in s
        .workers
        .iter()
        .filter(|w| w.spec.node_id == n.meta.id && w.spec.epoch == n.status.epoch)
    {
        p.extend(stop(s, w, "end_epoch"));
    }
    let mut next = n.clone();
    next.status.epoch = next.status.epoch.saturating_add(1);
    next.status.phase = NodePhase::Pending;
    next.status.gate_approved = false;
    next.status.outputs.clear();
    next.status.brief = None;
    next.status.brief_refs.clear();
    next.status.frozen_inputs = None;
    p.push(SpecPatch::Node(next, "new_epoch"));
    p
}
fn route_back(
    s: &RunSnapshot,
    n: &Node,
    b: &ControlBrief,
    c: &ClusterView,
    refs: BTreeMap<String, ArtifactRef>,
) -> Result<Vec<SpecPatch>> {
    if b.kind != BriefKind::Verdict {
        return Ok(fail(s, "expected verdict"));
    }
    let Some((idx, edge)) = s
        .run
        .spec
        .edges
        .iter()
        .enumerate()
        .find(|(_, e)| e.when == Some(b.status) && e.from.contains(&n.spec.name))
    else {
        return Ok(fail(s, "no return route"));
    };
    let round = n.status.rounds.get(&idx).copied().unwrap_or(0);
    if round >= edge.max_rounds.unwrap_or(1) {
        return Ok(fail(s, "max_rounds exceeded"));
    }
    let mut scope: BTreeSet<_> = edge.to.iter().cloned().collect();
    downstream(s, &mut scope);
    scope.insert(n.spec.name.clone());
    let mut p = vec![];
    let mut sends = 0;
    for x in s.nodes.iter().filter(|x| scope.contains(&x.spec.name)) {
        if b.status == BriefStatus::Revise && edge.to.contains(&x.spec.name) {
            let mut node = x.clone();
            node.status.phase = NodePhase::Running;
            node.status.outputs.clear();
            node.status.brief = Some(b.clone());
            node.status.brief_refs = refs.clone();
            for w in s.roots(x) {
                for a in s.agents_for(w).filter(|a| {
                    a.spec.desired == DesiredState::Running
                        && a.status
                            .sync
                            .as_ref()
                            .is_some_and(|v| v.state == ContainerState::Idle)
                }) {
                    p.push(wake(
                        a.clone(),
                        w,
                        b.summary.clone(),
                        Some(b.clone()),
                        "revise",
                    ));
                    sends += 1;
                }
            }
            p.push(SpecPatch::Node(node, "revise"));
        } else if x.status.phase != NodePhase::Pending {
            p.extend(reset_node(s, x));
        }
    }
    if b.status == BriefStatus::Revise && sends == 0 {
        return Ok(fail(s, "no live revision target"));
    }
    if sends + c.active_containers > c.max_concurrent_containers {
        return Ok(vec![]);
    }
    for patch in &mut p {
        if let SpecPatch::Node(x, _) = patch
            && x.meta.id == n.meta.id
        {
            x.status.rounds.insert(idx, round + 1);
            x.status.brief = Some(b.clone());
            x.status.brief_refs = refs.clone();
        }
    }
    Ok(p)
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
        let child_tag = w.meta.id.rsplit(':').next().unwrap_or(w.meta.id.as_str());
        for (k, v) in &w.status.outputs {
            if let Some(existing) = out.get(k)
                && existing != v
            {
                out.insert(format!("{child_tag}_{k}"), v.clone());
            } else {
                out.insert(k.as_str().to_owned(), v.clone());
            }
        }
    }
    Some(out)
}

fn safe_join_slug(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
