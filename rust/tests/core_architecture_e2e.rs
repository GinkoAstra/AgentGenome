//! End-to-end verification of the AgentGenome Hexagonal Core Architecture:
//! 1. Breadth `Node` DAG + Depth `Worker` Tree & Sibling `depends_on` DAG (烧水同时洗菜->切菜->汇合)
//! 2. Pod Namespace Git Worktrees + Group Primitives (`fork`, `diff`, `@` 3-tier Mail, `merge` + conflict)
//! 3. Self-recursive `expand` + `join` with strict quota conservation (`子不超父`)
//! 4. Competitive `JoinRule::Any(1)` sibling preemption
//! 5. Unified `Adapter` `AgentEvent` IR fold & honest capability boundaries
//! 6. Full `cli::bootstrap` HTTP Server + `CoreClient` + `TraceService` + `TeacherDaemon`

use agentgenome::adapter::{
    AgentEvent, CliDriver, CliVendor, PiDriver, SharedAgentRuntime, VendorDriver, fold_events,
};
use agentgenome::cli::bootstrap::{BootstrapConfig, launch_system};
use agentgenome::core::api::CoreApi;
use agentgenome::core::client::CoreClient;
use agentgenome::core::controller::{GitNamespaceManager, PodController};
use agentgenome::core::protocol::cri::{
    AgentRuntime, CheckpointMeta, ContainerHandle, ContainerObservation, ContainerStartSpec,
    DeliveryReceipt, LogPage, RuntimeCapabilities, StopReceipt, TurnInput,
};
use agentgenome::core::protocol::entities::{
    AgentPhase, AgentTemplate, DesiredState, InputSource, JoinRule, NodePhase, PodRoutingPolicy,
    RunPhase, StepContract, WorkerPhase, WorkerTemplate,
};
use agentgenome::core::protocol::graph::{GraphDefinition, NodeDefinition};
use agentgenome::core::protocol::model::{Actor, PermissionSet, Quota, Usage};
use agentgenome::core::protocol::primitives::{MentionTarget, SignalImpact};
use agentgenome::core::scheduler::Scheduler;
use agentgenome::core::tools::{AgentToolCall, AgentToolGateway, AgentToolOutput};
use agentgenome::database::{FsArtifactStore, SqlitePool, SqliteRepository};
use agentgenome::{Error, ErrorCode, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

#[derive(Default)]
struct MockRuntimeState {
    started: BTreeMap<String, ContainerStartSpec>,
    delivered: BTreeMap<String, u64>,
    stopped: BTreeSet<String>,
    busy_agents: BTreeSet<String>,
}

/// Deterministic in-memory CRI (`AgentRuntime`) so Kubelet + Scheduler tests run in milliseconds.
#[derive(Default)]
struct MockRuntime {
    inner: Mutex<MockRuntimeState>,
}

impl AgentRuntime for MockRuntime {
    fn name(&self) -> &str {
        "mock"
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            resumable_session: true,
            checkpoint: true,
            exact_provider_usage: true,
            native_tools: Vec::new(),
        }
    }

    fn start(&self, spec: &ContainerStartSpec) -> Result<ContainerHandle> {
        self.inner
            .lock()
            .unwrap()
            .started
            .insert(spec.agent_id.clone(), spec.clone());
        Ok(ContainerHandle {
            agent_id: spec.agent_id.clone(),
            backend_ref: "mock".into(),
            worktree_path: spec.worktree_path.clone(),
            session_ref: Some(format!("sess:{}", spec.agent_id)),
            pid: None,
        })
    }

    fn deliver(&self, handle: &ContainerHandle, input: &TurnInput) -> Result<DeliveryReceipt> {
        let mut st = self.inner.lock().unwrap();
        if st.busy_agents.contains(&handle.agent_id) {
            return Err(Error::new(ErrorCode::Busy, "turn still running"));
        }
        st.delivered
            .insert(handle.agent_id.clone(), input.delivery_seq);
        Ok(DeliveryReceipt {
            delivery_seq: input.delivery_seq,
            accepted: true,
            duplicate: false,
        })
    }

    fn observe(&self, handle: &ContainerHandle) -> Result<ContainerObservation> {
        let st = self.inner.lock().unwrap();
        let phase = if st.stopped.contains(&handle.agent_id) {
            AgentPhase::Stopped
        } else if st.delivered.contains_key(&handle.agent_id) {
            AgentPhase::Idle
        } else {
            AgentPhase::Waiting
        };
        Ok(ContainerObservation {
            phase,
            session_ref: handle.session_ref.clone(),
            pid: None,
            usage: Usage {
                provider_calls: Some(1),
                tool_calls: Some(1),
                tokens: Some(100),
            },
            summary: Some("mock turn idle".into()),
            produced_artifacts: Vec::new(),
            error: None,
        })
    }

    fn stop(&self, handle: &ContainerHandle, request_id: &str) -> Result<StopReceipt> {
        self.inner
            .lock()
            .unwrap()
            .stopped
            .insert(handle.agent_id.clone());
        Ok(StopReceipt {
            request_id: request_id.to_string(),
            accepted: true,
            already_stopped: false,
        })
    }

    fn checkpoint(&self, _handle: &ContainerHandle) -> Result<CheckpointMeta> {
        Err(Error::new(ErrorCode::CapabilityUnsupported, "unused"))
    }

    fn restore(&self, _spec: &ContainerStartSpec, _cp: &CheckpointMeta) -> Result<ContainerHandle> {
        Err(Error::new(ErrorCode::CapabilityUnsupported, "unused"))
    }

    fn read_log(&self, _agent_id: &str, offset: u64, _limit: usize) -> Result<LogPage> {
        Ok(LogPage {
            entries: Vec::new(),
            offset,
            next_offset: offset,
            has_more: false,
        })
    }
}

