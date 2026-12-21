//! Turn-boundary intent decisions. Each intent and its side effects commit together.
use super::*;
use crate::core::protocol::{graph::validate_worker_templates, primitives::*};

pub(super) fn next(s: &RunSnapshot, c: &ClusterView) -> Result<Vec<SpecPatch>> {
    for record in &s.intents {
        use PrimitiveIntent::*;
        let sender = match &record.intent {
            Fork { from_agent_id, .. }
            | Merge { from_agent_id, .. }
            | Mention { from_agent_id, .. }
            | Expand { from_agent_id, .. } => from_agent_id,
        };
        let w = s
            .workers
            .iter()
            .find(|w| w.meta.id == record.worker_id)
            .ok_or_else(|| Error::invalid("unknown worker"))?;
        if let PrimitiveIntent::Fork {
            bind_to_agent: Some(target),
            ..
        } = &record.intent
            && s.agents_for(w).any(|a| {
                a.meta.id == *target
                    && matches!(a.status.phase, AgentPhase::Starting | AgentPhase::Active)
            })
        {
            continue;
        }
        let a = s.agents_for(w).find(|a| a.meta.id == *sender);
        let live_service_mention = matches!(record.intent, Mention { .. })
            && a.is_some_and(|a| {
                a.spec.service_endpoint.is_some()
                    && a.status.phase == AgentPhase::Active
                    && a.spec
                        .pending_input
                        .as_ref()
                        .is_none_or(|input| a.status.delivered_seq >= input.seq)
            });
        if w.spec.pending_merge.is_some()
            || (!live_service_mention
                && a.is_some_and(|a| {
                    matches!(a.status.phase, AgentPhase::Starting | AgentPhase::Active)
                        || a.spec
                            .pending_input
                            .as_ref()
                            .is_some_and(|input| a.status.delivered_seq < input.seq)
                }))
        {
            continue;
        }
        // Keep the original intent queued until the recipient has actually processed
        // its turn and any child report. A wake replaces the one pending input.
        if let Mention {
            target,
            impact: SignalImpact::AltersNextDecision,
            ..
        } = &record.intent
            && s.agents_for(w).any(|peer| {
                peer.meta.id != *sender
                    && matches_target(&peer.meta.id, &peer.spec.name, &peer.spec.role, target)
                    && defer_mention(s, peer)
            })
        {
            continue;
        }
        let result = match a {
            Some(a)
                if !matches!(a.status.phase, AgentPhase::Failed | AgentPhase::Unknown)
                    && !w.status.phase.is_terminal() =>
            {
                apply(s, c, w.clone(), a, record)
            }
            _ => Err(Error::invalid(
                "discarded: sender turn failed sandbox or execution check",
            )),
        };
        let mut patches = match result {
            Ok(p) => p,
            Err(e) => {
                return Ok(vec![SpecPatch::Resolve(
                    record.intent_id.clone(),
                    Some(e.message),
                )]);
            }
        };
        patches.push(SpecPatch::Resolve(record.intent_id.clone(), None));
        return Ok(patches);
    }
    Ok(vec![])
}
fn defer_mention(s: &RunSnapshot, a: &Agent) -> bool {
    !a.status.phase.is_quiescent()
        || a.status.phase == AgentPhase::Failed
        || a.spec
            .pending_input
            .as_ref()
            .is_some_and(|i| i.seq > a.status.delivered_seq)
        || a.status
            .sync
            .as_ref()
            .and_then(|v| v.last_exit.as_ref())
            .is_some_and(|e| !matches!(e.output.brief.status, BriefStatus::Ready | BriefStatus::Ok))
        || s.children.iter().any(|ch| {
            ch.spec.waiting_agent_id.as_ref() == Some(&a.meta.id)
                && !a.spec.resumed_children.contains(&ch.meta.id)
        })
}

