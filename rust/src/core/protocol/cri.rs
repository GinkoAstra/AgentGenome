//! CRI (Container Runtime Interface) for a single `Agent` container.
//! Implemented by `adapter/` drivers (`pi`, `cli`, `program`).

use super::entities::{AgentPhase, SessionMode};
use super::error::Result;
use super::model::{ArtifactRef, Usage};
use super::primitives::{AgentBootstrapBundle, MailEnvelope};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    pub resumable_session: bool,
    pub checkpoint: bool,
    pub exact_provider_usage: bool,
    pub native_tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerStartSpec {
    pub run_id: String,
    pub node_id: String,
    pub worker_id: String,
    pub agent_id: String,
    pub agent_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub session_mode: SessionMode,
    pub instructions: String,
    pub worktree_path: String,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    #[serde(default)]
    pub host_tools: Vec<String>,
    pub granted_tools: Vec<String>,
    pub bootstrap: AgentBootstrapBundle,
    pub tool_endpoint: Option<String>,
    pub tool_token: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerHandle {
    pub agent_id: String,
    pub backend_ref: String,
    pub worktree_path: String,
    pub session_ref: Option<String>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnInput {
    pub delivery_seq: u64,
    pub messages: Vec<MailEnvelope>,
    /// Exact prompt text already frozen into `CoreApi` `ArtifactStore` (`TurnRecord.input_ref`).
    #[serde(default)]
    pub rendered_prompt: String,
    /// Authoritative session handle from `AgentStatus.session_ref` in `CoreApi`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReceipt {
    pub delivery_seq: u64,
    pub accepted: bool,
    pub duplicate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerObservation {
    pub phase: AgentPhase,
    pub session_ref: Option<String>,
    pub pid: Option<u32>,
    pub usage: Usage,
    pub summary: Option<String>,
    pub produced_artifacts: Vec<ArtifactRef>,
    /// Normalized JSONL `AgentEvent` lines produced during the current turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_jsonl: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReceipt {
    pub request_id: String,
    pub accepted: bool,
    pub already_stopped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointMeta {
    pub digest: String,
    pub session_ref: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedLogEntry {
    pub offset: u64,
    pub kind: String,
    pub summary: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogPage {
    pub entries: Vec<RedactedLogEntry>,
    pub offset: u64,
    pub next_offset: u64,
    pub has_more: bool,
}

/// Pure single-container runtime interface (CRI).
/// Does NOT manage Pod worktrees, scheduling, or Node acceptance.
pub trait AgentRuntime: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> RuntimeCapabilities;
    fn start(&self, spec: &ContainerStartSpec) -> Result<ContainerHandle>;
    fn deliver(&self, handle: &ContainerHandle, input: &TurnInput) -> Result<DeliveryReceipt>;
    fn observe(&self, handle: &ContainerHandle) -> Result<ContainerObservation>;
    fn stop(&self, handle: &ContainerHandle, request_id: &str) -> Result<StopReceipt>;
    fn checkpoint(&self, handle: &ContainerHandle) -> Result<CheckpointMeta>;
    fn restore(
        &self,
        spec: &ContainerStartSpec,
        checkpoint: &CheckpointMeta,
    ) -> Result<ContainerHandle>;
    fn read_log(&self, agent_id: &str, offset: u64, limit: usize) -> Result<LogPage>;
}

use super::entities::ControlBrief;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleMode {
    OneShot,
    LongRunning {
        auto_restart: bool,
        restart_backoff_secs: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerState {
    Created,
    Running,
    Idle,
    Exited,
    Stopped,
    Failed,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationSpec {
    pub parent: String,
    #[serde(default)]
    pub upstream: Vec<String>,
    #[serde(default)]
    pub downstream: Vec<String>,
    #[serde(default)]
    pub allowed_targets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivationInput {
    pub seq: u64,
    pub brief: ControlBrief,
    #[serde(default)]
    pub artifacts: BTreeMap<String, ArtifactRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceMount {
    pub workdir: String,
    #[serde(default)]
    pub volumes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunControl {
    pub lifecycle: LifecycleMode,
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerStart {
    pub image: String,
    pub input: ActivationInput,
    pub workspace: WorkspaceMount,
    pub relation: RelationSpec,
    pub control: RunControl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Completed,
    Cancelled,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerStop {
    pub reason: StopReason,
    pub grace_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivationOutput {
    pub brief: ControlBrief,
    #[serde(default)]
    pub artifacts: BTreeMap<String, ArtifactRef>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunMetrics {
    pub elapsed_ms: u64,
    pub usage: Usage,
    pub events_ref: Option<ArtifactRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerExit {
    pub code: i32,
    pub state: ContainerState,
    pub reason: Option<String>,
    pub output: ActivationOutput,
    pub metrics: RunMetrics,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSyncState {
    pub state: ContainerState,
    pub session_id: Option<String>,
    pub input_seq: u64,
    pub last_exit: Option<ContainerExit>,
    pub state_since_ms: i64,
}

#[cfg(test)]
mod sync_tests {
    use super::*;

    #[test]
    fn sync_has_five_fields_and_no_inline_logs() -> serde_json::Result<()> {
        let mut value = serde_json::json!({
            "state": "idle", "session_id": "keep", "input_seq": 2,
            "last_exit": null, "state_since_ms": 123
        });
        let sync: AgentSyncState = serde_json::from_value(value.clone())?;
        assert_eq!(serde_json::to_value(sync)?, value);
        value["events_jsonl"] = "body".into();
        assert!(serde_json::from_value::<AgentSyncState>(value).is_err());
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct AgentdQuery {
    pub index_prefix: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub state: Option<ContainerState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentContainer {
    /// Management-only attachment metadata. Neither field is part of Status Sync.
    #[serde(default)]
    pub needs_context: bool,
    #[serde(default)]
    pub mount_branch: Option<String>,
    pub container_id: String,
    pub image: String,
    pub lifecycle: LifecycleMode,
    pub relation: RelationSpec,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    #[serde(flatten)]
    pub sync: AgentSyncState,
}

use super::image::{AgentImage, Layer};

pub trait AgentdRuntime: Send + Sync {
    fn put_layer(&self, layer: Layer) -> Result<String>;
    fn put_image(&self, image: AgentImage) -> Result<String>;
    fn query_images(&self, query: &AgentdQuery) -> Result<Vec<AgentImage>>;
    fn start(&self, req: ContainerStart) -> Result<AgentContainer> {
        self.start_named(&super::model::new_id("container"), req, None)
    }
    /// Controller-assigned IDs make a retried Start idempotent across reconnects.
    fn start_named(
        &self,
        id: &str,
        req: ContainerStart,
        context: Option<ContainerStartSpec>,
    ) -> Result<AgentContainer>;
    fn send(&self, id: &str, input: ActivationInput) -> Result<u64>;
    fn owns_service(&self, _id: &str, _endpoint: &str, _proof: &str) -> Result<Option<String>> {
        Ok(None)
    }
    fn inspect(&self, id: &str) -> Result<AgentContainer>;
    fn ps(&self, query: &AgentdQuery) -> Result<Vec<AgentContainer>>;
    fn stop(&self, id: &str, stop: ContainerStop) -> Result<ContainerExit>;
    fn rm(&self, id: &str) -> Result<()>;
}

/// Legacy CRI adapters and node-local OneShot runner, provided at composition time.
pub trait RuntimeServices: Send + Sync {
    fn render(
        &self,
        spec: &ContainerStartSpec,
        backend: &str,
        messages: &[MailEnvelope],
        changes: &[String],
    ) -> String;
    fn one_shot(
        &self,
        runtime: Option<&dyn AgentdRuntime>,
        task: ScriptTask<'_>,
    ) -> Result<Option<String>>;
}
pub struct ScriptTask<'a> {
    pub id: &'a str,
    pub parent: &'a str,
    pub workspace: &'a std::path::Path,
    pub path: &'a str,
    pub source: Option<Vec<u8>>,
    pub timeout: u64,
}