struct TestHarness {
    _dir: TempDir,
    api: Arc<CoreApi>,
    tools: AgentToolGateway,
    scheduler: Scheduler,
    controller: PodController,
}

impl TestHarness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let pool = Arc::new(SqlitePool::open(dir.path().join("state.sqlite3")).unwrap());
        let repo = Arc::new(SqliteRepository::new(pool));
        let artifacts = Arc::new(FsArtifactStore::new(dir.path().join("artifacts")).unwrap());
        let namespaces = Arc::new(GitNamespaceManager::new(dir.path().join("pods")).unwrap());
        let api = Arc::new(CoreApi::new(repo, artifacts, namespaces));
        let tools = AgentToolGateway::new(Arc::clone(&api));
        let mut runtimes: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
        runtimes.insert("mock".into(), Arc::new(MockRuntime::default()));
        let scheduler = Scheduler::new("sched-test", "kubelet-test", Arc::clone(&api));
        let controller = PodController::new("kubelet-test", Arc::clone(&api), runtimes, None);
        Self {
            _dir: dir,
            api,
            tools,
            scheduler,
            controller,
        }
    }

    fn settle(&self, run_id: &str) {
        for _ in 0..8 {
            let s = self.scheduler.reconcile_run(run_id, 16).unwrap();
            let c = self.controller.reconcile_run(run_id).unwrap();
            if s == 0 && c == 0 {
                break;
            }
        }
    }

    fn seal_worker(
        &self,
        run_id: &str,
        worker_id: &str,
        agent_name: &str,
        out_key: &str,
        payload: &[u8],
    ) {
        let aid = format!("{worker_id}:{agent_name}");
        let actor = Actor::agent(run_id, worker_id, &aid);
        let art = self
            .api
            .put_artifact(&actor, payload, "text/plain")
            .unwrap();
        let worker = self.api.get_worker(worker_id).unwrap();
        let agent = self.api.get_agent(&aid).unwrap();
        self.tools
            .execute(
                &actor,
                AgentToolCall::Merge {
                    source_branch: agent.spec.mount_branch,
                    target_branch: Some("main".into()),
                    expected_main_rev: worker.status.main_head_rev,
                    summary: format!("completed {worker_id}"),
                    outputs: BTreeMap::from([(out_key.to_string(), art)]),
                    seal_pod: true,
                },
            )
            .unwrap();
    }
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
            backend_ref: "mock".into(),
            agent_ref: "agent:default".into(),
            model: None,
            instructions: "do work".into(),
            mount_branch: "main".into(),
            host_tools: Vec::new(),
            granted_tools: vec!["*".into()],
            write_paths: vec!["*".into()],
            io_inputs: Vec::new(),
            io_outputs: Vec::new(),
        }],
        routing: PodRoutingPolicy::default(),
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

