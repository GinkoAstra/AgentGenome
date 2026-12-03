//! Declarative `PrimitiveIntent` evaluation (`fork`, `merge`, `@`, `expand`) in `Scheduler`.
//! Consumes `IntentRecord` by value to eliminate redundant cloning.

use super::Scheduler;
use crate::core::protocol::entities::{
    AgentPhase, BranchSpec, DesiredState, JoinRule, PendingMergeSpec, WorkerTemplate,
};
use crate::core::protocol::graph::validate_worker_templates;
use crate::core::protocol::model::{ArtifactRef, new_id, now_rfc3339};
use crate::core::protocol::primitives::{
    IntentRecord, MailDeliveryAction, MailEnvelope, MemoryEntry, MentionTarget, PrimitiveIntent,
    SignalImpact, classify_signal,
};
use crate::core::protocol::{ErrorCode, Result};
use std::collections::BTreeMap;

impl Scheduler {
    pub(super) fn process_intents(&self, run_id: &str) -> Result<bool> {
        let pending = self.api.list_pending_intents(run_id)?;
        if pending.is_empty() {
            return Ok(false);
        }
        let mut any_applied = false;
        for record in pending {
            // Turn-boundary safe handoff: never apply Pod intents while sender is mid-turn,
            // and discard intents from turns that failed sandbox or exited with unknown tool state.
            let sender_id = match &record.intent {
                PrimitiveIntent::Fork { from_agent_id, .. }
                | PrimitiveIntent::Merge { from_agent_id, .. }
                | PrimitiveIntent::Mention { from_agent_id, .. }
                | PrimitiveIntent::Expand { from_agent_id, .. } => from_agent_id.as_str(),
            };
            if let Ok(sender) = self.api.get_agent(sender_id) {
                if matches!(
                    sender.status.phase,
                    AgentPhase::Starting | AgentPhase::Active
                ) {
                    continue;
                }
                if matches!(
                    sender.status.phase,
                    AgentPhase::Failed | AgentPhase::Unknown
                ) {
                    self.api.resolve_intent(
                        &self.actor(),
                        &record.intent_id,
                        Some("discarded: sender turn failed sandbox or execution check"),
                    )?;
                    any_applied = true;
                    continue;
                }
            }
            let intent_id = record.intent_id.as_str().to_owned();
            match self.apply_single_intent(record) {
                Ok(()) => {
                    self.api.resolve_intent(&self.actor(), &intent_id, None)?;
                    any_applied = true;
                }
                Err(err)
                    if matches!(
                        err.code,
                        ErrorCode::RevisionConflict | ErrorCode::Io | ErrorCode::Busy
                    ) =>
                {
                    return Err(err);
                }
                Err(err) => {
                    self.api
                        .resolve_intent(&self.actor(), &intent_id, Some(&err.message))?;
                    any_applied = true;
                }
            }
        }
        Ok(any_applied)
    }

    fn apply_single_intent(&self, record: IntentRecord) -> Result<()> {
        let intent_id = record.intent_id;
        match record.intent {
            PrimitiveIntent::Fork {
                worker_id,
                branch_name,
                base_rev,
                bind_to_agent,
                ..
            } => self.apply_fork(&worker_id, branch_name, base_rev, bind_to_agent),
            PrimitiveIntent::Merge {
                worker_id,
                from_agent_id,
                source_branch,
                target_branch,
                expected_main_rev,
                summary,
                outputs,
                output_files,
                seal_pod,
            } => self.apply_merge(
                intent_id,
                &worker_id,
                &from_agent_id,
                source_branch,
                target_branch,
                expected_main_rev,
                summary,
                outputs,
                output_files,
                seal_pod,
            ),
            PrimitiveIntent::Mention {
                worker_id,
                from_agent_id,
                target,
                summary,
                detail,
                branch_ref,
                impact,
            } => self.apply_mention(
                &worker_id,
                &from_agent_id,
                target,
                summary,
                detail,
                branch_ref,
                impact,
            ),
            PrimitiveIntent::Expand {
                worker_id,
                from_agent_id,
                children,
                join_rule,
            } => self.apply_expand(&worker_id, &from_agent_id, children, join_rule),
        }
    }