fn apply(
    s: &RunSnapshot,
    c: &ClusterView,
    mut w: Worker,
    a: &Agent,
    r: &IntentRecord,
) -> Result<Vec<SpecPatch>> {
    use PrimitiveIntent::*;
    let mut patches = vec![];
    match r.intent.clone() {
        Fork {
            branch_name,
            base_rev,
            bind_to_agent,
            ..
        } => {
            if let Some(id) = &bind_to_agent {
                let mut target = s
                    .agents_for(&w)
                    .find(|x| x.meta.id == *id)
                    .ok_or_else(|| Error::unauthorized("foreign fork target"))?
                    .clone();
                target.spec.mount_branch = branch_name.clone();
                patches.push(SpecPatch::Agent(target, "bind_forked_branch"));
            }
            w.spec.branches.insert(
                branch_name.clone(),
                BranchSpec {
                    name: branch_name,
                    base_rev,
                    owner_agent_id: bind_to_agent,
                },
            );
            patches.push(SpecPatch::Worker(w, "fork_branch"));
        }
        Merge {
            from_agent_id,
            source_branch,
            target_branch,
            expected_main_rev,
            summary,
            outputs,
            output_files,
            seal_pod,
            ..
        } => {
            let mergers = &w.spec.routing.mergers;
            if !w.spec.permissions.allow_merge
                || !(mergers.is_empty()
                    || mergers.contains(&a.spec.name)
                    || mergers.contains(&a.spec.role))
            {
                return Err(Error::unauthorized("unauthorized merger"));
            }
            if (seal_pod && target_branch != "main")
                || (!seal_pod && (!outputs.is_empty() || !output_files.is_empty()))
            {
                return Err(Error::invalid("only a main seal can publish outputs"));
            }
            w.spec.check = if seal_pod && w.spec.parent_worker_id.is_none() {
                s.nodes
                    .iter()
                    .find(|n| n.meta.id == w.spec.node_id && n.spec.contract.verifier.is_some())
                    .map(|n| n.spec.contract.clone())
            } else {
                None
            };
            w.spec.decision = None;
            w.spec.pending_merge = Some(PendingMergeSpec {
                request_id: r.intent_id.clone(),
                from_agent_id,
                source_branch,
                target_branch,
                expected_main_rev,
                summary,
                outputs,
                output_files,
                seal_pod,
            });
            patches.push(SpecPatch::Worker(w, "schedule_merge"));
        }
        Mention {
            target,
            summary,
            detail,
            branch_ref,
            impact,
            ..
        } => {
            let mid = format!("mem-{}", r.intent_id);
            patches.push(SpecPatch::Memory(MemoryEntry {
                memory_id: mid.clone(),
                run_id: r.run_id.clone(),
                node_id: r.node_id.clone(),
                worker_id: Some(w.meta.id.clone()),
                agent_id: Some(a.meta.id.clone()),
                branch: branch_ref.clone(),
                tag: "mention".into(),
                summary: detail.map_or_else(|| summary.clone(), |d| format!("{summary} — {d}")),
                content_ref: None,
                created_at: r.created_at.clone(),
            }));
            let action = classify_signal(impact);
            if action != MailDeliveryAction::SilentIndexOnly {
                for mut peer in s
                    .agents_for(&w)
                    .filter(|x| {
                        x.meta.id != a.meta.id
                            && matches_target(&x.meta.id, &x.spec.name, &x.spec.role, &target)
                    })
                    .cloned()
                {
                    if w.spec
                        .routing
                        .allowed_mentions
                        .get(&a.spec.name)
                        .is_some_and(|names| !names.contains(&peer.spec.name))
                    {
                        return Err(Error::unauthorized("mention not permitted"));
                    }
                    if action == MailDeliveryAction::PreemptStop {
                        peer.spec.desired = DesiredState::Stopped;
                        patches.push(SpecPatch::StopContainer(peer));
                    } else {
                        if peer.spec.initial_input.is_none() && peer.status.sync.is_none() {
                            peer.spec.relation = Some(mesh_policy::relation(s, c, &w, &peer));
                            peer.spec.keep_alive = true;
                        } else if !peer.spec.keep_alive
                            || peer.spec.desired == DesiredState::Stopped
                            || peer.status.phase == AgentPhase::Stopped
                        {
                            return Err(Error::invalid(
                                "mention cannot reactivate a completed container",
                            ));
                        }
                        let mut patch =
                            graph_engine::wake(peer, &w, summary.clone(), None, "route_mention");
                        if let SpecPatch::Agent(t, _) = &mut patch
                            && let Some(m) = t.spec.inbox.last_mut()
                        {
                            m.memory_id = Some(mid.clone());
                            m.from = a.spec.name.clone();
                            m.branch_ref = branch_ref.clone();
                            m.impact = impact;
                        }
                        patches.push(patch);
                    }
                }
            }
        }
        Expand {
            children,
            join_rule,
            ..
        } => {
            if !w.spec.permissions.allow_expand || w.spec.awaiting_children {
                return Err(Error::unauthorized("cannot expand"));
            }
            validate_worker_templates(&children, &w.spec.remaining_quota)?;
            let instance = w
                .meta
                .id
                .strip_prefix(&format!("{}:", w.spec.node_id))
                .ok_or_else(|| Error::invalid("unscoped worker"))?;
            let prefix = format!("{instance}:sub");
            for mut child in children {
                if !child.permissions.is_subset_of(&w.spec.permissions)
                    || child.agents.iter().any(|ca| {
                        !write_paths_within(&ca.write_paths, &a.spec.write_paths)
                            || !host_tools_within(
                                &ca.host_tools,
                                &a.spec.host_tools,
                                w.spec.permissions.allow_shell,
                            )
                            || (!child.permissions.allowed_tools.contains("*")
                                && ca
                                    .granted_tools
                                    .iter()
                                    .any(|g| !child.permissions.allowed_tools.contains(g)))
                    })
                {
                    return Err(Error::unauthorized("child exceeds parent grants"));
                }
                w.spec.remaining_quota = w.spec.remaining_quota.deduct(&child.quota)?;
                let deps = child
                    .depends_on
                    .iter()
                    .map(|id| format!("{}:{prefix}:{id}", w.spec.node_id))
                    .collect();
                child.local_id = format!("{prefix}:{}", child.local_id);
                let (mut cw, agents) = crate::core::api::build_pod(
                    &r.run_id,
                    &r.node_id,
                    Some(w.meta.id.clone()),
                    Some(a.meta.id.clone()),
                    child,
                    deps,
                    w.spec.inputs.clone(),
                    &w.spec.controller_id,
                    &r.created_at,
                );
                if s.workers
                    .iter()
                    .any(|existing| existing.meta.id == cw.meta.id)
                {
                    return Err(Error::invalid("duplicate child id"));
                }
                cw.spec.epoch = w.spec.epoch;
                patches.push(SpecPatch::Spawn(cw, agents));
            }
            w.spec.child_join = join_rule;
            w.spec.awaiting_children = true;
            patches.push(SpecPatch::Worker(w, "expand_sub_workers"));
        }
    }
    Ok(patches)
}

