//! Transport boundary for the local node. The client cannot update scheduler specs.
use super::*;
use crate::core::{
    api::SpecWatchStream,
    protocol::{
        entities::{Node, Run},
        ports::NamespaceManager,
    },
};
pub trait ControlPlaneClient: Send + Sync {
    fn list_assigned_workers(&self, id: &str) -> Result<(u64, Vec<Worker>)>;
    fn watch_controller_specs(&self, id: &str, since_seq: u64) -> SpecWatchStream;
    fn sync_agent_state(
        &self,
        actor: &Actor,
        agent_id: &str,
        sync: &AgentSyncState,
        expected_rev: u64,
    ) -> Result<Agent>;
    fn record_controller_heartbeat(
        &self,
        id: &str,
        labels: BTreeMap<String, String>,
        active_sessions: Vec<String>,
    ) -> Result<()>;
    fn report_worker_status(
        &self,
        actor: &Actor,
        worker_id: &str,
        status: &WorkerStatus,
        clear_pending_merge: bool,
        expected_rev: u64,
    ) -> Result<Worker>;
    fn report_agent_status(
        &self,
        actor: &Actor,
        agent_id: &str,
        status: &AgentStatus,
        expected_rev: u64,
    ) -> Result<Agent>;
    fn get_worker(&self, worker_id: &str) -> Result<Worker>;
    fn get_agent(&self, agent_id: &str) -> Result<Agent>;
    fn list_workers_by_run(&self, run_id: &str) -> Result<Vec<Worker>>;
    fn list_agents_by_worker(&self, worker_id: &str) -> Result<Vec<Agent>>;
    fn get_node(&self, node_id: &str) -> Result<Node>;
    fn get_run(&self, run_id: &str) -> Result<Run>;
    fn get_artifact(&self, _actor: &Actor, reference: &ArtifactRef) -> Result<Vec<u8>>;
    fn put_artifact(&self, _actor: &Actor, data: &[u8], media_type: &str) -> Result<ArtifactRef>;
    fn namespaces(&self) -> &Arc<dyn NamespaceManager>;
    fn put_memory(&self, _actor: &Actor, entry: MemoryEntry) -> Result<MemoryEntry>;
    fn query_memory(&self, query: &MemoryQuery) -> Result<Vec<MemoryEntry>>;
}
pub struct LocalControlPlaneClient(pub Arc<CoreApi>);
impl ControlPlaneClient for LocalControlPlaneClient {
    fn list_assigned_workers(&self, id: &str) -> Result<(u64, Vec<Worker>)> {
        self.0.list_assigned_workers(id)
    }
    fn watch_controller_specs(&self, id: &str, since_seq: u64) -> SpecWatchStream {
        self.0.watch_controller_specs(id, since_seq)
    }
    fn sync_agent_state(
        &self,
        actor: &Actor,
        agent_id: &str,
        sync: &AgentSyncState,
        expected_rev: u64,
    ) -> Result<Agent> {
        self.0.sync_agent_state(actor, agent_id, sync, expected_rev)
    }
    fn record_controller_heartbeat(
        &self,
        id: &str,
        labels: BTreeMap<String, String>,
        active_sessions: Vec<String>,
    ) -> Result<()> {
        self.0
            .record_controller_heartbeat(id, labels, active_sessions)
    }
    fn report_worker_status(
        &self,
        actor: &Actor,
        worker_id: &str,
        status: &WorkerStatus,
        clear_pending_merge: bool,
        expected_rev: u64,
    ) -> Result<Worker> {
        self.0
            .report_worker_status(actor, worker_id, status, clear_pending_merge, expected_rev)
    }
    fn report_agent_status(
        &self,
        actor: &Actor,
        agent_id: &str,
        status: &AgentStatus,
        expected_rev: u64,
    ) -> Result<Agent> {
        self.0
            .report_agent_status(actor, agent_id, status, expected_rev)
    }
    fn get_worker(&self, worker_id: &str) -> Result<Worker> {
        self.0.get_worker(worker_id)
    }
    fn get_agent(&self, agent_id: &str) -> Result<Agent> {
        self.0.get_agent(agent_id)
    }
    fn list_workers_by_run(&self, run_id: &str) -> Result<Vec<Worker>> {
        self.0.list_workers_by_run(run_id)
    }
    fn list_agents_by_worker(&self, worker_id: &str) -> Result<Vec<Agent>> {
        self.0.list_agents_by_worker(worker_id)
    }
    fn get_node(&self, node_id: &str) -> Result<Node> {
        self.0.get_node(node_id)
    }
    fn get_run(&self, run_id: &str) -> Result<Run> {
        self.0.get_run(run_id)
    }
    fn get_artifact(&self, _actor: &Actor, reference: &ArtifactRef) -> Result<Vec<u8>> {
        self.0.get_artifact(_actor, reference)
    }
    fn put_artifact(&self, _actor: &Actor, data: &[u8], media_type: &str) -> Result<ArtifactRef> {
        self.0.put_artifact(_actor, data, media_type)
    }
    fn namespaces(&self) -> &Arc<dyn NamespaceManager> {
        self.0.namespaces()
    }
    fn put_memory(&self, _actor: &Actor, entry: MemoryEntry) -> Result<MemoryEntry> {
        self.0.put_memory(_actor, entry)
    }
    fn query_memory(&self, query: &MemoryQuery) -> Result<Vec<MemoryEntry>> {
        self.0.query_memory(query)
    }
}
