use agentgenome::Result;
use agentgenome::core::api::CoreApi;
use agentgenome::core::controller::GitNamespaceManager;
use agentgenome::core::protocol::{cri::*, entities::*, graph::*, image::*, model::*};
use agentgenome::core::scheduler::*;
use agentgenome::database::{FsArtifactStore, SqlitePool, SqliteRepository};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};
use tempfile::TempDir;
fn tempdir() -> Result<TempDir> {
    Ok(tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?)
}
fn single_agent_worker(local_id: &str, deps: &[&str], quota: Quota) -> WorkerTemplate {
    WorkerTemplate {
        local_id: local_id.into(),
        alias: None,
        goal: format!("goal:{local_id}"),
        depends_on: deps.iter().map(|s| (*s).to_string()).collect(),
        quota,
        permissions: PermissionSet {
            allowed_tools: BTreeSet::from(["*".into()]),
            allow_shell: false,
            allow_expand: true,
            allow_merge: true,
        },
        mounts: BTreeMap::new(),
        agents: vec![AgentTemplate {
            name: "main".into(),
            alias: None,
            role: "worker".into(),
            backend_ref: "script".into(),
            agent_ref: "agent:default".into(),
            model: None,
            reasoning_effort: None,
            session_mode: Default::default(),
            instructions: "do work".into(),
            mount_branch: "main".into(),
            host_tools: Vec::new(),
            granted_tools: Vec::new(),
            write_paths: Vec::new(),
            io_inputs: Vec::new(),
            io_outputs: Vec::new(),
        }],
        routing: PodRoutingPolicy::default(),
        max_unsealed_idle_nudges: None,
    }
}

fn small_quota() -> Quota {
    Quota {
        max_provider_calls: 20,
        max_tool_calls: 40,
        max_tokens: 50_000,
        max_wall_secs: 300,
        max_depth: 3,
    }
}

fn edge(from: &str, to: &str, when: BriefStatus) -> RouteEdge {
    RouteEdge {
        from: vec![from.into()],
        to: vec![to.into()],
        when: Some(when),
        max_rounds: (when != BriefStatus::Ok).then_some(2),
        key_map: Default::default(),
    }
}
fn pipeline(steps: &[(&str, &str)]) -> Result<GraphDefinition> {
    let mut graph = GraphDefinition {
        name: "test".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 8,
        output_bindings: BTreeMap::new(),
        nodes: vec![],
        edges: vec![],
        images: vec![],
        layers: BTreeMap::new(),
    };
    for &(name, body) in steps {
        let worker = single_agent_worker("pod", &[], small_quota());
        graph.nodes.push(NodeDefinition {
            name: name.into(),
            alias: None,
            dependencies: vec![],
            inputs: Default::default(),
            contract: StepContract::default(),
            start_gate: None,
            workers: vec![worker],
            join_rule: JoinRule::All,
        });
        let mut image = AgentImage {
            name: "main".into(),
            version: "1".into(),
            summary: String::new(),
            index: None,
            tags: vec![],
            digest: String::new(),
            entry: EntrySpec::Script {
                command: vec!["python3".into(), "-c".into(), body.into()],
            },
            layers: vec![],
            inputs: vec![],
            outputs: vec![],
        };
        image.digest = image.content_digest()?;
        graph.images.push(BoundImage {
            node: name.into(),
            worker: "pod".into(),
            image,
        });
    }
    for pair in steps.windows(2) {
        graph
            .edges
            .push(edge(pair[0].0, pair[1].0, BriefStatus::Ok));
    }
    Ok(graph)
}
fn api(dir: &Path) -> Result<Arc<CoreApi>> {
    Ok(Arc::new(CoreApi::new(
        Arc::new(SqliteRepository::new(Arc::new(SqlitePool::open(
            dir.join("state.sqlite3"),
        )?))),
        Arc::new(FsArtifactStore::new(dir.join("artifacts"))?),
        Arc::new(GitNamespaceManager::new(dir.join("pods"))?),
    )))
}
#[test]
fn fixed_service_binding_is_immutable_before_first_status_sync() -> Result<()> {
    let tmp = tempdir()?;
    let api = api(tmp.path())?;
    let scheduler = SchedulerRunner::new("sched", "kubelet-local", api.clone());
    let run = api.create_run(
        &Actor::publisher("p"),
        pipeline(&[("a", "pass")])?,
        Default::default(),
        "frozen",
    )?;
    scheduler.reconcile_run(&run.meta.id, 16)?;
    let (snap, _) = scheduler.snapshot(&run.meta.id)?;
    let a = &snap.agents[0];
    assert!(a.spec.initial_input.is_some() && a.status.sync.is_none());
    let actor = Actor::scheduler("sched");
    for change in 0..4 {
        let mut changed = a.clone();
        match change {
            0 => changed.spec.initial_input = None,
            1 => changed.spec.relation = None,
            2 => changed.spec.keep_alive = !changed.spec.keep_alive,
            _ => changed.spec.service_endpoint = Some("http://127.0.0.1:8101".into()),
        }
        assert!(
            api.update_agent_spec(&actor, &a.meta.id, &changed.spec, a.meta.revision, "mutate")
                .is_err()
        );
        assert!(
            api.apply_schedule(&actor, &snap, &[SpecPatch::Agent(changed, "mutate")], 8)
                .is_err()
        );
        assert_eq!(api.get_agent(&a.meta.id)?.meta.revision, a.meta.revision);
    }
    Ok(())
}

