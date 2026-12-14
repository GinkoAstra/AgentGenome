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
    let root = cfg.data_dir.clone();
    launch_with_runtime(cfg, &root).await
}

// A managed control plane retains the legacy data/ database and Pod layout.
// Both managed and manual agentd always bind <home>/agentd.sock.
fn artifact_dir(home: &Path) -> PathBuf {
    let old = home.join("data/artifacts");
    if old.is_dir() {
        old
    } else {
        home.join("artifacts")
    }
}
pub(super) async fn launch_with_runtime(
    cfg: BootstrapConfig,
    root: &Path,
) -> Result<AssembledSystem> {
    std::fs::create_dir_all(&cfg.data_dir)?;
    super::daemon::prepare_volumes(root, &cfg.data_dir)?;
    let pool = Arc::new(SqlitePool::open(cfg.data_dir.join("state.sqlite3"))?);
    let repo = Arc::new(SqliteRepository::new(pool));
    let artifacts = Arc::new(FsArtifactStore::new(artifact_dir(root))?);
    let namespaces = Arc::new(GitNamespaceManager::new(cfg.data_dir.join("pods"))?);

    let api = Arc::new(CoreApi::new(repo, artifacts.clone(), namespaces));
    let home = root.to_path_buf();
    let tools = Arc::new(
        AgentToolGateway::new(Arc::clone(&api)).with_registry(Arc::new(move |name| {
            super::packages::installed_sop(&home, name)
        })),
    );
    let trace =
        Arc::new(TraceService::new(Arc::clone(&api)).with_data(root.canonicalize()?, artifacts));

    let rt_root = cfg.data_dir.join("runtimes");
    let mut runtimes = default_runtimes(&rt_root)?;
    for (k, v) in &cfg.extra_runtimes {
        runtimes.insert(k.clone(), v.clone());
    }

    let (listener, endpoint) = bind_listener(cfg.bind_addr).await?;

    let limit = std::env::var("AG_MAX_CONCURRENT_CONTAINERS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(8);
    let scheduler =
        Arc::new(Scheduler::new("sched-main", "kubelet-local", Arc::clone(&api)).with_limit(limit));
    let controller = Arc::new(if cfg.extra_runtimes.is_empty() {
        PodController::connected(
            "kubelet-local",
            Arc::new(crate::core::controller::LocalControlPlaneClient(
                api.clone(),
            )),
            Arc::new(agentd_client(root, "kubelet-local")),
            endpoint.clone(),
            runtime_services(),
        )
    } else {
        PodController::new(
            "kubelet-local",
            Arc::clone(&api),
            runtimes,
            Some(endpoint.as_str().to_owned()),
        )
        .with_services(runtime_services())
    });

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

pub fn exec_turn(args: &[String]) -> Result<()> {
    crate::adapter::agentd::exec_turn(args)
}

pub fn supervise_turn(args: &[String]) -> Result<()> {
    crate::adapter::agentd::supervise(args)
}

pub fn serve_agentd(home: &Path) -> Result<()> {
    crate::adapter::agentd::serve(home, Arc::new(FsArtifactStore::new(artifact_dir(home))?))
}
pub fn agentd_client(home: &Path, parent: &str) -> crate::adapter::agentd::AgentdClient {
    crate::adapter::agentd::AgentdClient::new(home, parent)
}

pub fn runtime_services() -> Arc<dyn crate::core::protocol::cri::RuntimeServices> {
    Arc::new(crate::adapter::runtime::Services)
}
