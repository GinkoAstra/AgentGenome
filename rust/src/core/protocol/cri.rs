//! CRI (Container Runtime Interface) for a single `Agent` container.
//! Implemented by `adapter/` drivers (`pi`, `cli`, `program`).

use super::entities::AgentPhase;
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
    pub instructions: String,
    pub worktree_path: String,
    #[serde(default)]
    pub host_tools: Vec<String>,
    pub granted_tools: Vec<String>,
    pub bootstrap: AgentBootstrapBundle,
    pub tool_endpoint: Option<String>,
    pub tool_token: Option<String>,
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
