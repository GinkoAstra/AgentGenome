//! Unified Bidirectional Agent IR:
//! - Downward: `ToolMcpMount` + `DriverLaunch` (translates canonical `granted_tools` into vendor CLI flags)
//! - Upward: `AgentEvent` stream (folded uniformly into `ContainerObservation` & `LogPage`)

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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cached_input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_tokens: Option<u64>,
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

/// Canonical downward IR describing the scoped Pod MCP tool server mounted into a container turn.
#[derive(Debug, Clone)]
pub struct ToolMcpMount {
    pub server_name: String,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub mcp_config_file: PathBuf,
}

#[derive(Debug, Clone)]
pub struct DriverLaunch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub stdin_payload: String,
}

/// Thin vendor translator trait: maps downward launch arguments/MCP mounts & upward JSONL events.
pub trait VendorDriver: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> RuntimeCapabilities;
    fn build_launch(
        &self,
        spec: &ContainerStartSpec,
        input: &TurnInput,
        session_ref: Option<&str>,
        tool_mount: Option<&ToolMcpMount>,
    ) -> Result<DriverLaunch>;
    fn parse_event_line(&self, line: &str) -> Option<AgentEvent>;
    fn parse_event_lines(&self, line: &str) -> Vec<AgentEvent> {
        self.parse_event_line(line).into_iter().collect()
    }
}
