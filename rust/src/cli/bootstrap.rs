//! Outer composition root: wires `database`, `adapter`, and `trace` into `core`.

use crate::adapter::{CliDriver, CliVendor, PiDriver, SharedAgentRuntime};
use crate::core::api::CoreApi;
use crate::core::controller::{GitNamespaceManager, PodController};
use crate::core::protocol::Result;
use crate::core::protocol::cri::AgentRuntime;
use crate::core::scheduler::Scheduler;
use crate::core::server::{RunningServer, ServerState, bind_listener, start_server_with_listener};
use crate::core::tools::AgentToolGateway;
use crate::database::{FsArtifactStore, SqlitePool, SqliteRepository};
use crate::trace::TraceService;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct BootstrapConfig {
    pub data_dir: PathBuf,
    pub bind_addr: SocketAddr,
    pub publisher_token: String,
    pub extra_runtimes: BTreeMap<String, Arc<dyn AgentRuntime>>,
}

pub struct AssembledSystem {
    pub api: Arc<CoreApi>,
    pub scheduler: Arc<Scheduler>,
    pub controller: Arc<PodController>,
    pub trace: Arc<TraceService>,
    pub server: RunningServer,
}

pub async fn launch_system(cfg: BootstrapConfig) -> Result<AssembledSystem> {
    std::fs::create_dir_all(&cfg.data_dir)?;
    let pool = Arc::new(SqlitePool::open(cfg.data_dir.join("state.sqlite3"))?);
    let repo = Arc::new(SqliteRepository::new(pool));
    let artifacts = Arc::new(FsArtifactStore::new(cfg.data_dir.join("artifacts"))?);
    let namespaces = Arc::new(GitNamespaceManager::new(cfg.data_dir.join("pods"))?);

    let api = Arc::new(CoreApi::new(repo, artifacts, namespaces));
    let tools = Arc::new(AgentToolGateway::new(Arc::clone(&api)));
    let trace = Arc::new(TraceService::new(Arc::clone(&api)));

    let rt_root = cfg.data_dir.join("runtimes");
    let mut runtimes = default_runtimes(&rt_root)?;
    for (k, v) in cfg.extra_runtimes {
        runtimes.insert(k, v);
    }

    let (listener, endpoint) = bind_listener(cfg.bind_addr).await?;

    let scheduler = Arc::new(Scheduler::new(
        "sched-main",
        "kubelet-local",
        Arc::clone(&api),
    ));
    let controller = Arc::new(PodController::new(
        "kubelet-local",
        Arc::clone(&api),
        runtimes,
        Some(endpoint.as_str().to_owned()),
    ));

    let state = ServerState {
        api: Arc::clone(&api),
        tools,
        publisher_token: cfg.publisher_token,
        trace: Some(Arc::clone(&trace) as Arc<dyn crate::core::protocol::ports::TraceObserver>),
    };
    let extra_routes = Some(Arc::clone(&trace).web_routes());
    let server = start_server_with_listener(
        listener,
        endpoint,
        state,
        Arc::clone(&scheduler),
        Arc::clone(&controller),
        extra_routes,
    )
    .await?;

    Ok(AssembledSystem {
        api,
        scheduler,
        controller,
        trace,
        server,
    })
}

pub fn default_runtimes(rt_root: &Path) -> Result<BTreeMap<String, Arc<dyn AgentRuntime>>> {
    let mut map: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
    map.insert(
        "pi".into(),
        Arc::new(SharedAgentRuntime::new(
            rt_root,
            PiDriver {
                executable: PathBuf::from("pi"),
                model: None,
            },
        )?),
    );
    for (vendor, bin) in [
        (CliVendor::Codex, "codex"),
        (CliVendor::Qoder, "qodercli"),
        (CliVendor::Claude, "claude"),
    ] {
        map.insert(
            vendor.as_str().into(),
            Arc::new(SharedAgentRuntime::new(
                rt_root,
                CliDriver {
                    vendor,
                    executable: PathBuf::from(bin),
                    model: None,
                },
            )?),
        );
    }
    Ok(map)
}
