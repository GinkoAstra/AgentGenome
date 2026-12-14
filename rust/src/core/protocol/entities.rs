//! Core data-plane entities: `Run -> Node (Service) -> Worker (Pod) -> Agent (Container)`.
//! Every entity strictly separates declarative `Spec` from observed `Status`.

use super::model::{ArtifactRef, ObjectMeta, PermissionSet, Quota, Usage};
use super::primitives::MailEnvelope;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredRunState {
    Draft,
    Running,
    Paused,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Running,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinRule {
    All,
    Any(u32),
}

// ── 0. Run (Full SOP Graph Execution Instance) ──────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Pending,
    Running,
    Paused,
    Succeeded,
    Failed,
    Cancelled,
}

impl RunPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputBinding {
    pub from_node: String,
    pub key: String,
}

pub fn default_scheduler() -> String {
    "default".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<Invocation>,
    #[serde(default)]
    pub policy: WorkloadPolicy,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub waiting_agent_id: Option<String>,
    #[serde(default)]
    pub workload_kind: WorkloadKind,
    #[serde(default = "default_scheduler")]
    pub scheduler_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<super::graph::RouteEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<super::image::BoundImage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub layers: BTreeMap<String, super::image::Layer>,
    pub graph_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_alias: Option<String>,
    #[serde(default)]
    pub description: String,
    pub global_quota: Quota,
    pub max_parallel_pods: usize,
    pub inputs: BTreeMap<String, ArtifactRef>,
    #[serde(default)]
    pub output_bindings: BTreeMap<String, OutputBinding>,
    pub desired: DesiredRunState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunStatus {
    pub phase: RunPhase,
    pub remaining_quota: Quota,
    pub used_quota: Usage,
    pub outputs: BTreeMap<String, ArtifactRef>,
    pub event_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub meta: ObjectMeta,
    pub spec: RunSpec,
    pub status: RunStatus,
}

// ── 1. Node (SOP Breadth Step / Service) ────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    RunInput(String),
    NodeOutput { node_id: String, key: String },
    Literal(ArtifactRef),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepContract {
    pub required_outputs: BTreeSet<String>,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<String>,
    /// Control-plane-only verifier blob executed outside the Agent's readable worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_ref: Option<ArtifactRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanGateSpec {
    pub prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodePhase {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl NodePhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeSpec {
    pub run_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub dependencies: Vec<String>,
    pub inputs: BTreeMap<String, InputSource>,
    pub contract: StepContract,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_gate: Option<HumanGateSpec>,
    pub root_workers: Vec<WorkerTemplate>,
    pub root_join: JoinRule,
    pub desired: DesiredState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeStatus {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub brief_refs: BTreeMap<String, ArtifactRef>,
    #[serde(default)]
    pub epoch: u32,
    #[serde(default)]
    pub rounds: BTreeMap<usize, u32>,
    #[serde(default)]
    pub brief: Option<ControlBrief>,
    pub phase: NodePhase,
    pub gate_approved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen_inputs: Option<BTreeMap<String, ArtifactRef>>,
    pub outputs: BTreeMap<String, ArtifactRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub meta: ObjectMeta,
    pub spec: NodeSpec,
    pub status: NodeStatus,
}

// ── 2. Worker (Depth Task Unit / Pod: Tree Ownership + Sibling DAG) ─────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchSpec {
    pub name: String,
    pub base_rev: String,
    pub owner_agent_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodRoutingPolicy {
    pub entry_agents: Vec<String>,
    /// Allowed `@` directed edges (`from_agent -> allowed_targets`). Empty = all pod peers allowed.
    pub allowed_mentions: BTreeMap<String, BTreeSet<String>>,
    /// Agents permitted to execute `merge` into Pod `main` and seal Pod output.
    pub mergers: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub source_branch: String,
    pub target_branch: String,
    pub conflicting_paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerPhase {
    Pending,
    Ready,
    Running,
    Waiting,
    Succeeded,
    Failed,
    Stopped,
}

impl WorkerPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Stopped)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTemplate {
    pub local_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub goal: String,
    /// Sibling `local_id`s that must succeed before this Worker starts (e.g. wash -> cut while water boils).
    pub depends_on: Vec<String>,
    pub quota: Quota,
    pub permissions: PermissionSet,
    #[serde(default)]
    pub mounts: BTreeMap<String, ArtifactRef>,
    pub agents: Vec<AgentTemplate>,
    pub routing: PodRoutingPolicy,
    /// Optional cap on consecutive unsealed all-idle cycles before Scheduler reclaims a stalled Pod.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_unsealed_idle_nudges: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerSpec {
    #[serde(default)]
    pub controller_lost: bool,
    #[serde(default)]
    pub epoch: u32,
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub check: Option<StepContract>,
    #[serde(default)]
    pub decision: Option<bool>,
    #[serde(default)]
    pub completed: Option<BTreeMap<String, ArtifactRef>>,
    #[serde(default)]
    pub quota_warned: bool,
    pub run_id: String,
    pub node_id: String,
    pub local_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub goal: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    pub depends_on: Vec<String>,
    pub child_join: JoinRule,
    pub inputs: BTreeMap<String, ArtifactRef>,
    #[serde(default)]
    pub mounts: BTreeMap<String, ArtifactRef>,
    pub pod_quota: Quota,
    pub remaining_quota: Quota,
    pub permissions: PermissionSet,
    pub routing: PodRoutingPolicy,
    pub branches: BTreeMap<String, BranchSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_merge: Option<PendingMergeSpec>,
    #[serde(default)]
    pub ack_conflict_seq: u64,
    #[serde(default)]
    pub idle_nudges_sent: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_unsealed_idle_nudges: Option<u32>,
    pub allocated: bool,
    pub awaiting_children: bool,
    pub joined_outputs: BTreeMap<String, ArtifactRef>,
    pub controller_id: String,
    pub desired: DesiredState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMergeSpec {
    pub request_id: String,
    #[serde(default)]
    pub from_agent_id: String,
    pub source_branch: String,
    pub target_branch: String,
    pub expected_main_rev: String,
    pub summary: String,
    pub outputs: BTreeMap<String, ArtifactRef>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub output_files: BTreeMap<String, String>,
    pub seal_pod: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerStatus {
    #[serde(default)]
    pub checking_heads: Option<(String, String)>,
    #[serde(default)]
    pub candidate: Option<MergeCandidate>,
    pub phase: WorkerPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace_dir: Option<String>,
    pub main_head_rev: String,
    pub branch_heads: BTreeMap<String, String>,
    pub merge_conflicts: Vec<MergeConflict>,
    #[serde(default)]
    pub conflict_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_conflict_agent_id: Option<String>,
    pub used_quota: Usage,
    pub outputs: BTreeMap<String, ArtifactRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Worker {
    pub meta: ObjectMeta,
    pub spec: WorkerSpec,
    pub status: WorkerStatus,
}

// ── 3. Agent (Container inside a Worker Pod) ────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    Waiting,
    Starting,
    Active,
    Idle,
    Stopped,
    Failed,
    Unknown,
}

impl AgentPhase {
    pub fn is_quiescent(self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Idle | Self::Stopped | Self::Failed
        )
    }

    pub fn is_stopped(self) -> bool {
        matches!(self, Self::Waiting | Self::Stopped | Self::Failed)
    }
}

fn default_wildcard_write() -> Vec<String> {
    vec!["*".into()]
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    #[default]
    Stateless,
    Resumable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTemplate {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub role: String,
    pub backend_ref: String,
    pub agent_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub session_mode: SessionMode,
    pub instructions: String,
    pub mount_branch: String,
    #[serde(default)]
    pub host_tools: Vec<String>,
    pub granted_tools: Vec<String>,
    #[serde(default = "default_wildcard_write")]
    pub write_paths: Vec<String>,
    #[serde(default)]
    pub io_inputs: Vec<String>,
    #[serde(default)]
    pub io_outputs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSpec {
    /// Only the designated entry of a service deployment receives this address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_endpoint: Option<String>,
    #[serde(default)]
    pub relation: Option<super::cri::RelationSpec>,
    #[serde(default)]
    pub pending_input: Option<super::cri::ActivationInput>,
    #[serde(default)]
    pub initial_input: Option<super::cri::ActivationInput>,
    #[serde(default)]
    pub keep_alive: bool,
    #[serde(default)]
    pub resumed_children: BTreeSet<String>,
    pub run_id: String,
    pub node_id: String,
    pub worker_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub role: String,
    pub backend_ref: String,
    pub agent_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub session_mode: SessionMode,
    pub instructions: String,
    pub mount_branch: String,
    #[serde(default)]
    pub host_tools: Vec<String>,
    pub granted_tools: Vec<String>,
    #[serde(default = "default_wildcard_write")]
    pub write_paths: Vec<String>,
    #[serde(default)]
    pub io_inputs: Vec<String>,
    #[serde(default)]
    pub io_outputs: Vec<String>,
    /// External messages wait separately so a scheduler wake cannot consume their sequence.
    #[serde(default, skip_serializing_if = "std::collections::VecDeque::is_empty")]
    pub teacher_queue: std::collections::VecDeque<ControlBrief>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub teacher_undelivered: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub teacher_unconfirmed: Vec<(u64, String)>,
    pub inbox: Vec<MailEnvelope>,
    pub desired: DesiredState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub delivery_seq: u64,
    pub phase: AgentPhase,
    pub input_ref: ArtifactRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_ref: Option<ArtifactRef>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<super::cri::AgentSyncState>,
    pub phase: AgentPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub delivered_seq: u64,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<TurnRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub meta: ObjectMeta,
    pub spec: AgentSpec,
    pub status: AgentStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BriefKind {
    #[serde(alias = "dispatch")]
    Dispatch,
    #[serde(alias = "report")]
    Report,
    #[serde(alias = "verdict")]
    Verdict,
    #[serde(alias = "escalate")]
    Escalate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u16)]
#[serde(try_from = "u16", into = "u16")]
pub enum BriefStatus {
    Ready = 100,
    Ok = 200,
    Revise = 300,
    Rollback = 301,
    Blocked = 400,
    Failed = 500,
}

impl From<BriefStatus> for u16 {
    fn from(value: BriefStatus) -> Self {
        value as u16
    }
}

impl TryFrom<u16> for BriefStatus {
    type Error = &'static str;
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            100 => Ok(Self::Ready),
            200 => Ok(Self::Ok),
            300 => Ok(Self::Revise),
            301 => Ok(Self::Rollback),
            400 => Ok(Self::Blocked),
            500 => Ok(Self::Failed),
            _ => Err("unknown brief status"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlBrief {
    pub kind: BriefKind,
    pub status: BriefStatus,
    pub summary: String,
    #[serde(default)]
    pub checkpoints: Vec<String>,
    pub action_hint: Option<String>,
    #[serde(default)]
    pub refs: Vec<String>,
}

impl ControlBrief {
    pub fn validate(&self) -> super::Result<()> {
        if self.summary.chars().count() > 200
            || self.checkpoints.len() > 5
            || self.checkpoints.iter().any(|s| s.chars().count() > 120)
            || self
                .action_hint
                .as_ref()
                .is_some_and(|s| s.chars().count() > 120)
        {
            return Err(super::Error::invalid("ControlBrief exceeds a slot limit"));
        }
        if serde_json::to_vec(self)
            .map_err(|e| super::Error::invalid(e.to_string()))?
            .len()
            > 2048
        {
            return Err(super::Error::invalid("ControlBrief exceeds 2048 bytes"));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    #[default]
    Run,
    Daemon,
}

#[cfg(test)]
mod brief_tests {
    use super::*;

    #[test]
    fn old_run_specs_default_to_batch_and_default_scheduler() -> serde_json::Result<()> {
        let legacy: RunSpec = serde_json::from_value(serde_json::json!({
            "graph_name":"old", "global_quota":Quota::default(),
            "max_parallel_pods":1, "inputs":{}, "desired":"running"
        }))?;
        assert_eq!(legacy.workload_kind, WorkloadKind::Run);
        assert_eq!(legacy.scheduler_name, "default");
        assert!(legacy.edges.is_empty() && legacy.images.is_empty() && legacy.layers.is_empty());
        Ok(())
    }

    #[test]
    fn numeric_status_and_utf8_limits() -> std::result::Result<(), Box<dyn std::error::Error>> {
        for name in ["Dispatch", "Report", "Verdict", "Escalate"] {
            let kind: BriefKind = serde_json::from_value(name.to_lowercase().into())?;
            assert_eq!(serde_json::to_value(kind)?, name);
            assert_eq!(serde_json::from_value::<BriefKind>(name.into())?, kind);
        }
        for code in [100, 200, 300, 301, 400, 500] {
            let status: BriefStatus = serde_json::from_value(code.into())?;
            assert_eq!(serde_json::to_value(status)?, code);
        }
        for bad in ["201", "-1", "null", "\"Ok\"", "\"200\""] {
            assert!(serde_json::from_str::<BriefStatus>(bad).is_err());
        }
        let mut brief = ControlBrief {
            kind: BriefKind::Report,
            status: BriefStatus::Ok,
            summary: "甲".repeat(200),
            checkpoints: vec!["x".repeat(120); 5],
            action_hint: Some("y".repeat(120)),
            refs: vec![String::new()],
        };
        brief.validate()?;
        brief.summary.push('字');
        assert!(brief.validate().is_err());
        brief.summary.pop();
        brief.checkpoints.push("x".into());
        assert!(brief.validate().is_err());
        brief.checkpoints.pop();
        brief.checkpoints[0].push('x');
        assert!(brief.validate().is_err());
        brief.checkpoints[0].pop();
        brief.action_hint = Some("y".repeat(121));
        assert!(brief.validate().is_err());
        brief.action_hint = None;
        let padding = 2048 - serde_json::to_vec(&brief)?.len();
        brief.refs[0] = "x".repeat(padding);
        assert_eq!(serde_json::to_vec(&brief)?.len(), 2048);
        brief.validate()?;
        brief.refs[0].push('x');
        assert!(brief.validate().is_err());
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkloadPolicy {
    pub soft_quota: bool,
    pub host_selector: BTreeMap<String, String>,
    pub uses: Vec<String>,
    pub endpoint: Option<String>,
    pub volumes: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeCandidate {
    pub previous: String,
    pub head: String,
    pub outputs: BTreeMap<String, ArtifactRef>,
    pub error: Option<String>,
}

/// Reserved supervisor receipt for a failed listener check (EX_CONFIG).
pub const SERVICE_BIND_FAILURE: i32 = 78;

impl WorkloadPolicy {
    /// Concrete address that a managed HTTP daemon must own. Never resolve a
    /// service name again on reconnect or silently substitute an ephemeral port.
    pub fn service_address(endpoint: &str) -> super::Result<std::net::SocketAddr> {
        let invalid = || {
            super::Error::invalid(
                "expected a fixed HTTP endpoint with a local IP or localhost and a nonzero port",
            )
        };
        let url = reqwest::Url::parse(endpoint).map_err(|_| invalid())?;
        if url.scheme() != "http"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        let host = url.host_str().ok_or_else(invalid)?;
        let ip: std::net::IpAddr = if host == "localhost" {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .parse()
                .map_err(|_| invalid())?
        };
        let port = url
            .port_or_known_default()
            .filter(|p| *p != 0)
            .ok_or_else(invalid)?;
        if ip.is_unspecified() || ip.is_multicast() {
            return Err(invalid());
        }
        Ok(std::net::SocketAddr::new(ip, port))
    }

    pub fn validate(&self) -> super::Result<()> {
        if let Some(endpoint) = &self.endpoint {
            Self::service_address(endpoint)?;
        }
        if self.volumes.iter().any(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }) || self
            .uses
            .iter()
            .any(|s| s.trim().is_empty() || s.contains(['=', '/']))
        {
            return Err(super::Error::invalid(
                "invalid volume, service or HTTP endpoint",
            ));
        }
        Ok(())
    }
}

pub(crate) fn valid_sop_name(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.len() <= 128
        && !s.contains("..")
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invocation {
    pub worker_id: String,
    pub agent_id: String,
    pub turn_seq: u64,
}
impl Invocation {
    /// Rechecked in the same transaction as the child's promotion or cancellation.
    pub fn decision(&self, parent: &Run, worker: &Worker, agent: &Agent) -> DesiredRunState {
        use super::cri::ContainerState;
        use DesiredRunState::*;
        if parent.status.phase.is_terminal()
            || parent.spec.desired == Cancelled
            || worker.spec.run_id != parent.meta.id
            || worker.spec.desired == DesiredState::Stopped
            || worker.status.phase.is_terminal()
            || agent.spec.worker_id != worker.meta.id
            || agent.spec.desired == DesiredState::Stopped
            || agent.status.phase == AgentPhase::Failed
        {
            return Cancelled;
        }
        if parent.spec.desired != Running {
            return Draft;
        }
        let Some(sync) = &agent.status.sync else {
            return Draft;
        };
        if sync.input_seq < self.turn_seq
            || matches!(
                sync.state,
                ContainerState::Created | ContainerState::Running
            )
        {
            return Draft;
        }
        if sync.input_seq == self.turn_seq
            && matches!(sync.state, ContainerState::Idle | ContainerState::Exited)
            && sync.last_exit.as_ref().is_some_and(|e| {
                e.code == 0 && matches!(e.output.brief.status, BriefStatus::Ready | BriefStatus::Ok)
            })
        {
            Running
        } else {
            Cancelled
        }
    }
}

impl RunSpec {
    /// Only declared outputs of this agent and turn can back an adopted brief.
    pub fn brief_artifacts(
        &self,
        node: &str,
        worker: &str,
        agent: &str,
        output: &super::cri::ActivationOutput,
    ) -> BTreeMap<String, ArtifactRef> {
        let binding = self
            .images
            .iter()
            .find(|b| b.node == node && b.worker == worker && b.image.name == agent);
        output
            .brief
            .refs
            .iter()
            .filter_map(|key| {
                let art = output.artifacts.get(key).or_else(|| {
                    let io = binding?.image.outputs.iter().find(|io| io.path == *key)?;
                    output.artifacts.get(&io.key)
                })?;
                Some((key.clone(), art.clone()))
            })
            .collect()
    }
}
