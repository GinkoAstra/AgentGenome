//! Subject 3: `Teacher` (DaemonSet remote collaborator).
//! Depends ONLY on `crate::core` (`CoreClient` & `core::protocol`), never touches SQLite directly.

use crate::core::client::CoreClient;
use crate::core::protocol::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SOP_GUIDE_TEMPLATE: &str = "\
# AgentGenome SOP Guide
- `Graph` (`nodes`): Breadth SOP stages & contracts.
- `Worker` (`Pod`): Depth task decomposition tree + sibling `depends_on` DAG + isolated Git worktrees.
- `Agent` (`Container`): Collaborative members inside a Pod (`@`, `fork`, `diff`, `merge`, `expand`).
";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeacherSessionDescriptor {
    pub endpoint: String,
    pub workspace: String,
    pub core_healthy: bool,
    pub guide_path: String,
}

pub struct TeacherDaemon {
    client: CoreClient,
    workspace: PathBuf,
}

impl TeacherDaemon {
    pub fn new(
        endpoint: impl Into<String>,
        token: impl Into<String>,
        workspace: impl AsRef<Path>,
    ) -> Result<Self> {
        let client = CoreClient::new(endpoint, token, Duration::from_secs(10))?;
        Ok(Self {
            client,
            workspace: workspace.as_ref().to_path_buf(),
        })
    }

    pub async fn prepare_workspace(&self) -> Result<TeacherSessionDescriptor> {
        fs::create_dir_all(&self.workspace)?;
        let guide_path = self.workspace.join("sop-guide.md");
        if !guide_path.exists() {
            fs::write(&guide_path, SOP_GUIDE_TEMPLATE)?;
        }
        let core_healthy = self.client.health().await.unwrap_or(false);
        Ok(TeacherSessionDescriptor {
            endpoint: self.client.endpoint().to_string(),
            workspace: self.workspace.to_string_lossy().to_string(),
            core_healthy,
            guide_path: guide_path.to_string_lossy().to_string(),
        })
    }
}