#[test]
fn boil_water_while_washing_and_cutting_vegetables_converges() {
    let h = TestHarness::new();
    let pub_actor = Actor::publisher("user");
    let raw_tea = h
        .api
        .put_artifact(&pub_actor, b"oolong", "text/plain")
        .unwrap();

    let graph = GraphDefinition {
        name: "breakfast-sop".into(),
        alias: None,
        description: "cook breakfast".into(),
        quota: Quota::default(),
        max_parallel_pods: 4,
        output_bindings: BTreeMap::from([
            (
                "prep_snapshot".into(),
                agentgenome::core::protocol::entities::OutputBinding {
                    from_node: "prep".into(),
                    key: "prep_bundle".into(),
                },
            ),
            (
                "meal".into(),
                agentgenome::core::protocol::entities::OutputBinding {
                    from_node: "cook".into(),
                    key: "meal".into(),
                },
            ),
        ]),
        nodes: vec![
            NodeDefinition {
                name: "prep".into(),
                alias: None,
                dependencies: Vec::new(),
                inputs: BTreeMap::from([("tea".into(), InputSource::RunInput("tea".into()))]),
                contract: StepContract {
                    required_outputs: BTreeSet::from(["prep_bundle".into()]),
                    description: "Boil water in parallel with washing -> cutting vegetables".into(),
                    verifier: None,
                },
                start_gate: None,
                workers: vec![
                    single_agent_worker("boil_water", &[], small_quota()),
                    single_agent_worker("wash_veg", &[], small_quota()),
                    single_agent_worker("cut_veg", &["wash_veg"], small_quota()),
                    single_agent_worker("combine_prep", &["boil_water", "cut_veg"], small_quota()),
                ],
                join_rule: JoinRule::All,
            },
            NodeDefinition {
                name: "cook".into(),
                alias: None,
                dependencies: vec!["prep".into()],
                inputs: BTreeMap::from([(
                    "bundle".into(),
                    InputSource::NodeOutput {
                        node_id: "prep".into(),
                        key: "prep_bundle".into(),
                    },
                )]),
                contract: StepContract {
                    required_outputs: BTreeSet::from(["meal".into()]),
                    description: "Cook final breakfast".into(),
                    verifier: None,
                },
                start_gate: None,
                workers: vec![single_agent_worker("chef", &[], small_quota())],
                join_rule: JoinRule::All,
            },
        ],
    };

    let run = h
        .api
        .create_run(
            &pub_actor,
            graph,
            BTreeMap::from([("tea".into(), raw_tea)]),
            "req-1",
        )
        .unwrap();
    let rid = &run.meta.id;
    let prep_nid = format!("{rid}:prep");
    let cook_nid = format!("{rid}:cook");

    // Pass 1: `boil_water` and `wash_veg` run in parallel; `cut_veg` & `combine_prep` wait!
    h.settle(rid);
    assert_eq!(
        h.api
            .get_worker(&format!("{prep_nid}:boil_water"))
            .unwrap()
            .status
            .phase,
        WorkerPhase::Running
    );
    assert_eq!(
        h.api
            .get_worker(&format!("{prep_nid}:wash_veg"))
            .unwrap()
            .status
            .phase,
        WorkerPhase::Running
    );
    assert_eq!(
        h.api
            .get_worker(&format!("{prep_nid}:cut_veg"))
            .unwrap()
            .status
            .phase,
        WorkerPhase::Pending
    );
    assert_eq!(
        h.api.get_node(&cook_nid).unwrap().status.phase,
        NodePhase::Pending
    );

    // Finish `wash_veg` while `boil_water` is still boiling -> `cut_veg` starts immediately!
    h.seal_worker(
        rid,
        &format!("{prep_nid}:wash_veg"),
        "main",
        "washed",
        b"clean-greens",
    );
    h.settle(rid);
    assert_eq!(
        h.api
            .get_worker(&format!("{prep_nid}:cut_veg"))
            .unwrap()
            .status
            .phase,
        WorkerPhase::Running
    );
    assert_eq!(
        h.api
            .get_worker(&format!("{prep_nid}:combine_prep"))
            .unwrap()
            .status
            .phase,
        WorkerPhase::Pending
    );

    // Finish `cut_veg` AND `boil_water` -> `combine_prep` unlocks automatically!
    h.seal_worker(
        rid,
        &format!("{prep_nid}:cut_veg"),
        "main",
        "sliced",
        b"sliced-greens",
    );
    h.seal_worker(
        rid,
        &format!("{prep_nid}:boil_water"),
        "main",
        "hot_water",
        b"100C",
    );
    h.settle(rid);
    let combine = h
        .api
        .get_worker(&format!("{prep_nid}:combine_prep"))
        .unwrap();
    assert_eq!(combine.status.phase, WorkerPhase::Running);
    assert!(combine.spec.inputs.contains_key("sliced"));
    assert!(combine.spec.inputs.contains_key("hot_water"));

    // Finish `combine_prep` -> `Node prep` succeeds and promotes `Node cook`!
    h.seal_worker(
        rid,
        &format!("{prep_nid}:combine_prep"),
        "main",
        "prep_bundle",
        b"ready",
    );
    h.settle(rid);
    assert_eq!(
        h.api.get_node(&prep_nid).unwrap().status.phase,
        NodePhase::Succeeded
    );
    assert_eq!(
        h.api.get_node(&cook_nid).unwrap().status.phase,
        NodePhase::Running
    );

    // Finish `cook` -> entire `Run` succeeds!
    h.seal_worker(
        rid,
        &format!("{cook_nid}:chef"),
        "main",
        "meal",
        b"breakfast-served",
    );
    h.settle(rid);
    let final_run = h.api.get_run(rid).unwrap();
    assert_eq!(final_run.status.phase, RunPhase::Succeeded);
    assert!(final_run.status.outputs.contains_key("prep_snapshot"));
    assert!(final_run.status.outputs.contains_key("meal"));
}

