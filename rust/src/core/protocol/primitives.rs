//! Pod collaboration primitives (`@`, `fork`, `diff`, `merge`, `expand`, `join`),
//! `Memory Index` queries, and first-principles 3-tier real-time `Mail` filtering.

use super::entities::{JoinRule, WorkerTemplate};
use super::model::ArtifactRef;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// First-principles value tier of an incoming signal relative to an active Agent:
/// "Would ignoring this signal render the Agent's ongoing action wasted or wrong?"
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalImpact {
    /// Premise invalidated (run cancelled, contract rebound, competitive peer won, quota exhausted).
    InvalidatesPremise,
    /// Alters next local decision (blocking interface change merged, decision answered, constraint added).
    AltersNextDecision,
    /// Routine progress from unrelated peers; zero immediate decision impact.
    InformationalOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailDeliveryAction {
    /// Immediately preempt/stop the active container.
    PreemptStop,
    /// Inject a one-line summary + Memory Index ID at the next tool-call / turn boundary.
    InjectAtBoundary,
    /// Write silently to Memory Index only; never push into active context window.
    SilentIndexOnly,
}

pub fn classify_signal(impact: SignalImpact) -> MailDeliveryAction {
    match impact {
        SignalImpact::InvalidatesPremise => MailDeliveryAction::PreemptStop,
        SignalImpact::AltersNextDecision => MailDeliveryAction::InjectAtBoundary,
        SignalImpact::InformationalOnly => MailDeliveryAction::SilentIndexOnly,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MentionTarget {
    AgentName(String),
    Role(String),
    All,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailEnvelope {
    pub seq: u64,
    pub from: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_ref: Option<String>,
    pub impact: SignalImpact,
}

/// Declarative intent requests submitted by Agents to the API Server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrimitiveIntent {
    Fork {
        worker_id: String,
        from_agent_id: String,
        branch_name: String,
        base_rev: String,
        bind_to_agent: Option<String>,
    },
    Merge {
        worker_id: String,
        from_agent_id: String,
        source_branch: String,
        target_branch: String,
        expected_main_rev: String,
        summary: String,
        outputs: BTreeMap<String, ArtifactRef>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        output_files: BTreeMap<String, String>,
        seal_pod: bool,
    },
    Mention {
        worker_id: String,
        from_agent_id: String,
        target: MentionTarget,
        summary: String,
        detail: Option<String>,
        branch_ref: Option<String>,
        impact: SignalImpact,
    },
    Expand {
        worker_id: String,
        from_agent_id: String,
        children: Vec<WorkerTemplate>,
        join_rule: JoinRule,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentRecord {
    pub intent_id: String,
    pub run_id: String,
    pub node_id: String,
    pub worker_id: String,
    pub intent: PrimitiveIntent,
    pub applied: bool,
    pub rejected_reason: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffView {
    pub worker_id: String,
    pub base_ref: String,
    pub head_ref: String,
    pub changed_files: Vec<String>,
    pub patch: String,
}

/// Tree-indexed memory entry for active `Query` pull (prevents context window explosion).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub memory_id: String,
    pub run_id: String,
    pub node_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub tag: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_ref: Option<ArtifactRef>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryQuery {
    pub run_id: String,
    pub node_id: Option<String>,
    pub worker_id: Option<String>,
    pub tag: Option<String>,
    pub keyword: Option<String>,
    pub limit: usize,
}

/// Pre-entry minimal startup context assembled deterministically before waking an Agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentBootstrapBundle {
    pub run_id: String,
    pub node_id: String,
    pub worker_id: String,
    pub agent_id: String,
    pub worker_goal: String,
    pub mount_branch: String,
    pub worktree_path: String,
    pub pod_peers: Vec<String>,
    #[serde(default)]
    pub io_inputs: Vec<String>,
    #[serde(default)]
    pub io_outputs: Vec<String>,
    #[serde(default)]
    pub write_paths: Vec<String>,
    #[serde(default)]
    pub is_merger: bool,
    #[serde(default)]
    pub node_required_outputs: Vec<String>,
    /// Lightweight index map (summaries + memory_ids only; never full historical dumps).
    pub memory_map: Vec<MemoryEntry>,
}

/// Monotonic watch event emitted by API Server on any Spec or Status transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainEvent {
    pub seq: u64,
    pub run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub kind: String,
    pub summary: String,
    pub created_at: String,
}