    fn apply_fork(
        &self,
        worker_id: &str,
        branch_name: String,
        base_rev: String,
        bind_to_agent: Option<String>,
    ) -> Result<()> {
        let mut worker = self.api.get_worker(worker_id)?;
        let rev = worker.meta.revision;
        let b_copy = branch_name.as_str().to_owned();
        worker.spec.branches.insert(
            b_copy,
            BranchSpec {
                name: branch_name.as_str().to_owned(),
                base_rev,
                owner_agent_id: bind_to_agent.as_deref().map(str::to_owned),
            },
        );
        self.api.update_worker_spec(
            &self.actor(),
            &worker.meta.id,
            &worker.spec,
            rev,
            "fork_branch",
        )?;
        if let Some(target_aid) = bind_to_agent {
            let mut agent = self.api.get_agent(&target_aid)?;
            let arev = agent.meta.revision;
            agent.spec.mount_branch = branch_name;
            self.api.update_agent_spec(
                &self.actor(),
                &agent.meta.id,
                &agent.spec,
                arev,
                "bind_forked_branch",
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_merge(
        &self,
        request_id: String,
        worker_id: &str,
        from_agent_id: &str,
        source_branch: String,
        target_branch: String,
        expected_main_rev: String,
        summary: String,
        outputs: BTreeMap<String, ArtifactRef>,
        output_files: BTreeMap<String, String>,
        seal_pod: bool,
    ) -> Result<()> {
        let mut worker = self.api.get_worker(worker_id)?;
        let sender = self.api.get_agent(from_agent_id)?;
        if !worker.spec.permissions.allow_merge {
            return Err(crate::Error::unauthorized("pod permissions disallow merge"));
        }
        if seal_pod && target_branch != "main" {
            return Err(crate::Error::invalid(
                "seal_pod=true requires target_branch to be `main`",
            ));
        }
        if !seal_pod && (!outputs.is_empty() || !output_files.is_empty()) {
            return Err(crate::Error::invalid(
                "outputs/output_files can only be published when seal_pod=true",
            ));
        }
        let mergers = &worker.spec.routing.mergers;
        if !mergers.is_empty()
            && !mergers.contains(&sender.spec.name)
            && !mergers.contains(&sender.spec.role)
        {
            return Err(crate::Error::unauthorized(format!(
                "agent `{}` is not an authorized merger for this pod",
                sender.spec.name
            )));
        }
        let rev = worker.meta.revision;
        worker.spec.pending_merge = Some(PendingMergeSpec {
            request_id,
            from_agent_id: from_agent_id.to_owned(),
            source_branch,
            target_branch,
            expected_main_rev,
            summary,
            outputs,
            output_files,
            seal_pod,
        });
        self.api.update_worker_spec(
            &self.actor(),
            &worker.meta.id,
            &worker.spec,
            rev,
            "schedule_merge",
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_mention(
        &self,
        worker_id: &str,
        from_agent_id: &str,
        target: MentionTarget,
        summary: String,
        detail: Option<String>,
        branch_ref: Option<String>,
        impact: SignalImpact,
    ) -> Result<()> {
        let worker = self.api.get_worker(worker_id)?;
        let sender = self.api.get_agent(from_agent_id)?;
        let mem_id = new_id("mem");
        let full_summary = match detail {
            Some(d) => format!("{summary} — {d}"),
            None => summary.as_str().to_owned(),
        };
        self.api.put_memory(
            &self.actor(),
            MemoryEntry {
                memory_id: mem_id.as_str().to_owned(),
                run_id: worker.spec.run_id.as_str().to_owned(),
                node_id: worker.spec.node_id.as_str().to_owned(),
                worker_id: Some(worker_id.to_owned()),
                agent_id: Some(from_agent_id.to_owned()),
                branch: branch_ref.as_deref().map(str::to_owned),
                tag: "mention".into(),
                summary: full_summary,
                content_ref: None,
                created_at: now_rfc3339(),
            },
        )?;
        let action = classify_signal(impact);
        if action == MailDeliveryAction::SilentIndexOnly {
            return Ok(());
        }
        for mut peer in self.api.list_agents_by_worker(worker_id)? {
            if peer.meta.id == from_agent_id
                || !matches_target(&peer.meta.id, &peer.spec.name, &peer.spec.role, &target)
            {
                continue;
            }
            if let Some(allowed) = worker.spec.routing.allowed_mentions.get(&sender.spec.name)
                && !allowed.contains(&peer.spec.name)
            {
                return Err(crate::Error::unauthorized(format!(
                    "routing policy forbids `@{}` from `{}`",
                    peer.spec.name, sender.spec.name
                )));
            }
            let arev = peer.meta.revision;
            if action == MailDeliveryAction::PreemptStop {
                peer.spec.desired = DesiredState::Stopped;
            } else {
                let next_seq = peer
                    .spec
                    .inbox
                    .last()
                    .map(|m| m.seq.saturating_add(1))
                    .unwrap_or(1);
                peer.spec.inbox.push(MailEnvelope {
                    seq: next_seq,
                    from: sender.spec.name.as_str().to_owned(),
                    summary: summary.as_str().to_owned(),
                    memory_id: Some(mem_id.as_str().to_owned()),
                    branch_ref: branch_ref.as_deref().map(str::to_owned),
                    impact,
                });
                peer.spec.desired = DesiredState::Running;
            }
            self.api.update_agent_spec(
                &self.actor(),
                &peer.meta.id,
                &peer.spec,
                arev,
                "route_mention",
            )?;
        }
        Ok(())
    }

    fn apply_expand(
        &self,
        worker_id: &str,
        from_agent_id: &str,
        children: Vec<WorkerTemplate>,
        join_rule: JoinRule,
    ) -> Result<()> {
        let mut parent = self.api.get_worker(worker_id)?;
        if !parent.spec.permissions.allow_expand {
            return Err(crate::Error::unauthorized(
                "pod permissions disallow expand",
            ));
        }
        let mut caller = self.api.get_agent(from_agent_id)?;
        for child in &children {
            if !child.permissions.is_subset_of(&parent.spec.permissions) {
                return Err(crate::Error::unauthorized(
                    "expanded child permissions exceed parent permissions",
                ));
            }
            for ca in &child.agents {
                if !write_paths_within(&ca.write_paths, &caller.spec.write_paths) {
                    return Err(crate::Error::unauthorized(
                        "expanded child write_paths exceed caller write_paths",
                    ));
                }
                if !host_tools_within(
                    &ca.host_tools,
                    &caller.spec.host_tools,
                    parent.spec.permissions.allow_shell,
                ) {
                    return Err(crate::Error::unauthorized(
                        "expanded child host_tools exceed caller host_tools",
                    ));
                }
                if !child.permissions.allowed_tools.contains("*")
                    && ca
                        .granted_tools
                        .iter()
                        .any(|g| !child.permissions.allowed_tools.contains(g))
                {
                    return Err(crate::Error::unauthorized(
                        "expanded child agent granted_tools exceed child allowed_tools",
                    ));
                }
            }
        }
        validate_worker_templates(&children, &parent.spec.remaining_quota)?;
        let mut rem = parent.spec.remaining_quota;
        for c in &children {
            rem = rem.deduct(&c.quota)?;
        }
        let prefix = format!("{}:sub", parent.spec.local_id);
        let id_map: BTreeMap<String, String> = children
            .iter()
            .map(|c| {
                let scoped = format!("{prefix}:{}", c.local_id);
                (
                    c.local_id.as_str().to_owned(),
                    format!("{}:{scoped}", parent.spec.node_id),
                )
            })
            .collect();
        for mut child in children {
            let deps = child
                .depends_on
                .iter()
                .filter_map(|d| id_map.get(d).map(String::as_str).map(str::to_owned))
                .collect();
            child.local_id = format!("{prefix}:{}", child.local_id);
            self.api.spawn_worker_pod(
                &self.actor(),
                &parent.spec.run_id,
                &parent.spec.node_id,
                Some(worker_id.to_owned()),
                Some(from_agent_id.to_owned()),
                child,
                deps,
                parent.spec.inputs.clone(),
                &self.default_controller_id,
            )?;
        }
        let prev = parent.meta.revision;
        parent.spec.child_join = join_rule;
        parent.spec.remaining_quota = rem;
        parent.spec.awaiting_children = true;
        self.api.update_worker_spec(
            &self.actor(),
            &parent.meta.id,
            &parent.spec,
            prev,
            "expand_sub_workers",
        )?;
        let crev = caller.meta.revision;
        caller.spec.desired = DesiredState::Stopped;
        self.api.update_agent_spec(
            &self.actor(),
            &caller.meta.id,
            &caller.spec,
            crev,
            "wait_for_children",
        )?;
        Ok(())
    }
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