#[test]
fn pod_namespace_git_worktree_fork_diff_mention_and_merge_closed_loop() {
    let h = TestHarness::new();
    let pub_actor = Actor::publisher("user");

    let pod_tpl = WorkerTemplate {
        local_id: "collab".into(),
        alias: None,
        goal: "implement and review feature".into(),
        depends_on: Vec::new(),
        quota: small_quota(),
        permissions: PermissionSet {
            allowed_tools: BTreeSet::from(["*".into()]),
            allow_shell: false,
            allow_expand: false,
            allow_merge: true,
        },
        mounts: BTreeMap::new(),
        agents: vec![
            AgentTemplate {
                name: "coder".into(),
                alias: None,
                role: "author".into(),
                backend_ref: "mock".into(),
                agent_ref: "agent:coder".into(),
                model: None,
                instructions: "write code in worktree".into(),
                mount_branch: "feat-coder".into(),
                host_tools: Vec::new(),
                granted_tools: vec!["*".into()],
                write_paths: vec!["*".into()],
                io_inputs: Vec::new(),
                io_outputs: Vec::new(),
            },
            AgentTemplate {
                name: "checker".into(),
                alias: None,
                role: "reviewer".into(),
                backend_ref: "mock".into(),
                agent_ref: "agent:checker".into(),
                model: None,
                instructions: "review diff and merge".into(),
                mount_branch: "main".into(),
                host_tools: Vec::new(),
                granted_tools: vec!["*".into()],
                write_paths: vec!["*".into()],
                io_inputs: Vec::new(),
                io_outputs: Vec::new(),
            },
        ],
        routing: PodRoutingPolicy {
            entry_agents: vec!["coder".into()],
            allowed_mentions: BTreeMap::new(),
            mergers: BTreeSet::from(["checker".into()]),
        },
    };

    let graph = GraphDefinition {
        name: "pod-collab".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 2,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "implement".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract {
                required_outputs: BTreeSet::from(["deliverable".into()]),
                description: "verified code".into(),
                verifier: None,
            },
            start_gate: None,
            workers: vec![pod_tpl],
            join_rule: JoinRule::All,
        }],
    };

    let run = h
        .api
        .create_run(&pub_actor, graph, BTreeMap::new(), "req-pod")
        .unwrap();
    let rid = &run.meta.id;
    let wid = format!("{rid}:implement:collab");
    let coder_id = format!("{wid}:coder");
    let checker_id = format!("{wid}:checker");
    h.settle(rid);

    // Verify `coder` has an isolated Git worktree while `main` shared dir is untouched!
    let coder = h.api.get_agent(&coder_id).unwrap();
    let coder_wt = coder.status.worktree_path.as_ref().unwrap();
    fs::write(
        Path::new(coder_wt).join("feature.rs"),
        b"pub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();

    let worker = h.api.get_worker(&wid).unwrap();
    let main_shared = Path::new(worker.status.namespace_dir.as_ref().unwrap()).join("shared");
    assert!(!main_shared.join("feature.rs").exists());

    // `coder` inspects `Diff` against `main`
    let coder_actor = Actor::agent(rid, &wid, &coder_id);
    let AgentToolOutput::Diff { view } = h
        .tools
        .execute(
            &coder_actor,
            AgentToolCall::Diff {
                base_ref: "main".into(),
                head_ref: "feat-coder".into(),
            },
        )
        .unwrap()
    else {
        panic!("expected diff view");
    };
    assert_eq!(view.changed_files, vec!["feature.rs".to_string()]);
    assert!(view.patch.contains("pub fn answer() -> u32 { 42 }"));

    // 3-Tier Mail check: `InformationalOnly` goes to Memory Index ONLY, NOT `checker`'s inbox!
    h.tools
        .execute(
            &coder_actor,
            AgentToolCall::Mention {
                target: MentionTarget::AgentName("checker".into()),
                summary: "minor progress heartbeat".into(),
                detail: Some("wrote helper".into()),
                branch_ref: Some("feat-coder".into()),
                impact: SignalImpact::InformationalOnly,
            },
        )
        .unwrap();
    h.settle(rid);
    assert!(h.api.get_agent(&checker_id).unwrap().spec.inbox.is_empty());

    // Unauthorized merge by `coder` is rejected by Scheduler (`mergers = ["checker"]`)!
    h.tools
        .execute(
            &coder_actor,
            AgentToolCall::Merge {
                source_branch: "feat-coder".into(),
                target_branch: Some("main".into()),
                expected_main_rev: worker.status.main_head_rev.clone(),
                summary: "unauthorized self-merge".into(),
                outputs: BTreeMap::new(),
                seal_pod: true,
            },
        )
        .unwrap();
    h.settle(rid);
    assert_eq!(
        h.api.get_worker(&wid).unwrap().status.phase,
        WorkerPhase::Running
    );

    // `coder` sends `AltersNextDecision` `@checker` -> wakes `checker` with short summary + Memory ID!
    h.tools
        .execute(
            &coder_actor,
            AgentToolCall::Mention {
                target: MentionTarget::AgentName("checker".into()),
                summary: "ready for review on feat-coder".into(),
                detail: Some("all tests green".into()),
                branch_ref: Some("feat-coder".into()),
                impact: SignalImpact::AltersNextDecision,
            },
        )
        .unwrap();
    h.settle(rid);
    let checker = h.api.get_agent(&checker_id).unwrap();
    assert_eq!(checker.spec.desired, DesiredState::Running);
    assert_eq!(checker.spec.inbox.len(), 1);
    assert!(checker.spec.inbox[0].memory_id.is_some());

    // `checker` actively queries `Memory Index`, uploads artifact, and merges `feat-coder` -> `main`!
    let checker_actor = Actor::agent(rid, &wid, &checker_id);
    let AgentToolOutput::Memories { items } = h
        .tools
        .execute(
            &checker_actor,
            AgentToolCall::QueryMemory {
                node_id: None,
                worker_id: Some(wid.clone()),
                tag: Some("mention".into()),
                keyword: Some("heartbeat".into()),
                limit: Some(10),
            },
        )
        .unwrap()
    else {
        panic!("expected memories");
    };
    assert_eq!(items.len(), 1);

    let deliv = h
        .api
        .put_artifact(&checker_actor, b"verified-42", "text/plain")
        .unwrap();
    let fresh_w = h.api.get_worker(&wid).unwrap();
    h.tools
        .execute(
            &checker_actor,
            AgentToolCall::Merge {
                source_branch: "feat-coder".into(),
                target_branch: Some("main".into()),
                expected_main_rev: fresh_w.status.main_head_rev,
                summary: "approved and merged".into(),
                outputs: BTreeMap::from([("deliverable".into(), deliv)]),
                seal_pod: true,
            },
        )
        .unwrap();
    h.settle(rid);

    // `feature.rs` is now physically merged into Pod `shared` (`main`) and Run succeeded!
    assert!(main_shared.join("feature.rs").exists());
    assert_eq!(
        h.api.get_run(rid).unwrap().status.phase,
        RunPhase::Succeeded
    );
}

