use agentgenome::Result;
use agentgenome::core::protocol::ports::StateRepository;
use agentgenome::database::SqliteRepository;
fn sql_err(e: rusqlite::Error) -> agentgenome::Error {
    agentgenome::Error::internal(e.to_string())
}
use agentgenome::core::{
    api::CoreApi,
    controller::GitNamespaceManager,
    protocol::{
        ErrorCode,
        compiler::compile_package,
        cri::*,
        entities::*,
        model::{Actor, Usage},
    },
};
use agentgenome::database::{FsArtifactStore, SqlitePool};
use std::{path::Path, sync::Arc};

fn setup(dir: &Path) -> Result<(Arc<CoreApi>, Worker, Agent)> {
    let repo = Arc::new(SqliteRepository::new(Arc::new(SqlitePool::open(
        dir.join("old.db"),
    )?)));
    let api = Arc::new(CoreApi::new(
        repo,
        Arc::new(FsArtifactStore::new(dir.join("art"))?),
        Arc::new(GitNamespaceManager::new(dir.join("pods"))?),
    ));
    let graph = compile_package(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/create-sop"),
        None,
        None,
    )?
    .graph;
    let actor = Actor::scheduler("s");
    let run = api.create_workload(
        &actor,
        graph,
        Default::default(),
        DesiredRunState::Running,
        "test",
        WorkloadKind::Daemon,
        "custom".into(),
    )?;
    let spec = api.get_run(&run.meta.id)?.spec;
    assert!(!spec.images.is_empty() && !spec.edges.is_empty());
    assert_eq!(
        (spec.workload_kind, spec.scheduler_name.as_str()),
        (WorkloadKind::Daemon, "custom")
    );
    let n = &api.list_nodes(&run.meta.id)?[0];
    let w = api.spawn_worker_pod(
        &actor,
        &run.meta.id,
        &n.meta.id,
        None,
        None,
        n.spec.root_workers[0].clone(),
        vec![],
        Default::default(),
        "local",
    )?;
    let a = api.list_agents_by_worker(&w.meta.id)?.remove(0);
    Ok((api, w, a))
}

fn done() -> AgentSyncState {
    AgentSyncState {
        state: ContainerState::Idle,
        session_id: Some("session".into()),
        input_seq: 1,
        state_since_ms: 77,
        last_exit: Some(ContainerExit {
            code: 0,
            state: ContainerState::Idle,
            reason: None,
            output: ActivationOutput {
                brief: ControlBrief {
                    kind: BriefKind::Report,
                    status: BriefStatus::Ok,
                    summary: "done".into(),
                    action_hint: None,
                    checkpoints: vec![],
                    refs: vec![],
                },
                artifacts: Default::default(),
            },
            metrics: RunMetrics {
                usage: Usage {
                    tokens: Some(31),
                    ..Default::default()
                },
                ..Default::default()
            },
        }),
    }
}

#[test]
fn old_snapshot_and_controller_heartbeat() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (api, _, agent) = setup(dir.path())?;
    drop(api);
    let path = dir.path().join("old.db");
    let conn = rusqlite::Connection::open(&path).map_err(sql_err)?;
    conn.execute_batch("UPDATE runs SET spec_json=json_remove(spec_json,'$.workload_kind','$.scheduler_name','$.edges','$.images','$.layers'); DROP TABLE IF EXISTS controllers;").map_err(sql_err)?;
    drop(conn);
    let repo = SqliteRepository::new(Arc::new(SqlitePool::open(&path)?));
    let old = repo.get_run(&agent.spec.run_id)?;
    assert_eq!(old.spec.workload_kind, WorkloadKind::Run);
    assert_eq!(old.spec.scheduler_name, "default");
    assert!(old.spec.images.is_empty() && repo.get_agent(&agent.meta.id)?.status.sync.is_none());
    assert!(!repo.recent_run_events(&old.meta.id, 10)?.is_empty());
    let api = CoreApi::new(
        Arc::new(repo),
        Arc::new(FsArtifactStore::new(dir.path().join("art"))?),
        Arc::new(GitNamespaceManager::new(dir.path().join("pods"))?),
    );
    assert!(api.list_healthy_controllers(1000)?.is_empty());
    api.record_controller_heartbeat("local", Default::default(), vec!["s".into()])?;
    let list = api.list_healthy_controllers(5000)?;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].active_sessions, ["s"]);
    Ok(())
}

