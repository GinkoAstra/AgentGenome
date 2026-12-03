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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSpec {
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
    pub inbox: Vec<MailEnvelope>,
    pub desired: DesiredState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub delivery_seq: u64,
    pub phase: AgentPhase,
    pub input_ref: ArtifactRef,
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