#[test]
fn self_recursive_expand_and_join_conserves_quota() {
    let h = TestHarness::new();
    let pub_actor = Actor::publisher("user");

    let graph = GraphDefinition {
        name: "recursive-solve".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 4,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "solve".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract {
                required_outputs: BTreeSet::from(["final_answer".into()]),
                description: "recursive decomposition".into(),
                verifier: None,
            },
            start_gate: None,
            workers: vec![single_agent_worker("root", &[], small_quota())],
            join_rule: JoinRule::All,
        }],
    };

    let run = h
        .api
        .create_run(&pub_actor, graph, BTreeMap::new(), "req-rec")
        .unwrap();
    let rid = &run.meta.id;
    let root_wid = format!("{rid}:solve:root");
    let root_aid = format!("{root_wid}:main");
    h.settle(rid);

    let root_actor = Actor::agent(rid, &root_wid, &root_aid);

    // 1. Over-quota or over-depth expansion is strictly rejected (`子不超父`)!
    let huge_quota = Quota {
        max_provider_calls: 999,
        max_depth: 2,
        ..small_quota()
    };
    h.tools
        .execute(
            &root_actor,
            AgentToolCall::Expand {
                children: vec![single_agent_worker("greedy", &[], huge_quota)],
                join_rule: JoinRule::All,
            },
        )
        .unwrap();
    let over_depth = Quota {
        max_depth: 3, // equal to parent max_depth (3) -> rejected!
        max_provider_calls: 2,
        max_tool_calls: 2,
        max_tokens: 1_000,
        max_wall_secs: 30,
    };
    h.tools
        .execute(
            &root_actor,
            AgentToolCall::Expand {
                children: vec![single_agent_worker("too_deep", &[], over_depth)],
                join_rule: JoinRule::All,
            },
        )
        .unwrap();
    h.settle(rid);
    assert_eq!(
        h.api.get_worker(&root_wid).unwrap().status.phase,
        WorkerPhase::Running
    );

    // 2. Valid sub-quota expansion across 3 parallel siblings (proving sibling count doesn't eat depth!)
    let child_q = Quota {
        max_provider_calls: 5,
        max_tool_calls: 10,
        max_tokens: 10_000,
        max_wall_secs: 60,
        max_depth: 2,
    };
    h.tools
        .execute(
            &root_actor,
            AgentToolCall::Expand {
                children: vec![
                    single_agent_worker("part_a", &[], child_q),
                    single_agent_worker("part_b", &[], child_q),
                    single_agent_worker("part_c", &[], child_q),
                ],
                join_rule: JoinRule::All,
            },
        )
        .unwrap();
    h.settle(rid);

    let waiting_parent = h.api.get_worker(&root_wid).unwrap();
    assert_eq!(waiting_parent.status.phase, WorkerPhase::Waiting);
    assert_eq!(waiting_parent.spec.remaining_quota.max_provider_calls, 5);
    assert_eq!(waiting_parent.spec.remaining_quota.max_depth, 3);

    let sub_a = format!("{rid}:solve:root:sub:part_a");
    let sub_b = format!("{rid}:solve:root:sub:part_b");
    let sub_c = format!("{rid}:solve:root:sub:part_c");
    h.seal_worker(rid, &sub_a, "main", "a_out", b"alpha");
    h.seal_worker(rid, &sub_b, "main", "b_out", b"beta");
    h.seal_worker(rid, &sub_c, "main", "c_out", b"gamma");
    h.settle(rid);

    // `Join` automatically resumes parent `Worker` & `Agent` with merged sub-outputs!
    let resumed = h.api.get_worker(&root_wid).unwrap();
    assert_eq!(resumed.status.phase, WorkerPhase::Running);
    assert!(resumed.status.outputs.contains_key("a_out"));
    assert!(resumed.status.outputs.contains_key("b_out"));

    h.seal_worker(rid, &root_wid, "main", "final_answer", b"alpha+beta");
    h.settle(rid);
    assert_eq!(
        h.api.get_run(rid).unwrap().status.phase,
        RunPhase::Succeeded
    );
}

#[test]
fn competitive_best_of_k_preempts_slower_siblings() {
    let h = TestHarness::new();
    let pub_actor = Actor::publisher("user");

    let graph = GraphDefinition {
        name: "race".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 4,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "step".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract {
                required_outputs: BTreeSet::from(["solution".into()]),
                description: "first valid wins".into(),
                verifier: None,
            },
            start_gate: None,
            workers: vec![
                single_agent_worker("fast", &[], small_quota()),
                single_agent_worker("slow", &[], small_quota()),
            ],
            join_rule: JoinRule::Any(1),
        }],
    };

    let run = h
        .api
        .create_run(&pub_actor, graph, BTreeMap::new(), "req-race")
        .unwrap();
    let rid = &run.meta.id;
    h.settle(rid);

    h.seal_worker(
        rid,
        &format!("{rid}:step:fast"),
        "main",
        "solution",
        b"winner",
    );
    h.settle(rid);

    let slow = h.api.get_worker(&format!("{rid}:step:slow")).unwrap();
    assert_eq!(slow.spec.desired, DesiredState::Stopped);
    assert_eq!(slow.status.phase, WorkerPhase::Stopped);
    assert_eq!(
        h.api.get_run(rid).unwrap().status.phase,
        RunPhase::Succeeded
    );
}

#[test]
fn adapter_unified_event_ir_and_honest_capabilities() {
    let pi = PiDriver {
        executable: "pi".into(),
        model: None,
    };
    assert!(pi.capabilities().checkpoint);
    assert_eq!(
        pi.parse_event_line(
            r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"bash"}"#
        ),
        Some(AgentEvent::ToolStarted {
            call_id: "c1".into(),
            tool_name: "bash".into(),
        })
    );

    // Exited process with unclosed tool call must report `AgentPhase::Unknown` (never fake Idle!)
    let (obs, _) = fold_events(
        &[AgentEvent::ToolStarted {
            call_id: "c1".into(),
            tool_name: "bash".into(),
        }],
        false,
        false,
        None,
        None,
        None,
    );
    assert_eq!(obs.phase, AgentPhase::Unknown);

    // Commercial CLI driver honestly reports `checkpoint = false` and returns `CapabilityUnsupported`
    let dir = TempDir::new().unwrap();
    let codex_rt = SharedAgentRuntime::new(
        dir.path(),
        CliDriver {
            vendor: CliVendor::Codex,
            executable: "codex".into(),
            model: None,
        },
    )
    .unwrap();
    let dummy_handle = ContainerHandle {
        agent_id: "a1".into(),
        backend_ref: "codex".into(),
        worktree_path: "/tmp".into(),
        session_ref: None,
        pid: None,
    };
    let err = codex_rt.checkpoint(&dummy_handle).unwrap_err();
    assert_eq!(err.code, ErrorCode::CapabilityUnsupported);
}