#[test]
fn sync_cas_never_overwrites_spec_or_charges_twice() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (api, _, a) = setup(dir.path())?;
    let id = &a.meta.id;
    let state = done();
    let ctrl = Actor::controller("local");
    let rev = a.meta.revision;
    for actor in [Actor::scheduler("s"), Actor::controller("other")] {
        assert_eq!(
            api.sync_agent_state(&actor, id, &state, rev)
                .unwrap_err()
                .code,
            ErrorCode::Unauthorized
        );
    }
    let mut incomplete = state.clone();
    incomplete.last_exit = None;
    assert_eq!(
        api.sync_agent_state(&ctrl, id, &incomplete, rev)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    let mut bad = state.clone();
    if let Some(exit) = bad.last_exit.as_mut() {
        exit.output.brief.refs.push("x".repeat(2048));
    }
    assert_eq!(
        api.sync_agent_state(&ctrl, id, &bad, rev)
            .unwrap_err()
            .code
            .http_status(),
        400
    );
    assert_eq!(api.get_agent(id)?.meta.revision, rev);
    let mut spec = a.spec.clone();
    spec.desired = DesiredState::Stopped;
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> Result<()> {
        let t = scope.spawn(|| {
            barrier.wait();
            api.sync_agent_state(&ctrl, id, &state, rev)
        });
        barrier.wait();
        if let Err(e) = api.update_agent_spec(&Actor::scheduler("s"), id, &spec, rev, "stop") {
            assert_eq!(e.code, ErrorCode::RevisionConflict);
            api.update_agent_spec(
                &Actor::scheduler("s"),
                id,
                &spec,
                api.get_agent(id)?.meta.revision,
                "stop",
            )?;
        }
        t.join()
            .map_err(|_| agentgenome::core::protocol::Error::internal("sync thread"))??;
        Ok(())
    })?;
    let updated = api.sync_agent_state(&ctrl, id, &state, rev)?;
    assert_eq!(updated.status.usage.tokens, Some(31));
    assert_eq!(updated.spec.desired, DesiredState::Stopped);
    assert_eq!(updated.meta.revision, rev + 2);
    let events = api.watch_events(None, 0, 100)?;
    let briefs: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "agent_state_synced")
        .collect();
    assert_eq!(briefs.len(), 1);
    assert_eq!(
        serde_json::from_str::<ControlBrief>(&briefs[0].summary)
            .unwrap()
            .status,
        BriefStatus::Ok
    );
    let mut next = state.clone();
    next.input_seq += 1;
    next.state_since_ms += 1;
    next.state = ContainerState::Running;
    next.last_exit = None;
    api.sync_agent_state(&ctrl, id, &next, rev)?;
    assert_eq!(api.count_active_containers()?, 1);
    next.state = ContainerState::Idle;
    next.last_exit = state.last_exit.clone();
    let charged = api.sync_agent_state(&ctrl, id, &next, rev)?;
    assert_eq!(charged.status.usage.tokens, Some(62));
    assert_eq!(
        api.sync_agent_state(&ctrl, id, &state, rev)?.status,
        charged.status
    );
    Ok(())
}

#[test]
fn watch_replays_between_list_and_subscribe_and_filters() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (api, w, _) = setup(dir.path())?;
    let (seq, workers) = api.list_assigned_workers("local")?;
    assert_eq!(workers.len(), 1);
    assert!(api.list_assigned_workers("remote")?.1.is_empty());
    let mut spec = w.spec;
    spec.allocated = true;
    api.update_worker_spec(
        &Actor::scheduler("s"),
        &w.meta.id,
        &spec,
        w.meta.revision,
        "assign",
    )?;
    let mut local = api.watch_controller_specs("local", seq);
    let mut remote = api.watch_controller_specs("remote", seq);
    tokio::runtime::Runtime::new()?.block_on(async {
        use tokio::time::{Duration, timeout};
        let batch = timeout(Duration::from_secs(2), local.recv())
            .await
            .map_err(|_| agentgenome::core::protocol::Error::internal("missed spec"))??;
        assert!(
            !batch.snapshot
                && batch.version > seq
                && batch.workers.len() == 1
                && batch.workers[0].spec.allocated
        );
        assert!(
            timeout(Duration::from_millis(40), remote.recv())
                .await
                .is_err()
        );
        Ok(())
    })
}

