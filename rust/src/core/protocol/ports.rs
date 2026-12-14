//! Hexagonal Ports defined by `core::protocol` and implemented by outer satellites
//! (`database/`, `trace/`, and `core::controller` namespace workspace driver).

use super::entities::{
    Agent, AgentSpec, AgentStatus, MergeConflict, Node, Run, Worker, WorkerSpec, WorkerStatus,
};
use super::error::Result;
use super::model::ArtifactRef;
use super::primitives::{DiffView, DomainEvent, IntentRecord, MemoryEntry, MemoryQuery};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ControllerNode {
    pub controller_id: String,
    pub labels: BTreeMap<String, String>,
    pub active_sessions: Vec<String>,
    pub last_heartbeat_ms: i64,
}

pub enum TeacherEffect<'a> {
    Enqueue(&'a Worker, &'a Agent),
    Approve(&'a Node),
    Reserve,
    Reply(&'a str),
}

/// Persistence port implemented by `database/` (`core` has zero raw SQL).
pub trait StateRepository: Send + Sync {
    /// CAS the target, append the event and persist the replay receipt together.
    fn teacher_effect(
        &self,
        run: &Run,
        key: &str,
        receipt: &str,
        effect: TeacherEffect<'_>,
    ) -> Result<Option<DomainEvent>>;
    fn apply_schedule(
        &self,
        snap: &crate::core::scheduler::RunSnapshot,
        patches: &[crate::core::scheduler::SpecPatch],
        limit: usize,
    ) -> Result<Vec<DomainEvent>>;
    fn list_workers_by_controller(&self, controller_id: &str) -> Result<(u64, Vec<Worker>)>;
    fn count_active_containers(&self) -> Result<usize>;
    fn record_controller_heartbeat(&self, node: &ControllerNode) -> Result<()>;
    fn healthy_controllers(&self, since: i64) -> Result<Vec<ControllerNode>>;
    fn sync_status_event(
        &self,
        controller_id: &str,
        agent: &Agent,
        summary: &str,
    ) -> Result<(Agent, DomainEvent)>;
    fn create_run_once(
        &self,
        key: &str,
        run: &Run,
        nodes: &[Node],
    ) -> Result<(Run, Option<DomainEvent>)>;
    // Runs
    fn create_run(&self, run: &Run, nodes: &[Node]) -> Result<()>;
    fn get_run(&self, run_id: &str) -> Result<Run>;
    fn list_runs(&self, limit: usize) -> Result<Vec<Run>>;
    fn update_run(&self, run: &Run, expected_revision: u64) -> Result<Run>;

    // Nodes (SOP Breadth Graph)
    fn get_node(&self, node_id: &str) -> Result<Node>;
    fn list_nodes(&self, run_id: &str) -> Result<Vec<Node>>;
    fn update_node(&self, node: &Node, expected_revision: u64) -> Result<Node>;

    // Workers (Depth Task Tree + Sibling DAG / Pods) — Spec & Status strictly isolated at SQL level
    fn create_worker(&self, worker: &Worker, agents: &[Agent]) -> Result<()>;
    fn get_worker(&self, worker_id: &str) -> Result<Worker>;
    fn list_workers_by_run(&self, run_id: &str) -> Result<Vec<Worker>>;
    fn list_workers_by_node(&self, node_id: &str) -> Result<Vec<Worker>>;
    fn update_worker_spec(
        &self,
        worker_id: &str,
        spec: &WorkerSpec,
        expected_revision: u64,
    ) -> Result<Worker>;
    fn update_worker_status(
        &self,
        worker_id: &str,
        status: &WorkerStatus,
        clear_pending_merge: bool,
        expected_revision: u64,
    ) -> Result<Worker>;

    // Agents (Containers inside a Worker Pod) — Spec & Status strictly isolated at SQL level
    fn get_agent(&self, agent_id: &str) -> Result<Agent>;
    fn list_agents_by_worker(&self, worker_id: &str) -> Result<Vec<Agent>>;
    fn update_agent_spec(
        &self,
        agent_id: &str,
        spec: &AgentSpec,
        expected_revision: u64,
    ) -> Result<Agent>;
    fn update_agent_status(
        &self,
        agent_id: &str,
        status: &AgentStatus,
        expected_revision: u64,
    ) -> Result<Agent>;

    // Intents (`fork`, `merge`, `@`, `expand`)
    fn append_intent(&self, record: &IntentRecord) -> Result<()>;
    fn list_pending_intents(&self, run_id: &str) -> Result<Vec<IntentRecord>>;
    fn mark_intent_resolved(&self, intent_id: &str, rejected_reason: Option<&str>) -> Result<()>;

    // Memory Index
    fn put_memory(&self, entry: &MemoryEntry) -> Result<()>;
    fn query_memory(&self, query: &MemoryQuery) -> Result<Vec<MemoryEntry>>;

    // Monotonic Watch Event Log
    fn append_event(
        &self,
        run_id: &str,
        node_id: Option<&str>,
        worker_id: Option<&str>,
        agent_id: Option<&str>,
        kind: &str,
        summary: &str,
    ) -> Result<DomainEvent>;
    fn watch_events(
        &self,
        run_id: Option<&str>,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<DomainEvent>>;
    fn recent_run_events(&self, run_id: &str, limit: usize) -> Result<Vec<DomainEvent>>;

    // Idempotency
    fn get_idempotency(&self, key: &str) -> Result<Option<String>>;
    fn put_idempotency(&self, key: &str, response_json: &str) -> Result<()>;
}

/// Content-addressed immutable blob persistence port implemented by `database/`.
pub trait ArtifactStore: Send + Sync {
    fn put(&self, data: &[u8], media_type: &str) -> Result<ArtifactRef>;
    fn get(&self, reference: &ArtifactRef) -> Result<Vec<u8>>;
}

#[derive(Debug, Clone)]
pub enum MergeOutcome {
    Merged {
        prev_head_rev: String,
        new_head_rev: String,
    },
    Conflicted(MergeConflict),
}

/// Pod Namespace & Worktree isolation port managed by `Controller (Kubelet)`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct VolumeBinding {
    pub host_dir: PathBuf,
    pub mode: String,
}
pub trait NamespaceManager: Send + Sync {
    fn mount_volumes(&self, pod: &Path, names: &[String]) -> Result<String>;
    fn publish_volumes(
        &self,
        pod: &Path,
        branch: &str,
        names: &[String],
        paths: &[String],
        allow: &[String],
    ) -> Result<()>;
    /// Initialize shared Pod root + `main` git repository seeded with `inputs` and read-only `mounts`, returning `(pod_dir, main_head_rev)`.
    fn init_pod(
        &self,
        worker_id: &str,
        inputs: &BTreeMap<String, Vec<u8>>,
        mounts: &BTreeMap<String, Vec<u8>>,
    ) -> Result<(PathBuf, String)>;

    /// Ensure an isolated Git worktree exists for `branch` starting at `base_rev`, returning `(worktree_path, head_rev)`.
    fn ensure_branch(
        &self,
        pod_dir: &Path,
        branch: &str,
        base_rev: &str,
    ) -> Result<(PathBuf, String)>;

    /// Compute read-only diff between `base_ref` and `head_ref` inside the Pod repository.
    fn diff(
        &self,
        pod_dir: &Path,
        worker_id: &str,
        base_ref: &str,
        head_ref: &str,
    ) -> Result<DiffView>;

    /// Snapshot uncommitted edits in `branch` worktree and attempt atomic merge into `target_branch`.
    fn merge_branch(
        &self,
        pod_dir: &Path,
        source_branch: &str,
        target_branch: &str,
        expected_target_rev: &str,
        message: &str,
    ) -> Result<MergeOutcome>;

    /// Read current commit hash of `branch` (auto-committing dirty worktree changes first if present).
    fn sync_branch_head(&self, pod_dir: &Path, branch: &str) -> Result<String>;

    /// List modified or untracked paths in `branch` worktree relative to `base_rev`, reverting if `revert` is requested.
    fn changed_paths(&self, pod_dir: &Path, branch: &str, base_rev: &str) -> Result<Vec<String>>;

    /// Reset `branch` worktree to `target_rev` (or `HEAD` if empty) and clean untracked files.
    fn revert_worktree(&self, pod_dir: &Path, branch: &str, target_rev: &str) -> Result<()>;
}

/// Read-only projection port implemented by `trace/`.
pub trait TraceObserver: Send + Sync {
    fn run_projection_json(&self, run_id: &str) -> Result<String>;
}

/// Pluggable workspace file materialization port: resolves logical Pod output paths
/// (e.g. `out/package.tar.gz`) into raw bytes + media type so the Core API protocol stays
/// bound strictly to content-addressed `ArtifactRef` while storage backends remain swappable.
pub trait WorkspaceMaterializer: Send + Sync {
    fn read_output(&self, workspace_root: &Path, logical_path: &str) -> Result<(Vec<u8>, String)>;
}