#[tokio::test]
async fn full_server_client_trace_and_teacher_daemon_e2e() {
    let dir = TempDir::new().unwrap();
    let mock = Arc::new(MockRuntime::default());
    let mut extra: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
    extra.insert("mock".into(), Arc::clone(&mock) as Arc<dyn AgentRuntime>);

    let sys = launch_system(BootstrapConfig {
        data_dir: dir.path().join("data"),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        publisher_token: "secret-pub-token".into(),
        extra_runtimes: extra,
    })
    .await
    .unwrap();

    let client = CoreClient::new(
        &sys.server.endpoint,
        "secret-pub-token",
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(client.health().await.unwrap());

    let teacher_ws = dir.path().join("teacher-ws");
    let daemon = agentgenome::teacher::TeacherDaemon::new(
        &sys.server.endpoint,
        "secret-pub-token",
        &teacher_ws,
    )
    .unwrap();
    let prepared = daemon.prepare_workspace().await.unwrap();
    assert!(prepared.core_healthy);
    assert!(Path::new(&prepared.guide_path).exists());

    let graph = GraphDefinition {
        name: "http-run".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 2,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "only".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract::default(),
            start_gate: None,
            workers: vec![single_agent_worker("w1", &[], small_quota())],
            join_rule: JoinRule::All,
        }],
    };
    let created = client
        .create_run(graph, BTreeMap::new(), "http-req-1")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;

    let proj = sys.trace.project_run(&created.meta.id).unwrap();
    assert_eq!(proj.nodes.len(), 1);
    assert_eq!(proj.nodes[0].workers.len(), 1);
    assert_eq!(proj.nodes[0].workers[0].agents.len(), 1);

    // Live Web Trace UI endpoints (`/trace/live`, `/trace/view/runs`, `/trace/view/runs/{id}/trace`)
    // work without bearer token (same-origin read-only view) and enforce strict CSP!
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let page = http
        .get(format!("{}/trace/live", sys.server.endpoint))
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.headers().contains_key("content-security-policy"));
    let html = page.text().await.unwrap();
    assert!(html.contains("/trace/live.mjs"));
    assert!(!html.contains("style="), "CSP forbids inline style=");

    let runs_env: agentgenome::trace::live_model::LiveEnvelope<
        agentgenome::trace::live_model::LiveRunsPayload,
    > = http
        .get(format!("{}/trace/view/runs?limit=10", sys.server.endpoint))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(runs_env.ok);
    assert_eq!(runs_env.result.runs.len(), 1);

    let trace_env: agentgenome::trace::live_model::LiveEnvelope<
        agentgenome::trace::live_model::LiveTracePayload,
    > = http
        .get(format!(
            "{}/trace/view/runs/{}/trace",
            sys.server.endpoint, created.meta.id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(trace_env.ok);
    assert_eq!(trace_env.result.metrics.phases.len(), 1);
    assert_eq!(trace_env.result.metrics.workers.len(), 1);
    assert_eq!(trace_env.result.metrics.workers[0].agents.len(), 1);

    // Container callback endpoint must be injected via `launch_system`!
    let aid = format!("{}:only:w1:main", created.meta.id);
    let started_spec = mock
        .inner
        .lock()
        .unwrap()
        .started
        .get(&aid)
        .cloned()
        .expect("container started");
    assert_eq!(
        started_spec.tool_endpoint.as_deref(),
        Some(sys.server.endpoint.as_str())
    );
    assert!(started_spec.bootstrap.is_merger);
    assert_eq!(started_spec.bootstrap.write_paths, vec!["*".to_string()]);

    sys.server.shutdown();
}

#[test]
fn security_and_edge_invariants_hold_under_adversarial_inputs() {
    let dir = TempDir::new().unwrap();
    let pool = Arc::new(SqlitePool::open(dir.path().join("state.sqlite3")).unwrap());
    let repo = Arc::new(SqliteRepository::new(pool));
    let artifacts = Arc::new(FsArtifactStore::new(dir.path().join("artifacts")).unwrap());
    let namespaces = Arc::new(GitNamespaceManager::new(dir.path().join("pods")).unwrap());
    let api = Arc::new(CoreApi::new(repo, artifacts, namespaces));
    let tools = AgentToolGateway::new(Arc::clone(&api));
    let mock = Arc::new(MockRuntime::default());
    let mut runtimes: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
    runtimes.insert("mock".into(), Arc::clone(&mock) as Arc<dyn AgentRuntime>);
    let scheduler = Scheduler::new("sched", "kubelet", Arc::clone(&api));
    let controller = PodController::new(
        "kubelet",
        Arc::clone(&api),
        runtimes,
        Some("http://127.0.0.1:9999".into()),
    );

    let mut restricted = single_agent_worker("w1", &[], small_quota());
    restricted.permissions.allowed_tools =
        BTreeSet::from(["diff".to_string(), "merge".to_string()]);
    restricted.agents[0].granted_tools = vec!["diff".into(), "merge".into()];
    restricted.agents[0].mount_branch = "feat-a".into();

    let zero_quota = Quota {
        max_provider_calls: 0, // MockRuntime reports 1 call -> triggers runtime exhaustion!
        max_tool_calls: 10,
        max_tokens: 1_000,
        max_wall_secs: 60,
        max_depth: 1,
    };
    let doomed = single_agent_worker("doomed", &["w1"], zero_quota);

    let graph = GraphDefinition {
        name: "adversarial".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 2,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "n1".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract::default(),
            start_gate: None,
            workers: vec![restricted, doomed],
            join_rule: JoinRule::All,
        }],
    };
    let pub_actor = Actor::publisher("user");
    let run = api
        .create_run(&pub_actor, graph, BTreeMap::new(), "adv-1")
        .unwrap();
    let rid = &run.meta.id;
    let wid = format!("{rid}:n1:w1");
    let aid = format!("{wid}:main");

    // Mark `aid` as busy BEFORE first delivery -> `Busy` defers delivery without failing `reconcile_run`!
    mock.inner.lock().unwrap().busy_agents.insert(aid.clone());
    for _ in 0..4 {
        scheduler.reconcile_run(rid, 8).unwrap();
        controller.reconcile_run(rid).unwrap();
    }
    assert_eq!(api.get_agent(&aid).unwrap().status.delivered_seq, 0);
    mock.inner.lock().unwrap().busy_agents.remove(&aid);
    controller.reconcile_run(rid).unwrap();
    assert_eq!(api.get_agent(&aid).unwrap().status.delivered_seq, 1);

    // Tool whitelist enforcement: `query_memory` is rejected because `granted_tools = ["diff", "merge"]`!
    let actor = Actor::agent(rid, &wid, &aid);
    let denied = tools
        .execute(
            &actor,
            AgentToolCall::QueryMemory {
                node_id: None,
                worker_id: None,
                tag: None,
                keyword: None,
                limit: None,
            },
        )
        .unwrap_err();
    assert_eq!(denied.code, ErrorCode::Unauthorized);

    // Read-only `diff` must NOT create a git commit on `feat-a`!
    let wt = api.get_agent(&aid).unwrap().status.worktree_path.unwrap();
    let head_before = std::process::Command::new("git")
        .current_dir(&wt)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap()
        .stdout;
    fs::write(Path::new(&wt).join("x.txt"), b"readonly-diff\n").unwrap();
    let AgentToolOutput::Diff { view } = tools
        .execute(
            &actor,
            AgentToolCall::Diff {
                base_ref: "main".into(),
                head_ref: "feat-a".into(),
            },
        )
        .unwrap()
    else {
        panic!("expected diff");
    };
    assert_eq!(view.changed_files, vec!["x.txt".to_string()]);
    let head_after = std::process::Command::new("git")
        .current_dir(&wt)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap()
        .stdout;
    assert_eq!(head_before, head_after, "diff must not create commits");

    // Stale `expected_main_rev` merge clears `pending_merge` and populates `merge_conflicts` (never deadlocks!)
    tools
        .execute(
            &actor,
            AgentToolCall::Merge {
                source_branch: "feat-a".into(),
                target_branch: Some("main".into()),
                expected_main_rev: "0000000000000000000000000000000000000000".into(),
                summary: "stale rev".into(),
                outputs: BTreeMap::new(),
                seal_pod: true,
            },
        )
        .unwrap();
    scheduler.reconcile_run(rid, 8).unwrap();
    controller.reconcile_run(rid).unwrap();
    let w_after_stale = api.get_worker(&wid).unwrap();
    assert!(w_after_stale.spec.pending_merge.is_none());
    assert_eq!(w_after_stale.status.merge_conflicts.len(), 1);
    assert_eq!(w_after_stale.status.phase, WorkerPhase::Running);

    // Valid merge succeeds `w1`, unlocking `doomed`, which immediately fails due to runtime `pod_quota` exhaustion!
    tools
        .execute(
            &actor,
            AgentToolCall::Merge {
                source_branch: "feat-a".into(),
                target_branch: Some("main".into()),
                expected_main_rev: w_after_stale.status.main_head_rev,
                summary: "fresh rev".into(),
                outputs: BTreeMap::new(),
                seal_pod: true,
            },
        )
        .unwrap();
    for _ in 0..6 {
        scheduler.reconcile_run(rid, 8).unwrap();
        controller.reconcile_run(rid).unwrap();
    }
    let doomed_w = api.get_worker(&format!("{rid}:n1:doomed")).unwrap();
    assert_eq!(doomed_w.status.phase, WorkerPhase::Failed);
    assert_eq!(
        doomed_w.status.failure_reason.as_deref(),
        Some("pod quota exhausted")
    );
}

