//! System tools exposed to `Agent` containers: `Memory Index` active Query,
//! artifact IO, and declarative Pod primitives (`fork`, `diff`, `merge`, `@`, `expand`).

use crate::core::api::CoreApi;
use crate::core::protocol::entities::{JoinRule, WorkerTemplate};
use crate::core::protocol::model::{Actor, ArtifactRef, new_id, now_rfc3339};
use crate::core::protocol::primitives::{
    DiffView, IntentRecord, MemoryEntry, MemoryQuery, MentionTarget, PrimitiveIntent, SignalImpact,
};
use crate::core::protocol::{Error, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum AgentToolCall {
    InvokeSop {
        package: String,
        #[serde(default)]
        inputs: BTreeMap<String, String>,
        #[serde(default)]
        wait: bool,
    },
    QueryMemory {
        node_id: Option<String>,
        worker_id: Option<String>,
        tag: Option<String>,
        keyword: Option<String>,
        limit: Option<usize>,
    },
    PutMemory {
        tag: String,
        summary: String,
        branch: Option<String>,
        content_ref: Option<ArtifactRef>,
    },
    PutArtifact {
        media_type: String,
        content_base64: String,
    },
    Fork {
        branch_name: String,
        base_rev: Option<String>,
        bind_to_agent: Option<String>,
    },
    Diff {
        base_ref: String,
        head_ref: String,
    },
    Merge {
        source_branch: String,
        target_branch: Option<String>,
        expected_main_rev: String,
        summary: String,
        #[serde(default)]
        outputs: BTreeMap<String, ArtifactRef>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        output_files: BTreeMap<String, String>,
        #[serde(default)]
        seal_pod: bool,
    },
    Mention {
        target: MentionTarget,
        summary: String,
        detail: Option<String>,
        branch_ref: Option<String>,
        impact: SignalImpact,
    },
    Expand {
        children: Vec<WorkerTemplate>,
        join_rule: JoinRule,
    },
}

impl AgentToolCall {
    pub fn tool_name(&self) -> &'static str {
        match self {
            Self::InvokeSop { .. } => "invoke_sop",
            Self::QueryMemory { .. } => "query_memory",
            Self::PutMemory { .. } => "put_memory",
            Self::PutArtifact { .. } => "put_artifact",
            Self::Fork { .. } => "fork",
            Self::Diff { .. } => "diff",
            Self::Merge { .. } => "merge",
            Self::Mention { .. } => "mention",
            Self::Expand { .. } => "expand",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentToolOutput {
    ChildRun { run_id: String, wait: bool },
    Memories { items: Vec<MemoryEntry> },
    MemorySaved { entry: MemoryEntry },
    ArtifactSaved { artifact: ArtifactRef },
    Diff { view: DiffView },
    IntentSubmitted { record: IntentRecord },
}

type InstalledSop =
    dyn Fn(&str) -> Result<crate::core::protocol::compiler::CompiledPackage> + Send + Sync;
pub struct AgentToolGateway {
    installed: Option<Arc<InstalledSop>>,
    api: Arc<CoreApi>,
}

impl AgentToolGateway {
    pub fn new(api: Arc<CoreApi>) -> Self {
        Self {
            api,
            installed: None,
        }
    }
    pub fn with_registry(mut self, load: Arc<InstalledSop>) -> Self {
        self.installed = Some(load);
        self
    }

    pub fn execute(&self, actor: &Actor, call: AgentToolCall) -> Result<AgentToolOutput> {
        self.execute_turn(actor, call, None)
    }

    pub(crate) fn execute_turn(
        &self,
        actor: &Actor,
        call: AgentToolCall,
        turn: Option<u64>,
    ) -> Result<AgentToolOutput> {
        let name = call.tool_name();
        let detail = summarize_tool_call(&call);
        let run_id = actor
            .run_id
            .as_deref()
            .ok_or_else(|| Error::unauthorized("tool call requires bound run_id"))?;
        let worker_id = actor
            .worker_id
            .as_deref()
            .ok_or_else(|| Error::unauthorized("tool call requires bound worker_id"))?;
        let agent_id = actor
            .agent_id
            .as_deref()
            .ok_or_else(|| Error::unauthorized("tool call requires bound agent_id"))?;

        let worker = match self.api.get_worker(worker_id) {
            Ok(w) => w,
            Err(err) => {
                let _ = self.api.record_tool_audit(
                    run_id,
                    None,
                    Some(worker_id),
                    Some(agent_id),
                    "agent_tool_rejected",
                    &format!("{name}: {}", err.message),
                );
                return Err(err);
            }
        };
        let node_id = worker.spec.node_id.clone();

        let outcome = (|| -> Result<AgentToolOutput> {
            let agent = self.api.get_agent(agent_id)?;
            if worker.spec.run_id != run_id || agent.spec.worker_id != worker.meta.id {
                return Err(Error::unauthorized(
                    "actor run/worker/agent hierarchy mismatch",
                ));
            }
            if let AgentToolCall::InvokeSop {
                package,
                inputs,
                wait,
            } = call
            {
                use crate::core::protocol::entities::{
                    DesiredRunState, DesiredState, WorkloadKind, default_scheduler, valid_sop_name,
                };
                let turn_seq = turn
                    .filter(|seq| {
                        *seq > 0
                            && agent
                                .spec
                                .pending_input
                                .as_ref()
                                .is_some_and(|p| p.seq == *seq)
                    })
                    .ok_or_else(|| Error::unauthorized("missing or superseded sidecar turn"))?;
                let target = format!("invoke_sop:{package}");
                if !valid_sop_name(&package)
                    || agent.spec.run_id != run_id
                    || agent.spec.desired != DesiredState::Running
                    || worker.spec.desired != DesiredState::Running
                    || worker.status.phase.is_terminal()
                    || !worker.spec.permissions.allowed_tools.contains(&target)
                    || !agent.spec.granted_tools.contains(&target)
                    || !agent
                        .spec
                        .relation
                        .as_ref()
                        .is_some_and(|r| r.allowed_targets.contains(&target))
                {
                    return Err(Error::unauthorized(
                        "invoke_sop requires a live, explicitly authorized target",
                    ));
                }
                let parent = self.api.get_run(run_id)?;
                if parent.spec.desired != DesiredRunState::Running
                    || parent.status.phase.is_terminal()
                {
                    return Err(Error::unauthorized("inactive parent"));
                }
                let mut ancestor = parent;
                loop {
                    if ancestor.spec.graph_name == package {
                        return Err(Error::invalid("recursive invoke_sop"));
                    }
                    let Some(id) = ancestor.spec.parent_run_id else {
                        break;
                    };
                    ancestor = self.api.get_run(&id)?;
                }
                let load = self
                    .installed
                    .as_ref()
                    .ok_or_else(|| Error::not_found("SOP registry"))?;
                let pkg = load(&package)?;
                if pkg.name != package
                    || pkg.declared_inputs.len() != inputs.len()
                    || !pkg.declared_inputs.iter().all(|k| inputs.contains_key(k))
                {
                    return Err(Error::invalid("package name or inputs do not match"));
                }
                for (_, bytes) in pkg.blobs {
                    self.api
                        .put_artifact(actor, &bytes, "application/octet-stream")?;
                }
                let mut contents = BTreeMap::new();
                for (key, text) in inputs {
                    contents.insert(
                        key,
                        self.api
                            .put_artifact(actor, text.as_bytes(), "text/plain")?,
                    );
                }
                // Parent and wake target are inserted with the Run. Never inherit host access.
                let child = self.api.submit(
                    &Actor::scheduler("invoke_sop"),
                    pkg.graph,
                    contents,
                    DesiredRunState::Draft,
                    &new_id("invoke"),
                    WorkloadKind::Run,
                    default_scheduler(),
                    crate::core::api::Submission {
                        invocation: Some(crate::core::protocol::entities::Invocation {
                            worker_id: worker_id.into(),
                            agent_id: agent_id.into(),
                            turn_seq,
                        }),
                        policy: Default::default(),
                        parent_run_id: Some(run_id.into()),
                        waiting_agent_id: wait.then(|| agent_id.into()),
                    },
                )?;
                return Ok(AgentToolOutput::ChildRun {
                    run_id: child.meta.id,
                    wait,
                });
            }
            let pod_allows = worker.spec.permissions.allowed_tools.contains("*")
                || worker.spec.permissions.allowed_tools.contains(name);
            if !pod_allows {
                return Err(Error::unauthorized(format!(
                    "tool `{name}` disallowed by pod PermissionSet"
                )));
            }
            let agent_allows = agent
                .spec
                .granted_tools
                .iter()
                .any(|t| t == "*" || t == name);
            if !agent_allows {
                return Err(Error::unauthorized(format!(
                    "tool `{name}` not in agent granted_tools"
                )));
            }

            match call {
                AgentToolCall::QueryMemory { .. }
                | AgentToolCall::PutMemory { .. }
                | AgentToolCall::PutArtifact { .. } => self.execute_data_tool(
                    actor,
                    run_id,
                    worker_id,
                    agent_id,
                    worker.spec.node_id,
                    agent.spec.mount_branch,
                    call,
                ),
                _ => self.execute_pod_primitive(
                    actor,
                    worker_id,
                    agent_id,
                    worker.status.main_head_rev,
                    call,
                ),
            }
        })();

        match &outcome {
            Ok(out) => {
                let _ = self.api.record_tool_audit(
                    run_id,
                    Some(&node_id),
                    Some(worker_id),
                    Some(agent_id),
                    "agent_tool_called",
                    &format!("{name}({detail}) -> {}", summarize_tool_output(out)),
                );
            }
            Err(err) => {
                let _ = self.api.record_tool_audit(
                    run_id,
                    Some(&node_id),
                    Some(worker_id),
                    Some(agent_id),
                    "agent_tool_rejected",
                    &format!("{name}({detail}) -> {}", err.message),
                );
            }
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_data_tool(
        &self,
        actor: &Actor,
        run_id: &str,
        worker_id: &str,
        agent_id: &str,
        node_id: String,
        mount_branch: String,
        call: AgentToolCall,
    ) -> Result<AgentToolOutput> {
        match call {
            AgentToolCall::QueryMemory {
                node_id: q_node,
                worker_id: q_worker,
                tag,
                keyword,
                limit,
            } => {
                let items = self.api.query_memory(&MemoryQuery {
                    run_id: run_id.to_owned(),
                    node_id: q_node,
                    worker_id: q_worker,
                    tag,
                    keyword,
                    limit: limit.unwrap_or(20),
                })?;
                Ok(AgentToolOutput::Memories { items })
            }
            AgentToolCall::PutMemory {
                tag,
                summary,
                branch,
                content_ref,
            } => {
                let entry = self.api.put_memory(
                    actor,
                    MemoryEntry {
                        memory_id: new_id("mem"),
                        run_id: run_id.to_owned(),
                        node_id,
                        worker_id: Some(worker_id.to_owned()),
                        agent_id: Some(agent_id.to_owned()),
                        branch: branch.or(Some(mount_branch)),
                        tag,
                        summary,
                        content_ref,
                        created_at: now_rfc3339(),
                    },
                )?;
                Ok(AgentToolOutput::MemorySaved { entry })
            }
            AgentToolCall::PutArtifact {
                media_type,
                content_base64,
            } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(content_base64)
                    .map_err(|e| Error::invalid(format!("invalid base64: {e}")))?;
                let artifact = self.api.put_artifact(actor, &bytes, &media_type)?;
                Ok(AgentToolOutput::ArtifactSaved { artifact })
            }
            _ => Err(Error::internal("unreachable data tool dispatch")),
        }
    }

    fn execute_pod_primitive(
        &self,
        actor: &Actor,
        worker_id: &str,
        agent_id: &str,
        main_head_rev: String,
        call: AgentToolCall,
    ) -> Result<AgentToolOutput> {
        let intent = match call {
            AgentToolCall::Diff { base_ref, head_ref } => {
                let view = self.api.diff_branches(worker_id, &base_ref, &head_ref)?;
                return Ok(AgentToolOutput::Diff { view });
            }
            AgentToolCall::Fork {
                branch_name,
                base_rev,
                bind_to_agent,
            } => PrimitiveIntent::Fork {
                worker_id: worker_id.to_owned(),
                from_agent_id: agent_id.to_owned(),
                branch_name,
                base_rev: base_rev.unwrap_or(main_head_rev),
                bind_to_agent,
            },
            AgentToolCall::Merge {
                source_branch,
                target_branch,
                expected_main_rev,
                summary,
                outputs,
                output_files,
                seal_pod,
            } => PrimitiveIntent::Merge {
                worker_id: worker_id.to_owned(),
                from_agent_id: agent_id.to_owned(),
                source_branch,
                target_branch: target_branch.unwrap_or_else(|| "main".into()),
                expected_main_rev,
                summary,
                outputs,
                output_files,
                seal_pod,
            },
            AgentToolCall::Mention {
                target,
                summary,
                detail,
                branch_ref,
                impact,
            } => PrimitiveIntent::Mention {
                worker_id: worker_id.to_owned(),
                from_agent_id: agent_id.to_owned(),
                target,
                summary,
                detail,
                branch_ref,
                impact,
            },
            AgentToolCall::Expand {
                children,
                join_rule,
            } => PrimitiveIntent::Expand {
                worker_id: worker_id.to_owned(),
                from_agent_id: agent_id.to_owned(),
                children,
                join_rule,
            },
            _ => return Err(Error::internal("unreachable primitive dispatch")),
        };
        let record = self.api.submit_intent(actor, intent)?;
        Ok(AgentToolOutput::IntentSubmitted { record })
    }
}

fn summarize_tool_call(call: &AgentToolCall) -> String {
    match call {
        AgentToolCall::InvokeSop { package, wait, .. } => format!("package={package} wait={wait}"),
        AgentToolCall::Diff { base_ref, head_ref } => format!("{base_ref}..{head_ref}"),
        AgentToolCall::QueryMemory { tag, keyword, .. } => {
            format!("tag={:?} kw={:?}", tag, keyword)
        }
        AgentToolCall::PutMemory { tag, summary, .. } => {
            let short: String = summary.chars().take(60).collect();
            format!("tag={tag} {short}")
        }
        AgentToolCall::PutArtifact { media_type, .. } => format!("media={media_type}"),
        AgentToolCall::Fork { branch_name, .. } => format!("branch={branch_name}"),
        AgentToolCall::Merge {
            source_branch,
            seal_pod,
            outputs,
            output_files,
            ..
        } => format!(
            "src={source_branch} seal={seal_pod} outputs={}",
            outputs.len() + output_files.len()
        ),
        AgentToolCall::Mention {
            target, summary, ..
        } => {
            let short: String = summary.chars().take(60).collect();
            format!("{target:?}: {short}")
        }
        AgentToolCall::Expand {
            children,
            join_rule,
        } => format!("children={} join={join_rule:?}", children.len()),
    }
}

fn summarize_tool_output(out: &AgentToolOutput) -> String {
    match out {
        AgentToolOutput::ChildRun { run_id, .. } => run_id.clone(),
        AgentToolOutput::Memories { items } => format!("{} memories", items.len()),
        AgentToolOutput::MemorySaved { entry } => entry.memory_id.clone(),
        AgentToolOutput::ArtifactSaved { artifact } => artifact.id.clone(),
        AgentToolOutput::Diff { view } => format!("{} changed_files", view.changed_files.len()),
        AgentToolOutput::IntentSubmitted { record } => record.intent_id.clone(),
    }
}