fn write_paths_within(child_paths: &[String], parent_paths: &[String]) -> bool {
    if child_paths.is_empty() {
        return true;
    }
    if parent_paths.is_empty() {
        return false;
    }
    if parent_paths.iter().any(|p| p == "*" || p == "**") {
        return true;
    }
    child_paths.iter().all(|cpat| {
        if cpat == "*" || cpat == "**" {
            return false;
        }
        if let Some(cprefix) = cpat.strip_suffix("/**") {
            parent_paths.iter().any(|ppat| {
                ppat.strip_suffix("/**")
                    .is_some_and(|pp| cprefix == pp || cprefix.starts_with(&format!("{pp}/")))
            })
        } else {
            parent_paths.iter().any(|ppat| {
                if let Some(pp) = ppat.strip_suffix("/**") {
                    cpat == pp || cpat.starts_with(&format!("{pp}/"))
                } else {
                    cpat == ppat
                }
            })
        }
    })
}

fn host_tools_within(child_tools: &[String], parent_tools: &[String], allow_shell: bool) -> bool {
    if !allow_shell
        && child_tools.iter().any(|t| {
            matches!(
                t.to_ascii_lowercase().as_str(),
                "bash" | "sh" | "run_command"
            )
        })
    {
        return false;
    }
    if child_tools.is_empty() || parent_tools.iter().any(|t| t == "*") {
        return true;
    }
    child_tools
        .iter()
        .all(|ct| parent_tools.iter().any(|pt| pt.eq_ignore_ascii_case(ct)))
}

fn matches_target(id: &str, name: &str, role: &str, target: &MentionTarget) -> bool {
    match target {
        MentionTarget::AgentName(n) => name == n || id == n,
        MentionTarget::Role(r) => role == r,
        MentionTarget::All => true,
    }
}

pub(super) fn wake_envelope(seq: u64, from: &str, summary: String) -> MailEnvelope {
    MailEnvelope {
        seq,
        from: from.to_owned(),
        summary,
        memory_id: None,
        branch_ref: None,
        impact: SignalImpact::AltersNextDecision,
    }
}