#[test]
fn compile_create_sop_genome_and_preview_not_applied_in_trace() {
    use agentgenome::core::protocol::compiler::compile_package;
    use agentgenome::core::protocol::entities::DesiredRunState;
    use agentgenome::trace::TraceService;

    let h = TestHarness::new();
    let trace = TraceService::new(Arc::clone(&h.api));
    let pub_actor = Actor::publisher("teacher");
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();

    for (pkg_name, expected_nodes) in [("create-sop", 3usize)] {
        let pkg_dir = repo_root.join("examples").join(pkg_name);
        let compiled = compile_package(&pkg_dir, None, None)
            .unwrap_or_else(|e| panic!("failed to compile {pkg_name}: {e}"));
        assert_eq!(compiled.backend, "qoder");
        assert_eq!(compiled.model, "dfmodel");
        assert_eq!(compiled.graph.nodes.len(), expected_nodes);

        for (_, bytes) in &compiled.blobs {
            h.api
                .put_artifact(&pub_actor, bytes, "application/octet-stream")
                .unwrap();
        }
        let mut seed_inputs = BTreeMap::new();
        for inp in &compiled.declared_inputs {
            let art = h
                .api
                .put_artifact(&pub_actor, b"seed", "text/plain")
                .unwrap();
            seed_inputs.insert(inp.clone(), art);
        }
        let draft_run = h
            .api
            .create_run_with_desired(
                &pub_actor,
                compiled.graph,
                seed_inputs,
                DesiredRunState::Draft,
                &format!("draft-{pkg_name}"),
            )
            .unwrap();

        // Scheduler must NEVER start or mutate a `Draft` (`not_applied`) Run!
        assert_eq!(h.scheduler.reconcile_run(&draft_run.meta.id, 8).unwrap(), 0);
        assert_eq!(h.controller.reconcile_run(&draft_run.meta.id).unwrap(), 0);

        let metrics = trace.live_metrics(&draft_run.meta.id).unwrap();
        assert_eq!(metrics.run.status, "not_applied");
        assert!(metrics.run.alias.is_some(), "{pkg_name} missing run alias");
        assert!(
            !metrics.run.description.is_empty(),
            "{pkg_name} missing run description"
        );
        assert!(
            !metrics.run.output_edges.is_empty(),
            "{pkg_name} missing top-level output_edges"
        );
        assert!(
            metrics
                .phases
                .iter()
                .all(|p| p.status == "not_applied" && p.alias.is_some())
        );
        assert!(
            metrics
                .workers
                .iter()
                .all(|w| w.status == "not_applied" && w.alias.is_some())
        );
        assert!(metrics.workers.iter().flat_map(|w| &w.agents).all(|a| {
            a.phase == "not_applied" && a.model.as_deref() == Some("dfmodel") && a.alias.is_some()
        }));
    }
}