#[test]
fn slot_reservation_is_global_even_before_status_sync() -> Result<()> {
    let tmp = tempdir()?;
    let api = api(tmp.path())?;
    let sched = SchedulerRunner::new("sched", "kubelet-local", api.clone()).with_limit(1);
    let mut ids = vec![];
    for name in ["a", "b"] {
        let run = api.create_run(
            &Actor::publisher("p"),
            pipeline(&[("a", "pass")])?,
            Default::default(),
            name,
        )?;
        sched.reconcile_run(&run.meta.id, 16)?;
        ids.push(run.meta.id);
    }
    let workers: Vec<_> = ids
        .iter()
        .map(|id| api.list_workers_by_run(id))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(workers.iter().filter(|w| w.spec.allocated).count(), 1);
    assert_eq!(workers[0].spec.run_id, ids[0]);
    assert!(workers[0].spec.allocated);
    assert_eq!(api.count_active_containers()?, 1);
    Ok(())
}
use agentgenome::cli::bootstrap::{BootstrapConfig, agentd_client, launch_system};
use std::{
    process::{Child, Command},
    time::{Duration, Instant},
};
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
async fn until(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "transition timed out"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
async fn service(dir: &Path) -> Result<Daemon> {
    let d = Daemon(
        Command::new(env!("CARGO_BIN_EXE_agentgenome"))
            .args(["agentd", "serve", "--data-dir"])
            .arg(dir)
            .env("HOME", dir)
            .spawn()?,
    );
    until(|| {
        agentd_client(dir, "kubelet-local")
            .ps(&Default::default())
            .is_ok()
    })
    .await;
    Ok(d)
}
fn config(dir: &Path) -> BootstrapConfig {
    BootstrapConfig {
        data_dir: dir.into(),
        bind_addr: ([127, 0, 0, 1], 0).into(),
        publisher_token: "test".into(),
        extra_runtimes: BTreeMap::new(),
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn live_revision_reconnect_and_release() -> Result<()> {
    let tmp = tempdir()?;
    let dir = tmp.path();
    let _service = service(dir).await?;
    let rt = agentd_client(dir, "kubelet-local");
    let sys = launch_system(config(dir)).await?;
    let executor = "import os,pathlib; pathlib.Path('value').write_text(os.environ['AG_INPUT_SEQ']+' '+os.environ['AG_SESSION_ID'])";
    let check = r#"import json,pathlib
seq,session=pathlib.Path('inputs/value').read_text().split()
print(json.dumps(dict(kind='Verdict',status=300 if seq=='1' else 200,summary=session)))"#;
    let mut graph = pipeline(&[("work", executor), ("check", check)])?;
    graph.edges.push(edge("check", "work", BriefStatus::Revise));
    let file = IoEntry {
        key: "value".into(),
        path: "value".into(),
        format: "markdown".into(),
        schema: None,
        required: true,
    };
    graph.nodes[0].workers[0].agents[0]
        .write_paths
        .push(file.path.clone());
    graph.nodes[0].workers[0].agents[0]
        .io_outputs
        .push(file.path.clone());
    graph.images[0].image.outputs.push(file);
    graph.images[0].image.digest = graph.images[0].image.content_digest()?;
    graph.nodes[1].start_gate = Some(HumanGateSpec {
        prompt: "Proceed?".into(),
    });
    let actor = Actor::publisher("test");
    let run = sys
        .api
        .create_run(&actor, graph, Default::default(), "revise")?;
    let aid = format!("{}:work:pod:main", run.meta.id);
    let gate = format!("{}:check", run.meta.id);
    until(|| {
        sys.api
            .get_agent(&aid)
            .is_ok_and(|a| a.status.phase == AgentPhase::Idle)
    })
    .await;
    let sync = rt.inspect(&aid)?.sync;
    assert_eq!(sync.input_seq, 1);
    assert!(sync.session_id.is_some());
    assert_eq!(
        serde_json::to_value(&sync)
            .unwrap()
            .as_object()
            .unwrap()
            .len(),
        5
    );
    sys.server.shutdown();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let sys = launch_system(config(dir)).await?;
    sys.controller.reconcile_run(&run.meta.id)?;
    sys.controller.reconcile_run(&run.meta.id)?;
    assert_eq!(rt.inspect(&aid)?.sync, sync);
    drop(_service);
    let _restarted = service(dir).await?;
    assert!(rt.inspect(&aid)?.needs_context);
    sys.controller.reconcile_run(&run.meta.id)?;
    assert!(!rt.inspect(&aid)?.needs_context);
    let mut exec = sys.api.get_agent(&aid)?;
    exec.spec.mount_branch = "revision".into();
    sys.api.update_agent_spec(
        &Actor::scheduler("test"),
        &aid,
        &exec.spec,
        exec.meta.revision,
        "bind_forked_branch",
    )?;
    until(|| {
        rt.inspect(&aid)
            .is_ok_and(|v| v.mount_branch.as_deref() == Some("revision"))
    })
    .await;
    let node = sys.api.get_node(&gate)?;
    sys.api
        .approve_node_gate(&actor, &gate, node.meta.revision)?;
    until(|| sys.api.get_node(&gate).is_ok_and(|n| n.status.epoch == 1)).await;
    let node = sys.api.get_node(&gate)?;
    assert_eq!(node.status.rounds.get(&1), Some(&1));
    assert_eq!(node.status.brief.unwrap().status, BriefStatus::Revise);
    until(|| {
        rt.inspect(&aid)
            .is_ok_and(|v| v.sync.state == ContainerState::Idle && v.sync.input_seq == 2)
    })
    .await;
    assert_eq!(rt.inspect(&aid)?.sync.session_id, sync.session_id);
    let w = sys.api.get_worker(&exec.spec.worker_id)?;
    let pod = Path::new(w.status.namespace_dir.as_ref().unwrap());
    assert!(std::fs::read_to_string(pod.join("shared/value"))?.starts_with("1 "));
    assert!(std::fs::read_to_string(pod.join("worktrees/revision/value"))?.starts_with("2 "));
    sys.api
        .approve_node_gate(&actor, &gate, node.meta.revision)?;
    until(|| {
        sys.api
            .get_run(&run.meta.id)
            .is_ok_and(|r| r.status.phase.is_terminal())
    })
    .await;
    assert_eq!(
        sys.api.get_run(&run.meta.id)?.status.phase,
        RunPhase::Succeeded
    );
    let last = sys.api.get_node(&gate)?.status.brief.unwrap();
    assert_eq!(last.kind, BriefKind::Verdict);
    assert_eq!(Some(last.summary), sync.session_id);
    until(|| rt.ps(&Default::default()).is_ok_and(|v| v.is_empty())).await;
    assert_eq!(sys.api.get_agent(&aid)?.spec.desired, DesiredState::Stopped);
    assert_eq!(
        sys.api.get_agent(&aid)?.status.sync.unwrap().state,
        ContainerState::Stopped
    );
    sys.server.shutdown();
    Ok(())
}

// A pure decision harness: apply returned spec patches in memory and supply observations explicitly.
fn fixture(names: &[&str]) -> Result<RunSnapshot> {
    let graph = pipeline(&names.iter().map(|n| (*n, "pass")).collect::<Vec<_>>())?;
    let run = Run {
        meta: ObjectMeta::new("r"),
        spec: RunSpec {
            invocation: None,
            policy: Default::default(),
            parent_run_id: None,
            waiting_agent_id: None,
            workload_kind: WorkloadKind::Run,
            scheduler_name: "default".into(),
            graph_name: "g".into(),
            graph_alias: None,
            description: String::new(),
            global_quota: graph.quota,
            max_parallel_pods: 3,
            output_bindings: BTreeMap::new(),
            inputs: BTreeMap::new(),
            desired: DesiredRunState::Running,
            images: graph.images,
            edges: graph.edges,
            layers: Default::default(),
        },
        status: RunStatus {
            phase: RunPhase::Running,
            remaining_quota: graph.quota,
            used_quota: Default::default(),
            outputs: Default::default(),
            event_seq: 0,
        },
    };
    let nodes = graph
        .nodes
        .into_iter()
        .map(|n| Node {
            meta: ObjectMeta::new(format!("r:{}", n.name)),
            spec: NodeSpec {
                run_id: "r".into(),
                name: n.name,
                alias: None,
                dependencies: vec![],
                inputs: n.inputs,
                contract: n.contract,
                start_gate: None,
                root_workers: n.workers,
                root_join: n.join_rule,
                desired: DesiredState::Running,
            },
            status: NodeStatus {
                brief_refs: Default::default(),
                epoch: 0,
                rounds: Default::default(),
                brief: None,
                phase: NodePhase::Pending,
                gate_approved: false,
                frozen_inputs: None,
                outputs: Default::default(),
                failure_reason: None,
            },
        })
        .collect();
    Ok(RunSnapshot {
        run,
        nodes,
        workers: vec![],
        agents: vec![],
        intents: vec![],
        children: vec![],
    })
}
fn drive(s: &mut RunSnapshot, c: &ClusterView) -> Result<Vec<SpecPatch>> {
    let mut changes = vec![];
    for _ in 0..30 {
        let patches = DefaultScheduler.reconcile(s, c)?;
        if patches.is_empty() {
            return Ok(changes);
        }
        changes.extend(patches.clone());
        for p in patches {
            match p {
                SpecPatch::Run(r, _) => s.run = r,
                SpecPatch::Node(n, _) => {
                    let i = s.nodes.iter().position(|x| x.meta.id == n.meta.id).unwrap();
                    s.nodes[i] = n;
                }
                SpecPatch::Spawn(w, a) => {
                    s.workers.push(w);
                    s.agents.extend(a);
                }
                SpecPatch::Worker(w, _) => {
                    let i = s
                        .workers
                        .iter()
                        .position(|x| x.meta.id == w.meta.id)
                        .unwrap();
                    s.workers[i] = w;
                }
                SpecPatch::Agent(a, _) | SpecPatch::StopContainer(a) => {
                    let i = s
                        .agents
                        .iter()
                        .position(|x| x.meta.id == a.meta.id)
                        .unwrap();
                    s.agents[i] = a;
                }
                SpecPatch::Resolve(i, _) => s.intents.retain(|x| x.intent_id != i),
                SpecPatch::Memory(_) => {}
            }
        }
    }
    panic!("non-convergent decisions")
}
fn respond(s: &mut RunSnapshot, name: &str, kind: BriefKind, status: BriefStatus) {
    let id = format!("r:{name}");
    let a = s
        .agents
        .iter_mut()
        .rev()
        .find(|a| a.spec.node_id == id && a.spec.desired == DesiredState::Running)
        .unwrap();
    let input = a.spec.pending_input.as_ref().unwrap();
    a.status.delivered_seq = input.seq;
    a.status.phase = AgentPhase::Idle;
    a.status.sync = Some(AgentSyncState {
        state: ContainerState::Idle,
        session_id: Some("memory".into()),
        input_seq: input.seq,
        state_since_ms: 1,
        last_exit: Some(ContainerExit {
            code: 0,
            state: ContainerState::Idle,
            reason: None,
            metrics: Default::default(),
            output: ActivationOutput {
                brief: ControlBrief {
                    kind,
                    status,
                    summary: "feedback".into(),
                    checkpoints: vec![],
                    action_hint: None,
                    refs: vec![],
                },
                artifacts: Default::default(),
            },
        }),
    });
}
#[test]
fn pure_verifier_critic_revision_limit_and_rollback() -> Result<()> {
    let c = ClusterView::default();
    let mut s = fixture(&["exec", "check", "critic", "publish"])?;
    for (src, kind) in [
        ("check", BriefStatus::Revise),
        ("critic", BriefStatus::Revise),
        ("critic", BriefStatus::Rollback),
    ] {
        s.run.spec.edges.push(edge(src, "exec", kind));
    }
    drive(&mut s, &c)?;
    respond(&mut s, "exec", BriefKind::Report, BriefStatus::Ok);
    drive(&mut s, &c)?;
    assert_eq!(s.agents.len(), 2);
    let mut limited = s.clone();
    limited.nodes[1].status.rounds.insert(3, 2);
    respond(
        &mut limited,
        "check",
        BriefKind::Verdict,
        BriefStatus::Revise,
    );
    drive(&mut limited, &c)?;
    assert_eq!(limited.run.status.phase, RunPhase::Failed);
    assert!(
        limited
            .agents
            .iter()
            .all(|a| a.spec.desired == DesiredState::Stopped)
    );
    respond(&mut s, "check", BriefKind::Verdict, BriefStatus::Revise);
    drive(&mut s, &c)?;
    let next = s.agents[0].spec.pending_input.as_ref().unwrap();
    assert_eq!((next.seq, next.brief.status), (2, BriefStatus::Revise));
    assert_eq!(
        s.agents[0]
            .status
            .sync
            .as_ref()
            .unwrap()
            .session_id
            .as_deref(),
        Some("memory")
    );
    respond(&mut s, "exec", BriefKind::Report, BriefStatus::Ok);
    drive(&mut s, &c)?;
    respond(&mut s, "check", BriefKind::Verdict, BriefStatus::Ok);
    drive(&mut s, &c)?;
    assert_eq!(s.agents[0].spec.desired, DesiredState::Running);
    assert_eq!(s.nodes[3].status.phase, NodePhase::Pending);
    let mut roll = s.clone();
    respond(
        &mut roll,
        "critic",
        BriefKind::Verdict,
        BriefStatus::Rollback,
    );
    drive(&mut roll, &c)?;
    assert_eq!(roll.nodes[0].status.epoch, 1);
    assert_eq!(roll.agents[0].spec.desired, DesiredState::Stopped);
    assert_eq!(roll.agents.last().unwrap().spec.node_id, "r:exec");
    respond(&mut s, "critic", BriefKind::Verdict, BriefStatus::Ok);
    let changes = drive(&mut s, &c)?;
    assert!(
        changes
            .iter()
            .any(|p| matches!(p,SpecPatch::StopContainer(a) if a.meta.id==s.agents[0].meta.id))
    );
    assert_eq!(s.nodes[3].status.phase, NodePhase::Running);
    Ok(())
}
#[test]
fn pure_fork_join_gate_mesh_and_quota() -> Result<()> {
    let mut s = fixture(&["source", "left", "right", "join"])?;
    let mut split = edge("source", "left", BriefStatus::Ok);
    split.to.push("right".into());
    let mut join = edge("left", "join", BriefStatus::Ok);
    join.from.push("right".into());
    s.run.spec.edges = vec![split, join];
    s.run.spec.policy.uses.push("hub".into());
    let mut c = ClusterView {
        active_containers: 1,
        max_concurrent_containers: 1,
        services: BTreeMap::from([("hub".into(), "http://127.0.0.1:9191".into())]),
        ..Default::default()
    };
    drive(&mut s, &c)?;
    assert!(!s.workers[0].spec.allocated);
    c.active_containers = 0;
    c.max_concurrent_containers = 8;
    drive(&mut s, &c)?;
    let rel = s.agents[0].spec.relation.as_ref().unwrap();
    assert_eq!(rel.allowed_targets, ["hub=http://127.0.0.1:9191"]);
    assert_eq!(rel.downstream, ["left", "right"]);
    let mut drift = s.clone();
    respond(&mut drift, "source", BriefKind::Report, BriefStatus::Ok);
    let mut moved = c.clone();
    moved
        .services
        .insert("hub".into(), "http://127.0.0.1:9292".into());
    drive(&mut drift, &moved)?;
    assert_eq!(drift.run.status.phase, RunPhase::Failed);
    respond(&mut s, "source", BriefKind::Report, BriefStatus::Ok);
    drive(&mut s, &c)?;
    respond(&mut s, "left", BriefKind::Verdict, BriefStatus::Ok);
    drive(&mut s, &c)?;
    assert_eq!(s.nodes[3].status.phase, NodePhase::Pending);
    respond(&mut s, "right", BriefKind::Verdict, BriefStatus::Blocked);
    drive(&mut s, &c)?;
    assert_eq!(s.nodes[3].status.phase, NodePhase::Pending);
    s.nodes[2].status.gate_approved = true;
    drive(&mut s, &c)?;
    assert_eq!(s.nodes[3].status.phase, NodePhase::Running);
    let a = s.agents.last_mut().unwrap();
    assert_eq!(
        a.spec.relation.as_ref().unwrap().upstream,
        ["left", "right"]
    );
    a.status.usage.tokens = Some(u64::MAX);
    s.run.spec.policy.soft_quota = true;
    let alarms = drive(&mut s, &c)?;
    assert!(
        alarms
            .iter()
            .any(|x| matches!(x, SpecPatch::Worker(_, "soft_quota_exceeded")))
    );
    assert_eq!(s.run.status.phase, RunPhase::Running);
    s.run.spec.policy.soft_quota = false;
    drive(&mut s, &c)?;
    assert_eq!(s.run.status.phase, RunPhase::Failed);
    Ok(())
}
struct Custom;
impl SchedulerPlugin for Custom {
    fn name(&self) -> &str {
        "custom"
    }
    fn reconcile(&self, s: &RunSnapshot, _: &ClusterView) -> Result<Vec<SpecPatch>> {
        let mut run = s.run.clone();
        if run.status.phase == RunPhase::Running {
            return Ok(vec![]);
        }
        run.status.phase = RunPhase::Running;
        Ok(vec![SpecPatch::Run(run, "custom")])
    }
}
#[test]
fn registered_plugin_routes_and_stale_batch_rolls_back() -> Result<()> {
    let tmp = tempdir()?;
    let api = api(tmp.path())?;
    let mut sched = SchedulerRunner::new("sched", "kubelet-local", api.clone());
    sched.register(Arc::new(Custom));
    let run = api.create_workload(
        &Actor::publisher("p"),
        pipeline(&[("custom", "pass")])?,
        BTreeMap::new(),
        DesiredRunState::Running,
        "plugin",
        WorkloadKind::Run,
        "custom".into(),
    )?;
    let (s, c) = sched.snapshot(&run.meta.id)?;
    let mut simulated = s.clone();
    simulated.run.status.phase = RunPhase::Running;
    let mut spawn = DefaultScheduler.reconcile(&simulated, &c)?;
    if let SpecPatch::Spawn(w, _) = &mut spawn[0] {
        w.status.phase = WorkerPhase::Succeeded;
    } else {
        panic!("expected spawn")
    }
    assert!(
        api.apply_schedule(&Actor::scheduler("sched"), &s, &spawn, 1)
            .is_err()
    );
    let mut forged = run.clone();
    forged.status.phase = RunPhase::Succeeded;
    assert!(
        api.apply_schedule(
            &Actor::scheduler("sched"),
            &s,
            &[SpecPatch::Run(forged, "forged")],
            1
        )
        .is_err()
    );
    let mut patches = Custom.reconcile(&s, &c)?;
    let mut stale = s.nodes[0].clone();
    stale.meta.revision += 1;
    patches.push(SpecPatch::Node(stale, "invalid"));
    assert!(
        api.apply_schedule(&Actor::scheduler("sched"), &s, &patches, 1)
            .is_err()
    );
    assert_eq!(api.get_run(&run.meta.id)?.status.phase, RunPhase::Pending);
    sched.reconcile_run(&run.meta.id, 2)?;
    assert_eq!(api.get_run(&run.meta.id)?.status.phase, RunPhase::Running);
    assert!(api.list_workers_by_run(&run.meta.id)?.is_empty());
    Ok(())
}

#[test]
fn volume_publish_requires_binding_and_write_permission() -> Result<()> {
    use agentgenome::core::protocol::ports::NamespaceManager;
    use std::{fs, os::unix::fs::symlink};
    let tmp = tempdir()?;
    let dir = tmp.path();
    let ro = dir.join("readonly");
    let rw = dir.join("out");
    fs::create_dir(&ro)?;
    fs::create_dir(&rw)?;
    fs::write(ro.join("data"), b"source")?;
    let bindings =
        serde_json::json!({"in":{"host_dir":ro,"mode":"ro"},"out":{"host_dir":rw,"mode":"rw"}});
    fs::write(dir.join("volumes.json"), bindings.to_string())?;
    let ns = GitNamespaceManager::new(dir.join("pods"))?;
    let (pod, _) = ns.init_pod("pod", &Default::default(), &Default::default())?;
    let names = vec!["in".to_string(), "out".to_string()];
    ns.mount_volumes(&pod, &names)?;
    let work = pod.join("shared/volumes");
    assert!(work.join("in/data").metadata()?.permissions().readonly());
    let paths = vec!["volumes/out/result".to_string()];
    fs::write(work.join("out/result"), b"fresh")?;
    assert!(
        ns.publish_volumes(&pod, "main", &names, &paths, &[])
            .is_err()
    );
    assert!(
        ns.publish_volumes(
            &pod,
            "main",
            &names,
            &["volumes/in/data".into()],
            &["*".into()]
        )
        .is_err()
    );
    assert!(!rw.join("result").exists());
    ns.publish_volumes(&pod, "main", &names, &paths, &paths)?;
    assert_eq!(fs::read(rw.join("result"))?, b"fresh");
    symlink(&ro, work.join("out/alias"))?;
    assert!(
        ns.publish_volumes(
            &pod,
            "main",
            &names,
            &["volumes/out/alias/data".into()],
            &["*".into()]
        )
        .is_err()
    );
    fs::write(
        dir.join("volumes.json"),
        bindings.to_string().replace("readonly", "out"),
    )?;
    assert!(
        ns.publish_volumes(&pod, "main", &names, &paths, &paths)
            .is_err()
    );
    assert_eq!(fs::read(ro.join("data"))?, b"source");
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn real_script_rejected_by_write_fence() -> Result<()> {
    let dir = tempdir()?;
    let _daemon = service(dir.path()).await?;
    let sys = launch_system(config(dir.path())).await?;
    let graph = pipeline(&[("bad", "open('outside.txt','w').write('bad')")])?;
    let run = sys
        .api
        .create_run(&Actor::publisher("p"), graph, BTreeMap::new(), "bad-write")?;
    until(|| {
        sys.api
            .get_run(&run.meta.id)
            .is_ok_and(|r| r.status.phase.is_terminal())
    })
    .await;
    assert_eq!(
        sys.api.get_run(&run.meta.id)?.status.phase,
        RunPhase::Failed
    );
    let w = sys.api.get_worker(&format!("{}:bad:pod", run.meta.id))?;
    assert!(
        !Path::new(w.status.namespace_dir.as_ref().unwrap())
            .join("shared/outside.txt")
            .exists()
    );
    assert!(
        sys.api
            .get_agent(&format!("{}:main", w.meta.id))?
            .status
            .last_error
            .unwrap()
            .contains("write_paths")
    );
    sys.server.shutdown();
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn concurrent_last_slot_rolls_back_entire_losing_batch() -> Result<()> {
    let tmp = tempdir()?;
    let api = api(tmp.path())?;
    let sched = SchedulerRunner::new("sched", "kubelet-local", api.clone()).with_limit(1);
    let mut batch = vec![];
    for key in ["first", "second"] {
        let run = api.create_run(
            &Actor::publisher("p"),
            pipeline(&[("a", "pass")])?,
            BTreeMap::new(),
            key,
        )?;
        sched.reconcile_run(&run.meta.id, 2)?;
        let (s, c) = sched.snapshot(&run.meta.id)?;
        let p = DefaultScheduler.reconcile(&s, &c)?;
        assert!(
            p.iter()
                .any(|x| matches!(x,SpecPatch::Worker(w,_) if w.spec.allocated))
        );
        batch.push((s, p));
    }
    let mut handles = vec![];
    let barrier = Arc::new(std::sync::Barrier::new(2));
    for (s, p) in batch {
        let api = api.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            b.wait();
            let res = api.apply_schedule(&Actor::scheduler("sched"), &s, &p, 1);
            let current = api.get_worker(&s.workers[0].meta.id).unwrap();
            let a = api.get_agent(&s.agents[0].meta.id).unwrap();
            assert_eq!(current.spec.allocated, res.is_ok());
            assert_eq!(a.spec.pending_input.is_some(), res.is_ok());
            res
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(results.iter().any(|r| {
        r.as_ref()
            .is_err_and(|e| e.code == agentgenome::ErrorCode::Busy)
    }));
    assert_eq!(api.count_active_containers()?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn legacy_contract_uses_a_real_oneshot_and_repairs_before_export() -> Result<()> {
    let dir = tempdir()?;
    let _daemon = service(dir.path()).await?;
    let sys = launch_system(config(dir.path())).await?;
    let actor = Actor::publisher("p");
    let mut graph = pipeline(&[(
        "build",
        "import os;open('result','w').write(os.environ['AG_INPUT_SEQ'])",
    )])?;
    let io = IoEntry {
        key: "result".into(),
        path: "result".into(),
        format: "markdown".into(),
        schema: None,
        required: true,
    };
    let n = &mut graph.nodes[0];
    n.workers[0].agents[0].io_outputs.push(io.path.clone());
    n.workers[0].agents[0].write_paths.push(io.path.clone());
    n.contract.required_outputs.insert(io.key.clone());
    n.contract.verifier = Some("spec/check.py".into());
    n.contract.verifier_ref = Some(sys.api.put_artifact(
        &actor,
        b"import sys\nif open('result').read()!='2': sys.exit('fix it')",
        "text/x-python",
    )?);
    graph.images[0].image.outputs.push(io);
    graph.images[0].image.digest = graph.images[0].image.content_digest()?;
    let run = sys
        .api
        .create_run(&actor, graph, BTreeMap::new(), "judge")?;
    for _ in 0..50 {
        if sys.api.get_run(&run.meta.id)?.status.phase.is_terminal() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let done = sys.api.get_run(&run.meta.id)?;
    let w = sys.api.get_worker(&format!("{}:build:pod", run.meta.id))?;
    if done.status.phase != RunPhase::Succeeded {
        for ev in sys.api.recent_run_events(&run.meta.id, 24)? {
            eprintln!("{} {} {}", ev.seq, ev.kind, ev.summary);
        }
    }
    assert_eq!(done.status.phase, RunPhase::Succeeded, "{w:?}");
    assert_eq!(w.status.conflict_seq, 1);
    assert_eq!(
        sys.api
            .get_artifact(&actor, &done.status.outputs["result"])?,
        b"2"
    );
    assert!(
        !Path::new(w.status.namespace_dir.as_ref().unwrap())
            .join("shared/.genome/spec/check.py")
            .exists()
    );
    sys.server.shutdown();
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn malformed_control_document_cannot_approve_a_node() -> Result<()> {
    let dir = tempdir()?;
    let _daemon = service(dir.path()).await?;
    let sys = launch_system(config(dir.path())).await?;
    for len in [201, 65536] {
        let graph = pipeline(&[(
            "review",
            &format!(
                "import json;print(json.dumps(dict(summary='a'*{len},kind='Verdict',status=200)))"
            ),
        )])?;
        let run = sys.api.create_run(
            &Actor::publisher("p"),
            graph,
            BTreeMap::new(),
            &format!("malformed-{len}"),
        )?;
        until(|| {
            sys.api
                .get_run(&run.meta.id)
                .is_ok_and(|r| r.status.phase.is_terminal())
        })
        .await;
        assert_eq!(
            sys.api.get_run(&run.meta.id)?.status.phase,
            RunPhase::Failed
        );
    }
    sys.server.shutdown();
    Ok(())
}

#[test]
fn pure_expand_join_and_child_run_wakeup_are_once_only() -> Result<()> {
    use agentgenome::core::protocol::primitives::{IntentRecord, PrimitiveIntent};
    let mut s = fixture(&["parent"])?;
    let c = ClusterView::default();
    drive(&mut s, &c)?;
    s.workers[0].status.phase = WorkerPhase::Running;
    respond(&mut s, "parent", BriefKind::Report, BriefStatus::Ok);
    let caller = s.agents[0].meta.id.clone();
    let root = s.workers[0].meta.id.clone();
    let child = single_agent_worker(
        "part",
        &[],
        Quota {
            max_depth: 1,
            max_provider_calls: 2,
            max_tool_calls: 4,
            max_wall_secs: 10,
            max_tokens: 100,
        },
    );
    s.intents.push(IntentRecord {
        intent_id: "expand".into(),
        run_id: "r".into(),
        node_id: "r:parent".into(),
        worker_id: root.clone(),
        intent: PrimitiveIntent::Expand {
            worker_id: root,
            from_agent_id: caller.clone(),
            children: vec![child],
            join_rule: JoinRule::All,
        },
        applied: false,
        rejected_reason: None,
        created_at: s.run.meta.created_at.clone(),
    });
    drive(&mut s, &c)?;
    assert!(s.workers[0].spec.awaiting_children && s.workers[1].spec.allocated);
    s.workers[1].status.phase = WorkerPhase::Succeeded;
    drive(&mut s, &c)?;
    assert!(!s.workers[0].spec.awaiting_children);
    assert_eq!(s.agents[0].spec.pending_input.as_ref().unwrap().seq, 2);
    let mut sub = s.run.clone();
    sub.meta.id = "child_run".to_string();
    sub.spec.parent_run_id = Some("r".into());
    sub.spec.waiting_agent_id = Some(caller);
    s.children.push(sub);
    s.agents[0].status.delivered_seq = 2;
    s.agents[0].status.sync.as_mut().unwrap().input_seq = 2;
    drive(&mut s, &c)?;
    assert_eq!(s.run.status.phase, RunPhase::Running);
    s.children[0].status.phase = RunPhase::Succeeded;
    drive(&mut s, &c)?;
    let next = s.agents[0].spec.pending_input.as_ref().unwrap();
    assert_eq!(next.seq, 3);
    assert_eq!(next.brief.status, BriefStatus::Ok);
    assert!(DefaultScheduler.reconcile(&s, &c)?.is_empty());
    Ok(())
}
#[test]
fn fixed_service_draft_cannot_hide_a_live_provider() -> Result<()> {
    use agentgenome::core::protocol::ports::StateRepository;
    let dir = tempdir()?;
    let repo = SqliteRepository::new(Arc::new(SqlitePool::open(
        dir.path().join("state.sqlite3"),
    )?));
    let mut live = fixture(&["hub"])?.run;
    live.spec.workload_kind = WorkloadKind::Daemon;
    live.spec.policy.endpoint = Some("http://127.0.0.1:8101".into());
    repo.create_run(&live, &[])?;
    let mut draft = live.clone();
    draft.meta = ObjectMeta::new("draft");
    draft.status.phase = RunPhase::Pending;
    draft.spec.desired = DesiredRunState::Draft;
    repo.create_run(&draft, &[])?;
    draft.spec.desired = DesiredRunState::Running;
    assert!(repo.update_run(&draft, draft.meta.revision).is_err());
    draft.spec.desired = DesiredRunState::Cancelled;
    let cancelled = repo.update_run(&draft, draft.meta.revision);
    live.spec.desired = DesiredRunState::Draft;
    let hidden = repo.update_run(&live, live.meta.revision);
    assert!(
        cancelled.is_ok() && hidden.is_err(),
        "cancel {cancelled:?}, hide {hidden:?}"
    );
    Ok(())
}

#[test]
fn fixed_service_checks_listener_before_restarting_siblings() -> Result<()> {
    let mut s = fixture(&["hub"])?;
    s.run.spec.workload_kind = WorkloadKind::Daemon;
    s.run.spec.policy.endpoint = Some("http://127.0.0.1:8101".into());
    let mut c = ClusterView::default();
    drive(&mut s, &c)?;
    respond(&mut s, "hub", BriefKind::Report, BriefStatus::Ok);
    let mut sibling = s.agents[0].clone();
    sibling.meta = ObjectMeta::new("sibling");
    sibling.spec.name = "sibling".into();
    sibling.spec.service_endpoint = None;
    s.agents.insert(0, sibling);
    c.now_ms = 1500;
    s.agents[1].status.sync.as_mut().unwrap().state = ContainerState::Created;
    assert!(DefaultScheduler.reconcile(&s, &c)?.is_empty());
    let mut failed = s.clone();
    failed.workers[0].status.phase = WorkerPhase::Failed;
    failed.workers[0].status.failure_reason = Some("sibling failed".into());
    for pending in [failed.agents[1].status.sync.clone(), None] {
        failed.agents[1].status.sync = pending;
        let patches = DefaultScheduler.reconcile(&failed, &c)?;
        assert!(
            patches
                .iter()
                .any(|p| matches!(p,SpecPatch::Run(r,_) if r.status.phase==RunPhase::Failed))
        );
        assert!(
            patches.iter().any(
                |p| matches!(p,SpecPatch::StopContainer(a) if a.spec.service_endpoint.is_some())
            )
        );
    }
    let receipt = s.agents[1].status.sync.as_mut().unwrap();
    receipt.state = ContainerState::Failed;
    let exit = receipt.last_exit.as_mut().unwrap();
    exit.code = SERVICE_BIND_FAILURE;
    exit.reason = Some("wrong listener".into());
    let patches = DefaultScheduler.reconcile(&s, &c)?;
    assert!(
        patches
            .iter()
            .any(|p| matches!(p,SpecPatch::Run(r,_) if r.status.phase==RunPhase::Failed))
    );
    Ok(())
}

#[test]
fn daemon_backoff_and_stale_heartbeat_are_checked_against_snapshot_time() -> Result<()> {
    let mut s = fixture(&["hub"])?;
    s.run.spec.workload_kind = WorkloadKind::Daemon;
    let mut c = ClusterView::default();
    drive(&mut s, &c)?;
    respond(&mut s, "hub", BriefKind::Report, BriefStatus::Ok);
    c.now_ms = 900;
    assert!(DefaultScheduler.reconcile(&s, &c)?.is_empty());
    c.now_ms = 1100;
    let p = drive(&mut s, &c)?;
    assert!(p.iter().any(|x| matches!(x, SpecPatch::StopContainer(_))));
    assert_eq!(s.nodes[0].status.epoch, 1);
    assert_eq!(s.run.status.phase, RunPhase::Running);
    respond(&mut s, "hub", BriefKind::Report, BriefStatus::Ok);
    let a = s.agents.last_mut().unwrap();
    a.status.sync.as_mut().unwrap().state = ContainerState::Running;
    c.now_ms = 16001;
    drive(&mut s, &c)?;
    assert_eq!(s.run.status.phase, RunPhase::Failed);
    Ok(())
}
#[test]
fn nested_return_keeps_ancestors_until_the_last_verdict() -> Result<()> {
    let c = ClusterView::default();
    let mut s = fixture(&["a", "b", "c"])?;
    s.run.spec.edges.push(edge("b", "a", BriefStatus::Revise));
    s.run.spec.edges.push(edge("c", "b", BriefStatus::Revise));
    drive(&mut s, &c)?;
    respond(&mut s, "a", BriefKind::Report, BriefStatus::Ok);
    drive(&mut s, &c)?;
    respond(&mut s, "b", BriefKind::Verdict, BriefStatus::Ok);
    drive(&mut s, &c)?;
    assert_eq!(s.agents[0].spec.desired, DesiredState::Running);
    respond(&mut s, "c", BriefKind::Verdict, BriefStatus::Revise);
    drive(&mut s, &c)?;
    respond(&mut s, "b", BriefKind::Verdict, BriefStatus::Revise);
    drive(&mut s, &c)?;
    assert_eq!(s.agents[0].spec.pending_input.as_ref().unwrap().seq, 2);
    assert_eq!(s.run.status.phase, RunPhase::Running);
    Ok(())
}
#[test]
fn rollback_invalidates_implicit_dependencies_and_unacknowledged_slots_expire() -> Result<()> {
    let mut c = ClusterView::default();
    let mut s = fixture(&["a", "b", "c"])?;
    s.run.spec.edges = vec![edge("c", "a", BriefStatus::Rollback)];
    s.nodes[1].spec.dependencies.push("r:a".into());
    s.nodes[2].spec.dependencies.push("r:b".into());
    drive(&mut s, &c)?;
    let mut orphan = s.clone();
    for name in ["a", "b"] {
        respond(&mut s, name, BriefKind::Report, BriefStatus::Ok);
        drive(&mut s, &c)?;
    }
    respond(&mut s, "c", BriefKind::Verdict, BriefStatus::Rollback);
    drive(&mut s, &c)?;
    assert_eq!(s.nodes[1].status.epoch, 1);
    assert_eq!(s.nodes[1].status.phase, NodePhase::Pending);
    c.now_ms = chrono::Utc::now().timestamp_millis() + 16_000;
    drive(&mut orphan, &c)?;
    assert_eq!(orphan.agents[0].spec.desired, DesiredState::Stopped);
    Ok(())
}
#[test]
fn daemon_restarts_if_second_root_exits() -> Result<()> {
    let mut s = fixture(&["svc"])?;
    s.run.spec.workload_kind = WorkloadKind::Daemon;
    s.nodes[0]
        .spec
        .root_workers
        .push(single_agent_worker("second", &[], small_quota()));
    let mut c = ClusterView::default();
    drive(&mut s, &c)?;
    assert_eq!(s.agents.len(), 2);
    respond(&mut s, "svc", BriefKind::Report, BriefStatus::Ok);
    c.now_ms = 2000;
    drive(&mut s, &c)?;
    assert_eq!(s.nodes[0].status.epoch, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn optional_and_stdout_outputs_survive_oneshot_and_do_not_block_other_pods() -> Result<()> {
    let dir = tempdir()?;
    let _daemon = service(dir.path()).await?;
    let sys = launch_system(config(dir.path())).await?;
    let actor = Actor::publisher("test");
    let mut graph = pipeline(&[("output", "print('result')")])?;
    let output = &mut graph.nodes[0];
    output.contract.verifier = Some("spec/check.py".into());
    output.contract.verifier_ref = Some(sys.api.put_artifact(
        &actor,
        b"import time;time.sleep(2)",
        "text/x-python",
    )?);
    for (key, path, required) in [("stream", "$stdout", true), ("absent", "optional", false)] {
        graph.images[0].image.outputs.push(IoEntry {
            key: key.into(),
            path: path.into(),
            format: "markdown".into(),
            schema: None,
            required,
        });
        output.workers[0].agents[0].io_outputs.push(path.into());
    }
    output.workers[0].agents[0]
        .write_paths
        .push("optional".into());
    graph.images[0].image.digest = graph.images[0].image.content_digest()?;
    let run = sys
        .api
        .create_run(&actor, graph, BTreeMap::new(), "stream")?;
    let wid = format!("{}:output:pod", run.meta.id);
    until(|| {
        sys.api
            .get_worker(&wid)
            .is_ok_and(|w| w.status.checking_heads.is_some())
    })
    .await;
    let quick = sys.api.create_run(
        &actor,
        pipeline(&[("quick", "pass")])?,
        BTreeMap::new(),
        "quick",
    )?;
    until(|| {
        sys.api
            .get_run(&quick.meta.id)
            .is_ok_and(|r| r.status.phase == RunPhase::Succeeded)
    })
    .await;
    assert!(sys.api.get_worker(&wid)?.status.checking_heads.is_some());
    until(|| {
        sys.api
            .get_run(&run.meta.id)
            .is_ok_and(|r| r.status.phase.is_terminal())
    })
    .await;
    let done = sys.api.get_run(&run.meta.id)?;
    assert_eq!(done.status.phase, RunPhase::Succeeded);
    assert_eq!(
        sys.api
            .get_artifact(&actor, &done.status.outputs["stream"])?,
        b"result\n"
    );
    assert!(!done.status.outputs.contains_key("absent"));
    sys.server.shutdown();
    Ok(())
}

#[test]
fn created_without_heartbeat_releases_slot_and_rollback_keeps_revision_ancestor() -> Result<()> {
    let dir = tempdir()?;
    let api = api(dir.path())?;
    let run = api.create_run(
        &Actor::publisher("p"),
        pipeline(&[("node", "pass")])?,
        Default::default(),
        "orphan",
    )?;
    let host = SchedulerRunner::new("sched", "kubelet-local", api.clone());
    host.reconcile_run(&run.meta.id, 8)?;
    let a = api.get_agent(&format!("{}:node:pod:main", run.meta.id))?;
    api.sync_agent_state(
        &Actor::controller("kubelet-local"),
        &a.meta.id,
        &AgentSyncState {
            state: ContainerState::Created,
            input_seq: 1,
            last_exit: None,
            state_since_ms: 1,
            session_id: None,
        },
        a.meta.revision,
    )?;
    assert_eq!(api.count_active_containers()?, 1);
    host.reconcile_run(&run.meta.id, 8)?;
    assert_eq!(api.count_active_containers()?, 0);
    let c = ClusterView::default();
    let mut s = fixture(&["a", "b", "c"])?;
    s.run.spec.edges.push(edge("b", "a", BriefStatus::Revise));
    s.run.spec.edges.push(edge("c", "b", BriefStatus::Rollback));
    drive(&mut s, &c)?;
    for name in ["a", "b"] {
        respond(&mut s, name, BriefKind::Report, BriefStatus::Ok);
        drive(&mut s, &c)?;
    }
    respond(&mut s, "c", BriefKind::Verdict, BriefStatus::Rollback);
    drive(&mut s, &c)?;
    respond(&mut s, "b", BriefKind::Verdict, BriefStatus::Revise);
    drive(&mut s, &c)?;
    assert_eq!(s.agents[0].spec.pending_input.as_ref().unwrap().seq, 2);
    Ok(())
}

#[test]
fn merge_replay_recovers_previous_head_without_repeating_commit() -> Result<()> {
    use agentgenome::core::protocol::ports::{MergeOutcome, NamespaceManager};
    let dir = tempdir()?;
    let ns = GitNamespaceManager::new(dir.path())?;
    let (pod, base) = ns.init_pod("work", &Default::default(), &Default::default())?;
    std::fs::write(pod.join("shared/output"), "data")?;
    let apply = || {
        ns.merge_branch(
            &pod,
            "main",
            "main",
            &base,
            "publish\n\nAgentGenome-Request: unique-1",
        )
    };
    let MergeOutcome::Merged {
        new_head_rev: head, ..
    } = apply()?
    else {
        panic!("unexpected conflict")
    };
    let MergeOutcome::Merged {
        prev_head_rev,
        new_head_rev,
    } = apply()?
    else {
        panic!("lost receipt")
    };
    assert_ne!(base, head);
    assert_eq!(prev_head_rev, base);
    assert_eq!(new_head_rev, head);
    assert!(
        ns.merge_branch(
            &pod,
            "main",
            "main",
            &base,
            "publish\n\nAgentGenome-Request: other"
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn oversized_codex_message_is_not_an_ordinary_success() {
    use agentgenome::adapter::{CliDriver, CliVendor, VendorDriver, fold_events};
    let driver = CliDriver {
        vendor: CliVendor::Codex,
        executable: "codex".into(),
        model: None,
    };
    let text =
        serde_json::json!({"kind":"Verdict","status":300,"summary":"a".repeat(65536)}).to_string();
    let mut events = driver.parse_event_lines(
        &serde_json::json!({"type":"item.completed","item":{"type":"agent_message","text":text}})
            .to_string(),
    );
    events.extend(driver.parse_event_lines(r#"{"type":"turn.completed"}"#));
    let (obs, _) = fold_events(&events, false, false, None, None, None);
    assert_eq!(obs.phase, AgentPhase::Failed);
    assert!(obs.error.unwrap().contains("oversized"));
}

#[test]
fn resume_topic_merge_after_dirty_main_checkpoint() -> Result<()> {
    use agentgenome::core::protocol::ports::{MergeOutcome, NamespaceManager};
    let dir = tempdir()?;
    let ns = GitNamespaceManager::new(dir.path())?;
    let (pod, base) = ns.init_pod("test", &Default::default(), &Default::default())?;
    let (topic, _) = ns.ensure_branch(&pod, "topic", &base)?;
    std::fs::write(topic.join("topic-file"), b"topic")?;
    let main = pod.join("shared");
    std::fs::write(main.join("main-file"), b"main")?;
    // Reproduce the durable state after target sync, just before merge.
    let marker = "AgentGenome-Request: topic-op";
    std::fs::write(
        pod.join("merge.json"),
        serde_json::json!([marker, base]).to_string(),
    )?;
    let run = |args: &[&str]| {
        Command::new("git")
            .current_dir(&main)
            .args(["-c", "user.name=Test", "-c", "user.email=test@local"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(run(&["add", "main-file"]));
    assert!(run(&[
        "commit",
        "-m",
        "sync\n\nSync-AgentGenome-Request: topic-op"
    ]));
    let msg = format!("commit\n\n{marker}");
    let MergeOutcome::Merged {
        prev_head_rev,
        new_head_rev,
    } = ns.merge_branch(&pod, "topic", "main", &base, &msg)?
    else {
        panic!("unexpected conflict")
    };
    assert_eq!(prev_head_rev, base);
    assert_eq!(std::fs::read(main.join("topic-file"))?, b"topic");
    let MergeOutcome::Merged {
        new_head_rev: again,
        ..
    } = ns.merge_branch(&pod, "topic", "main", &base, &msg)?
    else {
        panic!("unexpected duplicate")
    };
    assert_eq!(new_head_rev, again);
    Ok(())
}