#[test]
fn http_daemons_and_controller_endpoints() -> std::result::Result<(), Box<dyn std::error::Error>> {
    use agentgenome::core::{
        server::{ServerState, build_router},
        tools::AgentToolGateway,
    };
    let dir = tempfile::tempdir()?;
    let (api, w, _) = setup(dir.path())?;
    let graph = compile_package(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/create-sop"),
        None,
        None,
    )?
    .graph;
    let state = ServerState {
        api: api.clone(),
        tools: Arc::new(AgentToolGateway::new(api.clone())),
        publisher_token: "test".into(),
        trace: None,
    };
    tokio::runtime::Runtime::new()?.block_on(async move{
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base=format!("http://{}/v1",listener.local_addr()?);
        let server=tokio::spawn(async move{axum::serve(listener,build_router(state,None)).await});
        let http=reqwest::Client::builder().no_proxy().build()?;
        let beat=format!("{base}/controllers/local/heartbeat");
        let body=serde_json::json!({"active_sessions":["session"]});
        assert_eq!(http.post(&beat).bearer_auth("agent|r|w|a").json(&body).send().await?.status(),401);
        http.post(beat).bearer_auth("test").json(&body).send().await?.error_for_status()?;
        assert_eq!(api.list_healthy_controllers(5000)?[0].active_sessions,["session"]);
        let baseline=http.get(format!("{base}/controllers/local/workers")).bearer_auth("test").send().await?.error_for_status()?.json::<serde_json::Value>().await?;
        assert_eq!(baseline["workers"][0]["meta"]["id"],w.meta.id);
        assert!(baseline["version"].as_u64().is_some_and(|seq|seq>0));
        for (path,kind) in [("runs",WorkloadKind::Run),("daemons",WorkloadKind::Daemon)]{
            let run=http.post(format!("{base}/{path}")).bearer_auth("test")
                .json(&serde_json::json!({"graph":graph,"request_id":path,"scheduler_name":"plugin","draft":true}))
                .send().await?.error_for_status()?.json::<Run>().await?;
            assert_eq!(run.spec.workload_kind,kind);
            assert_eq!(run.spec.scheduler_name,"plugin");
        }
        let daemons=http.get(format!("{base}/daemons")).bearer_auth("test").send().await?.error_for_status()?.json::<Vec<Run>>().await?;
        assert_eq!(daemons.len(),2);
        assert!(daemons.iter().all(|r|r.spec.workload_kind==WorkloadKind::Daemon));
        server.abort();
        Ok(())
    })
}

#[test]
fn reassignment_revokes_previous_controller_and_request_key_is_atomic() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (api, mut worker, _) = setup(dir.path())?;
    let mut second = api
        .get_node(&worker.spec.node_id)?
        .spec
        .root_workers
        .remove(0);
    second.local_id = "other".into();
    let other = api.spawn_worker_pod(
        &Actor::scheduler("s"),
        &worker.spec.run_id,
        &worker.spec.node_id,
        None,
        None,
        second,
        vec![],
        Default::default(),
        "local",
    )?;
    let (seq, workers) = api.list_assigned_workers("local")?;
    assert_eq!(workers.len(), 2);
    worker.spec.controller_id = "remote".into();
    api.update_worker_spec(
        &Actor::scheduler("s"),
        &worker.meta.id,
        &worker.spec,
        worker.meta.revision,
        "move",
    )?;
    let mut watch = api.watch_controller_specs("local", seq);
    let mut remote = api.watch_controller_specs("remote", seq);
    tokio::runtime::Runtime::new()?.block_on(async {
        use tokio::time::{Duration, timeout};
        let revoked = timeout(Duration::from_secs(1), watch.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(revoked.snapshot);
        assert_eq!(revoked.workers.len(), 1);
        assert_eq!(revoked.workers[0].meta.id, other.meta.id);
        assert_eq!(
            timeout(Duration::from_secs(1), remote.recv())
                .await
                .unwrap()
                .unwrap()
                .workers
                .len(),
            1
        );
    });
    let graph = compile_package(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/create-sop"),
        None,
        None,
    )?
    .graph;
    let gate = std::sync::Barrier::new(2);
    let submit = |kind| {
        gate.wait();
        api.create_workload(
            &Actor::publisher("p"),
            graph.clone(),
            Default::default(),
            DesiredRunState::Draft,
            "shared",
            kind,
            "default".into(),
        )
    };
    let (a, b) = std::thread::scope(|s| {
        let t = s.spawn(|| submit(WorkloadKind::Daemon));
        let a = submit(WorkloadKind::Run);
        (a, t.join().unwrap())
    });
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(
        a.err().or_else(|| b.err()).unwrap().code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(api.list_runs(100)?.len(), 2);
    Ok(())
}