#[tokio::test]
async fn multi_host_install_and_mcp_auto_start_daemon_roundtrip() {
    use agentgenome::cli::daemon::{read_record, stop_daemon};
    use agentgenome::cli::install::{
        HostClient, install_for_client, materialize_builtin_packages, uninstall_for_client,
    };
    use agentgenome::cli::mcp::handle_rpc_message;
    use serde_json::json;

    let tmp = tempfile::tempdir().unwrap();
    let ag_home = tmp.path().join("ag-home");
    let fake_exe = std::env::current_exe().unwrap();

    // 1. Embedded `create-sop` materializes cleanly into standalone `~/.agentgenome/packages/create-sop`
    let pkg_dir = materialize_builtin_packages(&ag_home).unwrap();
    let compiled =
        agentgenome::core::protocol::compiler::compile_package(&pkg_dir, None, None).unwrap();
    assert_eq!(compiled.name, "create-sop");
    assert_eq!(compiled.graph.nodes.len(), 3);

    // 2. Non-destructive host installation & clean uninstallation across Qoder, Claude, Codex, and Pi
    for client in [
        HostClient::Qoder,
        HostClient::Claude,
        HostClient::Codex,
        HostClient::Pi,
    ] {
        let cfg_root = tmp.path().join(format!("cfg-{}", client.as_str()));
        std::fs::create_dir_all(&cfg_root).unwrap();
        if client == HostClient::Qoder {
            std::fs::write(
                cfg_root.join("settings.json"),
                r#"{"model":"keep-me","mcpServers":{"other":{"command":"echo"}}}"#,
            )
            .unwrap();
        }
        let touched =
            install_for_client(client, &fake_exe, Some(&cfg_root), Some(&ag_home)).unwrap();
        assert!(!touched.is_empty());
        assert!(cfg_root.join("skills/agentgenome/SKILL.md").is_file());
        if client == HostClient::Qoder {
            let v: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(cfg_root.join("settings.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(v["model"], "keep-me");
            assert!(v["mcpServers"]["other"].is_object());
            assert!(v["mcpServers"]["agentgenome"].is_object());
        }
        uninstall_for_client(client, Some(&cfg_root)).unwrap();
        assert!(!cfg_root.join("skills/agentgenome/SKILL.md").exists());
    }

    // 3. MCP JSON-RPC initialize + tools/list (pure, does not spawn daemon yet)
    let init_resp = handle_rpc_message(
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        Some(&ag_home),
    )
    .await
    .unwrap();
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "agentgenome");
    assert!(read_record(&ag_home).is_none());

    let list_resp = handle_rpc_message(
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        Some(&ag_home),
    )
    .await
    .unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "ag_connect"));
    assert!(tools.iter().any(|t| t["name"] == "ag_draft_package"));

    // 4. If real `agentgenome` binary is built alongside test binary, verify real auto-start + reconnect!
    let sibling_bin = fake_exe
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("agentgenome"));
    if let Some(bin) = sibling_bin.filter(|b| b.is_file()) {
        // Pre-seed a running daemon via `agentgenome up --data-dir` and verify MCP connects (`auto_started == false`)
        let out = std::process::Command::new(&bin)
            .arg("up")
            .arg("--data-dir")
            .arg(&ag_home)
            .output()
            .unwrap();
        assert!(out.status.success(), "agentgenome up failed: {out:?}");
        assert!(read_record(&ag_home).is_some());

        let conn_resp = handle_rpc_message(
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ag_connect","arguments":{}}}),
            Some(&ag_home),
        )
        .await
        .unwrap();
        assert_eq!(conn_resp["result"]["isError"], false);
        assert_eq!(
            conn_resp["result"]["structuredContent"]["auto_started"],
            false
        );

        let draft_resp = handle_rpc_message(
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ag_draft_package","arguments":{}}}),
            Some(&ag_home),
        )
        .await
        .unwrap();
        assert_eq!(draft_resp["result"]["isError"], false);
        assert_eq!(
            draft_resp["result"]["structuredContent"]["status"],
            "not_applied"
        );

        let stopped = stop_daemon(Some(&ag_home)).await.unwrap();
        assert!(stopped);
    }
}
