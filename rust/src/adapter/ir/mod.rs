//! Unified Agent IR: upward `AgentEvent` vocabulary and downward `DriverLaunch` spec.
//! Every driver (`Pi`, `Codex`, `Qoder`, `Claude`, `Program`) translates raw lines into `AgentEvent`,
//! allowing a single shared aggregator in `adapter::runtime` to compute `ContainerObservation` and `LogPage`.

use crate::core::protocol::Result;
use crate::core::protocol::cri::{ContainerStartSpec, RuntimeCapabilities, TurnInput};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    SessionBound {
        session_id: String,
    },
    TurnStarted {
        delivery_seq: u64,
    },
    AssistantText {
        text: String,
    },
    UsageReported {
        provider_calls: Option<u64>,
        tokens: Option<u64>,
    },
    ToolStarted {
        call_id: String,
        tool_name: String,
    },
    ToolFinished {
        call_id: String,
        tool_name: String,
        ok: bool,
        error: Option<String>,
    },
    TurnCompleted {
        summary: Option<String>,
    },
    TurnFailed {
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct DriverLaunch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub stdin_payload: String,
}

/// Thin vendor translator trait: maps downward launch arguments & upward JSONL events.
pub trait VendorDriver: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> RuntimeCapabilities;
    fn build_launch(
        &self,
        spec: &ContainerStartSpec,
        input: &TurnInput,
        session_ref: Option<&str>,
    ) -> Result<DriverLaunch>;
    fn parse_event_line(&self, line: &str) -> Option<AgentEvent>;
}
