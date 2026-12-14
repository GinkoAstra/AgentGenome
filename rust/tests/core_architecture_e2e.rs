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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

#[derive(Default)]
struct MockRuntimeState {
    started: BTreeMap<String, ContainerStartSpec>,
    delivered: BTreeMap<String, u64>,
    prompts: BTreeMap<String, Vec<String>>,
    turn_sessions: BTreeMap<String, Vec<Option<String>>>,
    stopped: BTreeSet<String>,
    busy_agents: BTreeSet<String>,
    active_agents: BTreeSet<String>,
    hold_next_delivery: BTreeSet<String>,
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
        let mut st = self.inner.lock().unwrap();
        st.stopped.remove(&spec.agent_id);
        st.started.insert(spec.agent_id.clone(), spec.clone());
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
        if st.hold_next_delivery.remove(&handle.agent_id) {
            st.active_agents.insert(handle.agent_id.clone());
        }
        st.delivered
            .insert(handle.agent_id.clone(), input.delivery_seq);
        st.prompts
            .entry(handle.agent_id.clone())
            .or_default()
            .push(input.rendered_prompt.clone());
        st.turn_sessions
            .entry(handle.agent_id.clone())
            .or_default()
            .push(input.session_ref.clone());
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
        } else if st.active_agents.contains(&handle.agent_id) {
            AgentPhase::Active
        } else if st.delivered.contains_key(&handle.agent_id) {
            AgentPhase::Idle
        } else {
            AgentPhase::Waiting
        };
        let events_jsonl = if phase == AgentPhase::Idle {
            Some("{\"type\":\"turn_completed\",\"summary\":\"mock turn idle\"}\n".into())
        } else {
            None
        };
        Ok(ContainerObservation {
            phase,
            session_ref: handle
                .session_ref
                .clone()
                .or_else(|| Some(format!("sess:{}", handle.agent_id))),
            pid: None,
            usage: Usage {
                provider_calls: Some(1),
                tool_calls: Some(1),
                tokens: Some(100),
                ..Usage::default()
            },
            summary: Some("mock turn idle".into()),
            produced_artifacts: Vec::new(),
            events_jsonl,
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
        let controller = controller.with_services(agentgenome::cli::bootstrap::runtime_services());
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
                    output_files: BTreeMap::new(),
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
            reasoning_effort: None,
            session_mode: Default::default(),
            instructions: "do work".into(),
            mount_branch: "main".into(),
            host_tools: Vec::new(),
            granted_tools: vec!["*".into()],
            write_paths: vec!["*".into()],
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

#[test]
fn boil_water_while_washing_and_cutting_vegetables_converges() {
    let h = TestHarness::new();
    let pub_actor = Actor::publisher("user");
    let raw_tea = h
        .api
        .put_artifact(&pub_actor, b"oolong", "text/plain")
        .unwrap();

    let graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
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
                    verifier_ref: None,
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
                    verifier_ref: None,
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
                reasoning_effort: None,
                session_mode: Default::default(),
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
                reasoning_effort: None,
                session_mode: Default::default(),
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
        max_unsealed_idle_nudges: None,
    };

    let graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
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
                verifier_ref: None,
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
                output_files: BTreeMap::new(),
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
                output_files: BTreeMap::new(),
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

    let solve_vfy = h
        .api
        .put_artifact(
            &pub_actor,
            br#"#!/usr/bin/env python3
import pathlib, sys
root = pathlib.Path(sys.argv[1])
if not (root / "inputs/joined/a_out").is_file() or (root / "inputs/joined/a_out").read_bytes() != b"alpha":
    sys.exit(1)
if not (root / "out/final.txt").is_file() or (root / "out/final.txt").read_bytes() != b"alpha+beta":
    sys.exit(1)
"#,
            "text/x-python",
        )
        .unwrap();

    let graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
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
                verifier: Some("spec/verify_solve.py".into()),
                verifier_ref: Some(solve_vfy),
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

    // `Join` automatically resumes parent `Worker` & `Agent` with merged sub-outputs materialized on disk!
    let resumed = h.api.get_worker(&root_wid).unwrap();
    assert_eq!(resumed.status.phase, WorkerPhase::Running);
    assert!(resumed.status.outputs.contains_key("a_out"));
    assert!(resumed.status.outputs.contains_key("b_out"));
    let root_shared =
        PathBuf::from(resumed.status.namespace_dir.as_deref().unwrap()).join("shared");
    assert_eq!(
        fs::read(root_shared.join("inputs/joined/a_out")).unwrap(),
        b"alpha"
    );
    assert_eq!(
        fs::read(root_shared.join("inputs/joined/b_out")).unwrap(),
        b"beta"
    );
    assert_eq!(
        fs::read(root_shared.join("inputs/joined/c_out")).unwrap(),
        b"gamma"
    );
    fs::create_dir_all(root_shared.join("out")).unwrap();
    fs::write(root_shared.join("out/final.txt"), b"alpha+beta").unwrap();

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
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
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
                verifier_ref: None,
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
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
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
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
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
                output_files: BTreeMap::new(),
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
                output_files: BTreeMap::new(),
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

    for (pkg_name, expected_nodes) in [("create-sop", 2usize)] {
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
    assert_eq!(compiled.graph.nodes.len(), 2);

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

#[test]
fn scheduler_negative_feedback_verifier_loop_and_stall_reclaim() {
    let h = TestHarness::new();
    let pub_actor = Actor::publisher("user");

    // 1. Negative-feedback loop: `spec/verify_out.py` rejects round 1 -> `PodController` reverts `main`
    //    & bumps `conflict_seq` -> `Scheduler` wakes merger with `MERGE_FEEDBACK` -> round 2 fix seals Pod!
    let verifier_py = b"import pathlib, sys\np = pathlib.Path('out/result.txt')\nif not p.is_file() or p.read_text().strip() != 'pass':\n    print('expected out/result.txt == pass', file=sys.stderr)\n    sys.exit(1)\n";
    let ver_art = h
        .api
        .put_artifact(&pub_actor, verifier_py, "text/x-python")
        .unwrap();

    let mut worker_tpl = single_agent_worker("verified_pod", &[], small_quota());
    worker_tpl
        .mounts
        .insert(".genome/spec/verify_out.py".into(), ver_art);
    worker_tpl.agents[0].mount_branch = "feat-work".into();

    let graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "verifier-feedback-loop".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 2,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "stage".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract {
                required_outputs: BTreeSet::from(["result".into()]),
                description: "must pass python verifier".into(),
                verifier: Some("spec/verify_out.py".into()),
                verifier_ref: None,
            },
            start_gate: None,
            workers: vec![worker_tpl],
            join_rule: JoinRule::All,
        }],
    };
    let run = h
        .api
        .create_run(&pub_actor, graph, BTreeMap::new(), "req-feedback-1")
        .unwrap();
    let rid = &run.meta.id;
    let wid = format!("{rid}:stage:verified_pod");
    let aid = format!("{wid}:main");
    h.settle(rid);

    let wt = h.api.get_agent(&aid).unwrap().status.worktree_path.unwrap();
    fs::create_dir_all(Path::new(&wt).join("out")).unwrap();
    fs::write(Path::new(&wt).join("out/result.txt"), b"wrong\n").unwrap();

    let actor = Actor::agent(rid, &wid, &aid);
    let bad_art = h.api.put_artifact(&actor, b"wrong", "text/plain").unwrap();
    let head_rev = h.api.get_worker(&wid).unwrap().status.main_head_rev;
    h.tools
        .execute(
            &actor,
            AgentToolCall::Merge {
                source_branch: "feat-work".into(),
                target_branch: Some("main".into()),
                expected_main_rev: head_rev,
                summary: "attempt 1 with wrong output".into(),
                outputs: BTreeMap::from([("result".into(), bad_art)]),
                output_files: BTreeMap::new(),
                seal_pod: true,
            },
        )
        .unwrap();
    h.settle(rid);

    // Round 1 must NOT seal: `conflict_seq` incremented & `Scheduler` delivered `MERGE_FEEDBACK` mail!
    let w_after_fail = h.api.get_worker(&wid).unwrap();
    assert_eq!(w_after_fail.status.phase, WorkerPhase::Running);
    assert_eq!(w_after_fail.status.conflict_seq, 1);
    assert_eq!(w_after_fail.spec.ack_conflict_seq, 1);
    let agent_after_fail = h.api.get_agent(&aid).unwrap();
    assert!(
        agent_after_fail.spec.inbox.iter().any(|m| {
            m.summary.contains("VERIFIER_FAILED")
                && m.summary.contains("expected out/result.txt == pass")
        }),
        "expected negative-feedback mail in merger inbox, got: {:?}",
        agent_after_fail.spec.inbox
    );

    // Round 2: Agent fixes `out/result.txt` to `pass` and re-merges -> Pod & Run reach `Succeeded`!
    fs::write(Path::new(&wt).join("out/result.txt"), b"pass\n").unwrap();
    let good_art = h.api.put_artifact(&actor, b"pass", "text/plain").unwrap();
    h.tools
        .execute(
            &actor,
            AgentToolCall::Merge {
                source_branch: "feat-work".into(),
                target_branch: Some("main".into()),
                expected_main_rev: w_after_fail.status.main_head_rev,
                summary: "attempt 2 fixed verifier check".into(),
                outputs: BTreeMap::from([("result".into(), good_art)]),
                output_files: BTreeMap::new(),
                seal_pod: true,
            },
        )
        .unwrap();
    h.settle(rid);
    assert_eq!(
        h.api.get_run(rid).unwrap().status.phase,
        RunPhase::Succeeded
    );

    // 2. Stall detection + downstream `depends_on` sibling convergence (no deadlock!)
    //    & tracked `.genome/*` unstaged modification sandbox check:
    let mut stall_tpl = single_agent_worker("lazy_pod", &[], small_quota());
    stall_tpl.max_unsealed_idle_nudges = Some(1);
    let downstream_tpl = single_agent_worker("downstream_pod", &["lazy_pod"], small_quota());
    let stall_graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "stall-reclaim".into(),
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
            contract: StepContract {
                required_outputs: BTreeSet::from(["must_seal".into()]),
                description: "agent never calls merge".into(),
                verifier: None,
                verifier_ref: None,
            },
            start_gate: None,
            workers: vec![stall_tpl, downstream_tpl],
            join_rule: JoinRule::All,
        }],
    };
    let stall_run = h
        .api
        .create_run(&pub_actor, stall_graph, BTreeMap::new(), "req-stall-1")
        .unwrap();
    h.settle(&stall_run.meta.id);
    let stalled_w = h
        .api
        .get_worker(&format!("{}:only:lazy_pod", stall_run.meta.id))
        .unwrap();
    let down_w = h
        .api
        .get_worker(&format!("{}:only:downstream_pod", stall_run.meta.id))
        .unwrap();
    assert_eq!(stalled_w.spec.idle_nudges_sent, 1);
    assert_eq!(stalled_w.spec.desired, DesiredState::Stopped);
    assert_eq!(stalled_w.status.phase, WorkerPhase::Stopped);
    assert_eq!(down_w.spec.desired, DesiredState::Stopped);
    assert_eq!(down_w.status.phase, WorkerPhase::Stopped);

    // Verify unstaged modification to tracked `.genome/*` retains leading `.genome/` prefix in `changed_paths`!
    let v_pod_dir = PathBuf::from(
        h.api
            .get_worker(&wid)
            .unwrap()
            .status
            .namespace_dir
            .unwrap(),
    );
    fs::write(
        v_pod_dir.join("shared/.genome/spec/verify_out.py"),
        b"# tampered\n",
    )
    .unwrap();
    let changed = h
        .api
        .namespaces()
        .changed_paths(&v_pod_dir, "main", "")
        .unwrap();
    assert_eq!(changed, vec![".genome/spec/verify_out.py".to_string()]);
    let stalled_node = h
        .api
        .get_node(&format!("{}:only", stall_run.meta.id))
        .unwrap();
    assert_eq!(stalled_node.status.phase, NodePhase::Failed);
    assert_eq!(
        h.api.get_run(&stall_run.meta.id).unwrap().status.phase,
        RunPhase::Failed
    );
}

#[test]
fn turn_boundary_safe_handoff_defers_active_and_discards_failed_intents() {
    let h = TestHarness::new();
    let pub_actor = Actor::publisher("user");

    let pod_tpl = WorkerTemplate {
        local_id: "pair".into(),
        alias: None,
        goal: "safe turn-boundary handoff".into(),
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
                reasoning_effort: None,
                session_mode: Default::default(),
                instructions: "author".into(),
                mount_branch: "feat-coder".into(),
                host_tools: Vec::new(),
                granted_tools: vec!["*".into()],
                write_paths: vec!["src/**".into()],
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
                reasoning_effort: None,
                session_mode: Default::default(),
                instructions: "reviewer".into(),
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
        max_unsealed_idle_nudges: None,
    };
    let graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "turn-boundary".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 1,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "s1".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract::default(),
            start_gate: None,
            workers: vec![pod_tpl],
            join_rule: JoinRule::All,
        }],
    };
    let run = h
        .api
        .create_run(&pub_actor, graph, BTreeMap::new(), "req-boundary-1")
        .unwrap();
    let rid = &run.meta.id;
    let wid = format!("{rid}:s1:pair");
    let coder_id = format!("{wid}:coder");
    let checker_id = format!("{wid}:checker");
    h.settle(rid);

    // Simulate `coder` mid-turn (`AgentPhase::Active`) when calling `@checker` via MCP:
    let kubelet = Actor::controller("kubelet-test");
    let mut coder_active = h.api.get_agent(&coder_id).unwrap();
    coder_active.status.phase = AgentPhase::Active;
    h.api
        .report_agent_status(
            &kubelet,
            &coder_id,
            &coder_active.status,
            coder_active.meta.revision,
        )
        .unwrap();

    let coder_actor = Actor::agent(rid, &wid, &coder_id);
    h.tools
        .execute(
            &coder_actor,
            AgentToolCall::Mention {
                target: MentionTarget::AgentName("checker".into()),
                summary: "mid-turn mention before write_paths check".into(),
                detail: None,
                branch_ref: Some("feat-coder".into()),
                impact: SignalImpact::AltersNextDecision,
            },
        )
        .unwrap();

    // Scheduler MUST defer routing while `coder` is still `Active`!
    h.scheduler.reconcile_run(rid, 8).unwrap();
    assert!(
        h.api.get_agent(&checker_id).unwrap().spec.inbox.is_empty(),
        "Mention must stay queued until sender finishes turn"
    );

    // Once `coder` completes turn cleanly (`Idle`), Scheduler delivers the queued `Mention`!
    let mut coder_idle = h.api.get_agent(&coder_id).unwrap();
    coder_idle.status.phase = AgentPhase::Idle;
    h.api
        .report_agent_status(
            &kubelet,
            &coder_id,
            &coder_idle.status,
            coder_idle.meta.revision,
        )
        .unwrap();
    h.scheduler.reconcile_run(rid, 8).unwrap();
    assert_eq!(h.api.get_agent(&checker_id).unwrap().spec.inbox.len(), 1);

    // Conversely, if `coder` calls `@checker` mid-turn and then FAILS `write_paths` sandbox (`AgentPhase::Failed`),
    // the queued `Mention` is discarded without waking `checker`!
    let mut coder_active2 = h.api.get_agent(&coder_id).unwrap();
    coder_active2.status.phase = AgentPhase::Active;
    h.api
        .report_agent_status(
            &kubelet,
            &coder_id,
            &coder_active2.status,
            coder_active2.meta.revision,
        )
        .unwrap();
    h.tools
        .execute(
            &coder_actor,
            AgentToolCall::Mention {
                target: MentionTarget::AgentName("checker".into()),
                summary: "tainted mention from violating turn".into(),
                detail: None,
                branch_ref: Some("feat-coder".into()),
                impact: SignalImpact::AltersNextDecision,
            },
        )
        .unwrap();
    let mut coder_failed = h.api.get_agent(&coder_id).unwrap();
    coder_failed.status.phase = AgentPhase::Failed;
    coder_failed.status.last_error = Some("SANDBOX_VIOLATION".into());
    h.api
        .report_agent_status(
            &kubelet,
            &coder_id,
            &coder_failed.status,
            coder_failed.meta.revision,
        )
        .unwrap();
    h.scheduler.reconcile_run(rid, 8).unwrap();
    assert_eq!(
        h.api.get_agent(&checker_id).unwrap().spec.inbox.len(),
        1,
        "tainted Mention from Failed turn must be discarded"
    );
}

#[tokio::test]
async fn agent_mcp_scoped_primitives_materializer_and_bidirectional_cli_ir() {
    use agentgenome::adapter::ToolMcpMount;
    use agentgenome::cli::agent_mcp::{AgentPodEnv, filtered_tool_schemas, handle_agent_rpc};
    use agentgenome::core::controller::LocalWorktreeMaterializer;
    use agentgenome::core::protocol::ports::WorkspaceMaterializer;
    use serde_json::json;

    // 1. Scoped `tools/list` & `LocalWorktreeMaterializer` path-traversal defense
    let restricted_env = AgentPodEnv {
        endpoint: "http://127.0.0.1:9".into(),
        token: "tok".into(),
        worktree: PathBuf::from("/tmp"),
        mount_branch: "feat-coder".into(),
        granted_tools: BTreeSet::from(["diff".into(), "mention".into()]),
    };
    let listed = filtered_tool_schemas(&restricted_env);
    let names: BTreeSet<&str> = listed
        .iter()
        .filter_map(|v| v.get("name").and_then(|n| n.as_str()))
        .collect();
    assert_eq!(names, BTreeSet::from(["diff", "mention"]));

    let denied_call = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "merge", "arguments": { "summary": "nope" } }
        }),
        &restricted_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(denied_call["result"]["isError"], true);

    let traversal_dir = TempDir::new().unwrap();
    let traversal_err = LocalWorktreeMaterializer
        .read_output(traversal_dir.path(), "../escape.txt")
        .unwrap_err();
    assert_eq!(traversal_err.code, ErrorCode::InvalidArgument);

    // 2. Downward `ToolMcpMount` IR + Upward `stream-json` `tool_use` / `tool_result` / `usage` folding
    let mount = ToolMcpMount {
        server_name: "agentgenome_pod".into(),
        executable: PathBuf::from("/usr/local/bin/agentgenome"),
        args: vec!["agent-mcp".into()],
        env: BTreeMap::from([(
            "AGENTGENOME_ENDPOINT".into(),
            "http://127.0.0.1:18731".into(),
        )]),
        mcp_config_file: PathBuf::from("/tmp/rt/a1.mcp.json"),
    };
    let sample_spec = ContainerStartSpec {
        run_id: "r1".into(),
        node_id: "r1:n1".into(),
        worker_id: "r1:n1:w1".into(),
        agent_id: "r1:n1:w1:coder".into(),
        agent_ref: "agent:coder".into(),
        model: Some("dfmodel".into()),
        reasoning_effort: None,
        session_mode: Default::default(),
        instructions: "implement".into(),
        worktree_path: "/tmp/wt".into(),
        allow_shell: true,
        host_tools: Vec::new(),
        granted_tools: vec!["diff".into(), "mention".into()],
        bootstrap: agentgenome::core::protocol::primitives::AgentBootstrapBundle {
            run_id: "r1".into(),
            node_id: "r1:n1".into(),
            worker_id: "r1:n1:w1".into(),
            agent_id: "r1:n1:w1:coder".into(),
            worker_goal: "ship".into(),
            mount_branch: "feat-coder".into(),
            worktree_path: "/tmp/wt".into(),
            pod_peers: vec!["checker".into()],
            write_paths: vec!["src/**".into()],
            io_inputs: Vec::new(),
            io_outputs: vec!["out/bundle.txt".into()],
            is_merger: false,
            node_required_outputs: vec!["bundle".into()],
            memory_map: Vec::new(),
        },
        tool_endpoint: Some("http://127.0.0.1:18731".into()),
        tool_token: Some("ag-tok".into()),
    };
    let turn_in = TurnInput {
        delivery_seq: 1,
        messages: Vec::new(),
        rendered_prompt: "# Frozen Prompt\nship\n".into(),
        session_ref: Some("thr-1".into()),
    };

    let qoder = CliDriver {
        vendor: CliVendor::Qoder,
        executable: "qodercli".into(),
        model: None,
    };
    let q_launch = qoder
        .build_launch(&sample_spec, &turn_in, None, Some(&mount))
        .unwrap();
    assert!(q_launch.args.contains(&"--mcp-config".to_string()));
    assert!(q_launch.args.contains(&"--strict-mcp-config".to_string()));
    assert!(
        q_launch
            .args
            .contains(&"mcp__agentgenome_pod__*".to_string())
    );
    assert_eq!(
        q_launch
            .env
            .get("AGENTGENOME_GRANTED_TOOLS")
            .map(String::as_str),
        Some("diff,mention")
    );

    let codex = CliDriver {
        vendor: CliVendor::Codex,
        executable: "codex".into(),
        model: None,
    };
    let c_launch = codex
        .build_launch(&sample_spec, &turn_in, Some("thr-1"), Some(&mount))
        .unwrap();
    assert!(
        c_launch
            .args
            .iter()
            .any(|a| a.starts_with("mcp_servers.agentgenome_pod.command="))
    );
    assert!(c_launch.args.iter().any(|a| {
        a == r#"mcp_servers.agentgenome_pod.env.AGENTGENOME_ENDPOINT="http://127.0.0.1:18731""#
    }));
    assert!(c_launch.args.contains(&"resume".to_string()));
    assert!(
        c_launch
            .args
            .contains(&"--dangerously-bypass-approvals-and-sandbox".to_string())
    );
    assert!(c_launch.args.contains(&"--skip-git-repo-check".to_string()));
    assert_eq!(c_launch.args.last().map(String::as_str), Some("-"));
    assert_eq!(c_launch.stdin_payload, "# Frozen Prompt\nship\n");

    let mut parsed = Vec::new();
    for line in [
        r#"{"type":"system","subtype":"init","session_id":"s-99"}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu-1","name":"mcp__agentgenome_pod__diff"},{"type":"text","text":"checked diff"}]}}"#,
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-1","is_error":false}]}}"#,
        r#"{"type":"result","subtype":"success","result":"done","usage":{"input_tokens":120,"output_tokens":30}}"#,
    ] {
        parsed.extend(qoder.parse_event_lines(line));
    }
    let (obs, _) = fold_events(&parsed, false, false, None, None, None);
    assert_eq!(obs.phase, AgentPhase::Idle);
    assert_eq!(obs.session_ref.as_deref(), Some("s-99"));
    assert_eq!(obs.usage.tool_calls, Some(1));
    assert_eq!(obs.usage.tokens, Some(150));

    // 3. End-to-end HTTP roundtrip: `agent-mcp` `merge` with workspace-relative `output_files` seals Run!
    let dir = TempDir::new().unwrap();
    let mock = Arc::new(MockRuntime::default());
    let mut extra: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
    extra.insert("mock".into(), Arc::clone(&mock) as Arc<dyn AgentRuntime>);
    let sys = launch_system(BootstrapConfig {
        data_dir: dir.path().join("data"),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        publisher_token: "pub-tok".into(),
        extra_runtimes: extra,
    })
    .await
    .unwrap();

    let client = CoreClient::new(&sys.server.endpoint, "pub-tok", Duration::from_secs(5)).unwrap();
    // Single-agent Pod mounted directly on `main` (matches `examples/create-sop` mergers):
    // uncommitted `out/bundle.txt` on `main` + `agent-mcp` `merge` must NOT fail with `HEAD_MOVED`!
    let w_tpl = single_agent_worker("merger_pod", &[], small_quota());
    let graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "mcp-merge-e2e".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 1,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "n1".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract {
                required_outputs: BTreeSet::from(["bundle".into()]),
                description: "materialize relative file via WorkspaceMaterializer".into(),
                verifier: None,
                verifier_ref: None,
            },
            start_gate: None,
            workers: vec![w_tpl],
            join_rule: JoinRule::All,
        }],
    };
    let created = client
        .create_run(graph, BTreeMap::new(), "mcp-e2e-1")
        .await
        .unwrap();
    let aid = format!("{}:n1:merger_pod:main", created.meta.id);
    wait_until(|| mock.inner.lock().unwrap().started.contains_key(&aid)).await;
    let started = mock
        .inner
        .lock()
        .unwrap()
        .started
        .get(&aid)
        .cloned()
        .expect("container started");
    let wt_path = PathBuf::from(&started.worktree_path);
    fs::create_dir_all(wt_path.join("out")).unwrap();
    fs::write(wt_path.join("out/bundle.txt"), b"materialized-payload\n").unwrap();

    let pod_env = AgentPodEnv {
        endpoint: started.tool_endpoint.unwrap(),
        token: started.tool_token.unwrap(),
        worktree: wt_path,
        mount_branch: "main".into(),
        granted_tools: BTreeSet::from(["*".into()]),
    };
    let merge_resp = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "sealed via relative output_files",
                    "output_files": { "bundle": "out/bundle.txt" },
                    "seal_pod": true
                }
            }
        }),
        &pod_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(merge_resp["result"]["isError"], false, "{merge_resp}");

    wait_until(|| {
        sys.api
            .get_run(&created.meta.id)
            .map(|r| r.status.phase.is_terminal())
            .unwrap_or(false)
    })
    .await;
    assert_eq!(
        sys.api.get_run(&created.meta.id).unwrap().status.phase,
        RunPhase::Succeeded
    );
    sys.server.shutdown();
}

async fn wait_until<F: FnMut() -> bool>(mut pred: F) {
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while std::time::Instant::now() < deadline {
        if pred() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn orthogonal_package_registry_runtime_profile_and_artifact_export_e2e() {
    use agentgenome::cli::agent_mcp::{AgentPodEnv, handle_agent_rpc};
    use agentgenome::cli::daemon::DaemonRecord;
    use agentgenome::cli::mcp::handle_rpc_message;
    use agentgenome::cli::packages::RuntimeProfile;
    use agentgenome::core::controller::LocalWorktreeMaterializer;
    use serde_json::json;

    let tmp = TempDir::new().unwrap();
    let ag_home = tmp.path().join("ag-home");
    fs::create_dir_all(&ag_home).unwrap();

    // 1. Host RuntimeProfile binds `mock` (with no forced model) for portable SOPs that omit `spec.runtime`,
    //    while pinned packages (`create-sop` with `requireExactModel: true`) keep their exact runtime!
    let prof = RuntimeProfile {
        backend: "mock".into(),
        model: None,
        reasoning_effort: None,
    };
    prof.save(&ag_home, true).unwrap();

    // 2. Build a portable `release-guard` SOP package WITHOUT `spec.runtime`, including a `⏸ startGate`!
    let pkg_src = tmp.path().join("release-guard-src");
    fs::create_dir_all(pkg_src.join("agents")).unwrap();
    fs::create_dir_all(pkg_src.join("spec")).unwrap();
    fs::create_dir_all(pkg_src.join("tests/sample")).unwrap();
    fs::write(
        pkg_src.join("genome.yaml"),
        r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata:
  name: release-guard
  alias: "Pre-Release Safety & Checksum SOP"
  version: 0.1.0
  description: "Read-only audit -> human approval gate -> verified release bundle"
spec:
  quota:
    maxProviderCalls: 10
    maxToolCalls: 20
    maxTokens: 50000
    maxWallSecs: 120
    maxDepth: 3
  maxParallelPods: 1
  io:
    inputs: [repo_manifest]
    outputs:
      release_bundle: { fromNode: pack_bundle, key: release_bundle }
  nodes:
    - id: pack_bundle
      alias: "Build Verified Release Bundle"
      dependencies: []
      startGate: "Approve audited scope before building release bundle"
      inputs:
        repo_manifest: { fromRunInput: repo_manifest }
      contract:
        description: "Verified release archive"
        requiredOutputs: [release_bundle]
        verifier: spec/verify_bundle.py
      joinRule: all
      workers:
        - id: pack_pod
          alias: "Pack & Checksum Pod"
          goal: "produce verified release_bundle"
          dependsOn: []
          quota:
            maxProviderCalls: 6
            maxToolCalls: 12
            maxTokens: 30000
            maxWallSecs: 90
            maxDepth: 2
          permissions:
            allowedTools: [merge, put_artifact]
            allowShell: false
            allowExpand: false
            allowMerge: true
          routing:
            entryAgents: [packer]
            mergers: [packer]
          agents:
            - name: packer
              alias: "Release Packer"
              ref: agents/packer.md
              mountBranch: main
"#,
    )
    .unwrap();
    fs::write(
        pkg_src.join("agents/packer.md"),
        r#"---
name: packer
alias: Release Packer
role: author
host_tools: []
primitives: [merge, put_artifact]
write_paths: ["out/release_bundle.txt"]
io:
  inputs: [inputs/repo_manifest]
  outputs: [out/release_bundle.txt]
---
Write `out/release_bundle.txt` and seal with `merge`.
"#,
    )
    .unwrap();
    fs::write(
        pkg_src.join("spec/verify_bundle.py"),
        "import pathlib, sys\np = pathlib.Path('out/release_bundle.txt')\nsys.exit(0 if p.is_file() and 'sha256-ok' in p.read_text() else 1)\n",
    )
    .unwrap();
    fs::write(pkg_src.join("tests/sample/repo_manifest.json"), b"{}\n").unwrap();

    let tar_path = tmp.path().join("release-guard.tar.gz");
    let tar_ok = std::process::Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(&tar_path)
        .arg("-C")
        .arg(&pkg_src)
        .arg(".")
        .status()
        .unwrap();
    assert!(tar_ok.success());

    // 3. Start in-process server with `MockRuntime` and attach `daemon.json` in `ag_home`
    let mock = Arc::new(MockRuntime::default());
    let mut extra: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
    extra.insert("mock".into(), Arc::clone(&mock) as Arc<dyn AgentRuntime>);
    let sys = launch_system(BootstrapConfig {
        data_dir: ag_home.join("srv"),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        publisher_token: "pub-tok".into(),
        extra_runtimes: extra,
    })
    .await
    .unwrap();
    fs::write(
        ag_home.join("daemon.json"),
        serde_json::to_string_pretty(&DaemonRecord {
            endpoint: sys.server.endpoint.clone(),
            token: "pub-tok".into(),
            pid: std::process::id(),
            data_dir: ag_home.display().to_string(),
        })
        .unwrap(),
    )
    .unwrap();

    // Simulate a completed `create-sop` Run whose `package_archive` output holds `release-guard.tar.gz`
    let client = CoreClient::new(&sys.server.endpoint, "pub-tok", Duration::from_secs(5)).unwrap();
    let gen_graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "create-sop-sim".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 1,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "emit".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract {
                required_outputs: BTreeSet::from(["package_archive".into()]),
                description: "emit tar.gz".into(),
                verifier: None,
                verifier_ref: None,
            },
            start_gate: None,
            workers: vec![single_agent_worker("builder", &[], small_quota())],
            join_rule: JoinRule::All,
        }],
    };
    let gen_run = client
        .create_run(gen_graph, BTreeMap::new(), "sim-create-sop-1")
        .await
        .unwrap();
    let builder_aid = format!("{}:emit:builder:main", gen_run.meta.id);
    wait_until(|| {
        mock.inner
            .lock()
            .unwrap()
            .started
            .contains_key(&builder_aid)
    })
    .await;
    let builder_spec = mock
        .inner
        .lock()
        .unwrap()
        .started
        .get(&builder_aid)
        .cloned()
        .unwrap();
    fs::copy(
        &tar_path,
        Path::new(&builder_spec.worktree_path).join("pkg.tar.gz"),
    )
    .unwrap();
    let seal_gen = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "emit package_archive",
                    "output_files": { "package_archive": "pkg.tar.gz" },
                    "seal_pod": true
                }
            }
        }),
        &AgentPodEnv {
            endpoint: builder_spec.tool_endpoint.unwrap(),
            token: builder_spec.tool_token.unwrap(),
            worktree: PathBuf::from(&builder_spec.worktree_path),
            mount_branch: "main".into(),
            granted_tools: BTreeSet::from(["*".into()]),
        },
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(seal_gen["result"]["isError"], false);
    wait_until(|| {
        sys.api
            .get_run(&gen_run.meta.id)
            .map(|r| r.status.phase == RunPhase::Succeeded)
            .unwrap_or(false)
    })
    .await;

    // 4. Step 1 -> `ag_install_package(from_run_id)` registers `release-guard` into `~/.agentgenome/packages/release-guard`!
    let inst_resp = handle_rpc_message(
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "ag_install_package",
                "arguments": { "from_run_id": gen_run.meta.id }
            }
        }),
        Some(&ag_home),
    )
    .await
    .unwrap();
    assert_eq!(inst_resp["result"]["isError"], false, "{inst_resp}");
    assert_eq!(
        inst_resp["result"]["structuredContent"]["package"]["name"],
        "release-guard"
    );

    // `ag_connect` discovers both `create-sop` (pinned `qoder`) and `release-guard` (portable)!
    let conn_resp = handle_rpc_message(
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "ag_connect", "arguments": {} }
        }),
        Some(&ag_home),
    )
    .await
    .unwrap();
    let pkgs = conn_resp["result"]["structuredContent"]["packages"]
        .as_array()
        .unwrap();
    assert!(
        pkgs.iter()
            .any(|p| p["name"] == "create-sop" && p["has_pinned_runtime"] == true)
    );
    assert!(
        pkgs.iter()
            .any(|p| p["name"] == "release-guard" && p["has_pinned_runtime"] == false)
    );

    // 5. Step 2 -> Invoke `ag_draft_package` BY PACKAGE NAME (`"release-guard"`) at 0 tokens!
    let draft_resp = handle_rpc_message(
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "ag_draft_package",
                "arguments": { "package": "release-guard" }
            }
        }),
        Some(&ag_home),
    )
    .await
    .unwrap();
    assert_eq!(draft_resp["result"]["isError"], false, "{draft_resp}");
    assert_eq!(draft_resp["result"]["structuredContent"]["backend"], "mock");
    assert_eq!(draft_resp["result"]["structuredContent"]["model"], "");
    let rg_run_id = draft_resp["result"]["structuredContent"]["run_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 6. Step 3 & 4 -> `ag_apply_run` pauses at `⏸ startGate`, `ag_approve_gate` unlocks, and `ag_export_outputs` writes verified deliverable!
    let manifest_file = tmp.path().join("input_manifest.json");
    fs::write(&manifest_file, b"{\"service\":\"payments\"}\n").unwrap();
    let apply_resp = handle_rpc_message(
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "ag_apply_run",
                "arguments": {
                    "run_id": rg_run_id,
                    "inputs": { "repo_manifest": manifest_file.display().to_string() }
                }
            }
        }),
        Some(&ag_home),
    )
    .await
    .unwrap();
    assert_eq!(apply_resp["result"]["isError"], false);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let node_id = format!("{rg_run_id}:pack_bundle");
    assert_eq!(
        sys.api.get_node(&node_id).unwrap().status.phase,
        NodePhase::Pending,
        "must remain paused at human startGate before approval"
    );

    let packer_aid = format!("{rg_run_id}:pack_bundle:pack_pod:packer");
    // Keep `packer` in `AgentPhase::Active` while its turn is executing (realistic CLI turn):
    mock.inner
        .lock()
        .unwrap()
        .active_agents
        .insert(packer_aid.clone());

    let gate_resp = handle_rpc_message(
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "ag_approve_gate",
                "arguments": { "run_id": rg_run_id, "node_id": node_id }
            }
        }),
        Some(&ag_home),
    )
    .await
    .unwrap();
    assert_eq!(gate_resp["result"]["isError"], false);
    wait_until(|| mock.inner.lock().unwrap().started.contains_key(&packer_aid)).await;

    let packer_spec = mock
        .inner
        .lock()
        .unwrap()
        .started
        .get(&packer_aid)
        .cloned()
        .expect("packer started after gate approval");
    assert_eq!(
        packer_spec.model, None,
        "portable SOP must not pass empty -m flag"
    );
    let packer_wt = PathBuf::from(&packer_spec.worktree_path);
    fs::create_dir_all(packer_wt.join("out")).unwrap();
    fs::write(
        packer_wt.join("out/release_bundle.txt"),
        b"bundle-v1:sha256-ok\n",
    )
    .unwrap();

    let seal_rg = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "verified release bundle",
                    "output_files": { "release_bundle": "out/release_bundle.txt" },
                    "seal_pod": true
                }
            }
        }),
        &AgentPodEnv {
            endpoint: packer_spec.tool_endpoint.unwrap(),
            token: packer_spec.tool_token.unwrap(),
            worktree: packer_wt,
            mount_branch: "main".into(),
            granted_tools: BTreeSet::from(["merge".into(), "put_artifact".into()]),
        },
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(seal_rg["result"]["isError"], false);

    // Finish container turn (`Active -> Idle`) -> sandbox passes -> `verify_bundle.py` seals Pod!
    mock.inner.lock().unwrap().active_agents.remove(&packer_aid);
    wait_until(|| {
        sys.api
            .get_run(&rg_run_id)
            .map(|r| r.status.phase.is_terminal())
            .unwrap_or(false)
    })
    .await;

    // Also verify `requireExactModel: true` rejects conflicting override or `auto` fallback!
    let conflict_ovr = handle_rpc_message(
        &json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "ag_compile_package",
                "arguments": { "package": "create-sop", "model": "other-model" }
            }
        }),
        Some(&ag_home),
    )
    .await
    .unwrap();
    assert_eq!(conflict_ovr["result"]["isError"], true);

    let out_dir = tmp.path().join("exported-dist");
    let export_resp = handle_rpc_message(
        &json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "ag_export_outputs",
                "arguments": {
                    "run_id": rg_run_id,
                    "out_dir": out_dir.display().to_string()
                }
            }
        }),
        Some(&ag_home),
    )
    .await
    .unwrap();
    assert_eq!(export_resp["result"]["isError"], false, "{export_resp}");
    assert_eq!(
        fs::read_to_string(out_dir.join("release_bundle")).unwrap(),
        "bundle-v1:sha256-ok\n"
    );

    sys.server.shutdown();
}

#[tokio::test]
async fn stateless_adapter_centralized_turn_records_tool_audit_and_simple_expand_e2e() {
    use agentgenome::cli::agent_mcp::{AgentPodEnv, handle_agent_rpc};
    use agentgenome::core::controller::LocalWorktreeMaterializer;
    use serde_json::json;

    let tmp = TempDir::new().unwrap();
    let mock = Arc::new(MockRuntime::default());
    let mut extra: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
    extra.insert("mock".into(), Arc::clone(&mock) as Arc<dyn AgentRuntime>);
    let sys = launch_system(BootstrapConfig {
        data_dir: tmp.path().join("srv"),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        publisher_token: "pub-tok".into(),
        extra_runtimes: extra,
    })
    .await
    .unwrap();
    let client = CoreClient::new(&sys.server.endpoint, "pub-tok", Duration::from_secs(5)).unwrap();

    // Root worker allows UTF-8 Chinese path `out/中文报告.md` + `out/sub/**` + `expand`, `diff`, `query_memory`, `merge`, `put_artifact`
    let mut root_tpl = single_agent_worker("lead", &[], small_quota());
    root_tpl.agents[0].mount_branch = "feat-lead".into();
    root_tpl.agents[0].write_paths = vec!["out/中文报告.md".into(), "out/sub/**".into()];
    root_tpl.agents[0].granted_tools = vec![
        "diff".into(),
        "query_memory".into(),
        "expand".into(),
        "merge".into(),
        "put_artifact".into(),
    ];

    let graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "central-state-e2e".into(),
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
                required_outputs: BTreeSet::from(["report".into()]),
                description: "centralized TurnRecord + UTF-8 path + simple expand".into(),
                verifier: None,
                verifier_ref: None,
            },
            start_gate: None,
            workers: vec![root_tpl],
            join_rule: JoinRule::All,
        }],
    };

    // Keep `lead` Active initially so we prove Spec-First `input_ref` is ALREADY in `CoreApi` mid-turn!
    let placeholder_run = client
        .create_draft_run(graph, BTreeMap::new(), "central-e2e-1")
        .await
        .unwrap();
    let rid = placeholder_run.meta.id.clone();
    let wid = format!("{rid}:solve:lead");
    let aid = format!("{wid}:main");
    mock.inner.lock().unwrap().active_agents.insert(aid.clone());

    client
        .set_run_desired(
            &rid,
            agentgenome::core::protocol::entities::DesiredRunState::Running,
            placeholder_run.meta.revision,
        )
        .await
        .unwrap();
    wait_until(|| {
        sys.api
            .get_agent(&aid)
            .map(|a| a.status.phase == AgentPhase::Active)
            .unwrap_or(false)
    })
    .await;

    // 1. Mid-turn (`Active`): `TurnRecord` #1 with `input_ref` is ALREADY persisted in `api-server`
    //    and matches the exact `stdin` bytes delivered to `MockRuntime`!
    let mid_agent = sys.api.get_agent(&aid).unwrap();
    assert_eq!(mid_agent.status.phase, AgentPhase::Active);
    assert_eq!(mid_agent.status.turns.len(), 1);
    let frozen_bytes = client
        .get_artifact(&mid_agent.status.turns[0].input_ref)
        .await
        .unwrap();
    let delivered_prompt = mock.inner.lock().unwrap().prompts[&aid][0].clone();
    assert_eq!(String::from_utf8(frozen_bytes).unwrap(), delivered_prompt);

    // 2. Write UTF-8 Chinese filename `out/中文报告.md` + invoke `diff`, `query_memory`, unauthorized `fork`,
    //    and LLM-friendly `expand` via `agent-mcp`!
    let lead_spec = mock.inner.lock().unwrap().started[&aid].clone();
    let lead_wt = PathBuf::from(&lead_spec.worktree_path);
    fs::create_dir_all(lead_wt.join("out")).unwrap();
    fs::write(lead_wt.join("out/中文报告.md"), "# 实验结论\n通过\n").unwrap();

    let lead_env = AgentPodEnv {
        endpoint: lead_spec.tool_endpoint.unwrap(),
        token: lead_spec.tool_token.unwrap(),
        worktree: lead_wt.clone(),
        mount_branch: "feat-lead".into(),
        granted_tools: BTreeSet::from([
            "diff".into(),
            "query_memory".into(),
            "expand".into(),
            "merge".into(),
            "put_artifact".into(),
        ]),
    };

    let diff_resp = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "diff", "arguments": { "head_ref": "feat-lead" } }
        }),
        &lead_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(diff_resp["result"]["isError"], false);
    assert_eq!(
        diff_resp["result"]["structuredContent"]["view"]["changed_files"],
        json!(["out/中文报告.md"])
    );

    // Unauthorized `fork` (not in `lead`'s `granted_tools`) is rejected AND audited in `CoreApi` `events`!
    let unauth_fork = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "fork", "arguments": { "branch_name": "rogue" } }
        }),
        &lead_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(unauth_fork["result"]["isError"], true);

    // `expand` attempting `write_paths` escape outside parent's sandbox is strictly rejected!
    let escape_expand = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 119,
            "method": "tools/call",
            "params": {
                "name": "expand",
                "arguments": {
                    "children": [
                        { "id": "rogue_sub", "goal": "escape", "write_paths": ["rogue.txt"] }
                    ]
                }
            }
        }),
        &lead_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(escape_expand["result"]["isError"], true);

    // Concise `expand` (`[{id, goal}]` without manual `WorkerTemplate` boilerplate!)
    let expand_resp = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "expand",
                "arguments": {
                    "children": [
                        { "id": "sub_a", "goal": "collect part A" },
                        { "id": "sub_b", "goal": "collect part B" }
                    ]
                }
            }
        }),
        &lead_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(expand_resp["result"]["isError"], false, "{expand_resp}");

    // Finish `lead`'s Turn 1 (`Active -> Idle`): UTF-8 sandbox passes, `events_ref` is stored in `CoreApi`,
    // and `Scheduler` spawns `sub_a` + `sub_b`!
    mock.inner.lock().unwrap().active_agents.remove(&aid);
    let sub_a_aid = format!("{wid}:sub:sub_a:main");
    let sub_b_aid = format!("{wid}:sub:sub_b:main");
    wait_until(|| {
        let st = mock.inner.lock().unwrap();
        st.started.contains_key(&sub_a_aid) && st.started.contains_key(&sub_b_aid)
    })
    .await;

    // Seal both expanded children inside inherited `out/sub/**` -> parent `lead` resumes on Turn 2 (`turns.len() == 2`!)
    for (sub_aid, key) in [(&sub_a_aid, "part_a"), (&sub_b_aid, "part_b")] {
        let s_spec = mock.inner.lock().unwrap().started[sub_aid].clone();
        let s_wt = PathBuf::from(&s_spec.worktree_path);
        let rel = format!("out/sub/{key}");
        fs::create_dir_all(s_wt.join("out/sub")).unwrap();
        fs::write(s_wt.join(&rel), b"ok\n").unwrap();
        let s_merge = handle_agent_rpc(
            &json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {
                    "name": "merge",
                    "arguments": {
                        "summary": "child done",
                        "output_files": { key: rel },
                        "seal_pod": true
                    }
                }
            }),
            &AgentPodEnv {
                endpoint: s_spec.tool_endpoint.unwrap(),
                token: s_spec.tool_token.unwrap(),
                worktree: s_wt,
                mount_branch: "main".into(),
                granted_tools: BTreeSet::from(["merge".into(), "put_artifact".into()]),
            },
            &LocalWorktreeMaterializer,
        )
        .await
        .unwrap();
        assert_eq!(s_merge["result"]["isError"], false);
    }

    wait_until(|| {
        sys.api
            .get_agent(&aid)
            .map(|a| a.status.turns.len() == 2 && a.status.phase == AgentPhase::Idle)
            .unwrap_or(false)
    })
    .await;

    // Verify multi-turn history (`Turn 1` + `Turn 2`), accumulated usage (`200` tokens), `Trace` previews, and full tool audit log!
    let lead_after_join = sys.api.get_agent(&aid).unwrap();
    assert_eq!(lead_after_join.status.turns.len(), 2);
    assert!(lead_after_join.status.turns[0].events_ref.is_some());
    assert!(lead_after_join.status.turns[1].events_ref.is_some());
    assert_eq!(lead_after_join.status.usage.tokens, Some(200));

    let live = sys.trace.live_metrics(&rid).unwrap();
    let lead_row = live
        .workers
        .iter()
        .find(|w| w.worker_id == wid)
        .unwrap()
        .agents
        .iter()
        .find(|a| a.agent_id == aid)
        .unwrap();
    assert_eq!(lead_row.turns.len(), 2);
    assert!(lead_row.turns[0].input_preview.is_some());
    assert!(lead_row.turns[0].events_preview.is_some());

    let events = sys.api.watch_events(Some(&rid), 0, 500).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "agent_tool_called" && e.summary.starts_with("diff(")),
        "expected read-only diff call in central events log"
    );
    assert!(
        events
            .iter()
            .any(|e| e.kind == "agent_tool_rejected" && e.summary.starts_with("fork(")),
        "expected unauthorized fork attempt in central events log"
    );

    // Finally seal `lead` with the UTF-8 Chinese report -> Run `Succeeded`!
    let final_merge = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 30,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "final report",
                    "output_files": { "report": "out/中文报告.md" },
                    "seal_pod": true
                }
            }
        }),
        &lead_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(final_merge["result"]["isError"], false, "{final_merge}");
    wait_until(|| {
        sys.api
            .get_run(&rid)
            .map(|r| r.status.phase == RunPhase::Succeeded)
            .unwrap_or(false)
    })
    .await;

    sys.server.shutdown();
}

#[tokio::test]
async fn large_binary_artifacts_wall_timeouts_post_verify_outputs_and_event_tail_e2e() {
    use agentgenome::cli::agent_mcp::{AgentPodEnv, handle_agent_rpc};
    use agentgenome::core::controller::LocalWorktreeMaterializer;
    use base64::Engine as _;
    use serde_json::json;

    let tmp = TempDir::new().unwrap();
    let mock = Arc::new(MockRuntime::default());
    let mut extra: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
    extra.insert("mock".into(), Arc::clone(&mock) as Arc<dyn AgentRuntime>);
    let sys = launch_system(BootstrapConfig {
        data_dir: tmp.path().join("srv"),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        publisher_token: "pub-tok".into(),
        extra_runtimes: extra,
    })
    .await
    .unwrap();
    let client = CoreClient::new(&sys.server.endpoint, "pub-tok", Duration::from_secs(15)).unwrap();

    // 1. ISSUE-HTTP-04: 3.2 MB binary artifact upload & download (>2 MiB old Axum default limit!)
    //     PLUS legacy `application/json` Base64 backwards-compatibility check!
    let large_payload: Vec<u8> = (0..3_200_000usize).map(|i| (i % 251) as u8).collect();
    let large_ref = client
        .put_artifact(
            &large_payload,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        )
        .await
        .unwrap();
    assert_eq!(large_ref.size, 3_200_000);
    let roundtrip = client.get_artifact(&large_ref).await.unwrap();
    assert_eq!(roundtrip, large_payload);

    let json_doc = br#"{"media_type":"user-field","hello":"world"}"#;
    let json_ref = client
        .put_artifact(json_doc, "application/json")
        .await
        .unwrap();
    assert_eq!(client.get_artifact(&json_ref).await.unwrap(), json_doc);

    let raw_http = reqwest::Client::builder().no_proxy().build().unwrap();
    let legacy_json_resp: agentgenome::core::protocol::model::ArtifactRef = raw_http
        .post(format!("{}/v1/artifacts", sys.server.endpoint))
        .header("Authorization", "Bearer pub-tok")
        .json(&json!({
            "media_type": "text/plain",
            "content_base64": base64::engine::general_purpose::STANDARD.encode(b"legacy-json-ok")
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        client.get_artifact(&legacy_json_resp).await.unwrap(),
        b"legacy-json-ok"
    );

    // 2. ISSUE-CONC-03 (Part A): Container `max_wall_secs` timeout kills stuck `Active` agent & fails Pod!
    let tight_wall_quota = Quota {
        max_provider_calls: 10,
        max_tool_calls: 20,
        max_tokens: 50_000,
        max_wall_secs: 1,
        max_depth: 1,
    };
    let stuck_tpl = single_agent_worker("stuck_pod", &[], tight_wall_quota);
    let stuck_graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "wall-timeout-test".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 1,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "n1".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract::default(),
            start_gate: None,
            workers: vec![stuck_tpl],
            join_rule: JoinRule::All,
        }],
    };
    let draft_stuck = client
        .create_draft_run(stuck_graph, BTreeMap::new(), "wall-to-1")
        .await
        .unwrap();
    let stuck_rid = draft_stuck.meta.id.clone();
    let stuck_aid = format!("{stuck_rid}:n1:stuck_pod:main");
    mock.inner
        .lock()
        .unwrap()
        .active_agents
        .insert(stuck_aid.clone());
    client
        .set_run_desired(
            &stuck_rid,
            agentgenome::core::protocol::entities::DesiredRunState::Running,
            draft_stuck.meta.revision,
        )
        .await
        .unwrap();
    wait_until(|| {
        sys.api
            .get_run(&stuck_rid)
            .map(|r| r.status.phase == RunPhase::Failed)
            .unwrap_or(false)
    })
    .await;
    let timed_out_agent = sys.api.get_agent(&stuck_aid).unwrap();
    assert_eq!(timed_out_agent.status.phase, AgentPhase::Failed);
    assert!(
        timed_out_agent
            .status
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("wall_time quota exceeded (1s)")
    );
    assert!(mock.inner.lock().unwrap().stopped.contains(&stuck_aid));

    // 3. ISSUE-CONC-03 (Part B): Hanging `verify_*.py` is killed on timeout without wedging `PodController`!
    let pub_actor = Actor::publisher("user");
    let hang_vfy = sys
        .api
        .put_artifact(
            &pub_actor,
            b"import time\nwhile True:\n    time.sleep(0.05)\n",
            "text/x-python",
        )
        .unwrap();
    let mut hang_tpl = single_agent_worker("hang_vfy_pod", &[], tight_wall_quota);
    hang_tpl
        .mounts
        .insert(".genome/spec/verify_hang.py".into(), hang_vfy);
    let hang_graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "vfy-timeout-test".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 1,
        output_bindings: BTreeMap::new(),
        nodes: vec![NodeDefinition {
            name: "n1".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract {
                required_outputs: BTreeSet::from(["out".into()]),
                description: "verifier hangs".into(),
                verifier: Some("spec/verify_hang.py".into()),
                verifier_ref: None,
            },
            start_gate: None,
            workers: vec![hang_tpl],
            join_rule: JoinRule::All,
        }],
    };
    let hang_run = client
        .create_run(hang_graph, BTreeMap::new(), "vfy-hang-1")
        .await
        .unwrap();
    let hang_wid = format!("{}:n1:hang_vfy_pod", hang_run.meta.id);
    let hang_aid = format!("{hang_wid}:main");
    wait_until(|| mock.inner.lock().unwrap().started.contains_key(&hang_aid)).await;
    let hang_spec = mock.inner.lock().unwrap().started[&hang_aid].clone();
    let hang_wt = PathBuf::from(&hang_spec.worktree_path);
    fs::write(hang_wt.join("out.txt"), b"x\n").unwrap();
    let _ = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "triggers hanging verifier",
                    "output_files": { "out": "out.txt" },
                    "seal_pod": true
                }
            }
        }),
        &AgentPodEnv {
            endpoint: hang_spec.tool_endpoint.unwrap(),
            token: hang_spec.tool_token.unwrap(),
            worktree: hang_wt,
            mount_branch: "main".into(),
            granted_tools: BTreeSet::from(["merge".into()]),
        },
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    wait_until(|| {
        sys.api
            .get_worker(&hang_wid)
            .map(|w| w.status.conflict_seq >= 1)
            .unwrap_or(false)
    })
    .await;
    let hang_w = sys.api.get_worker(&hang_wid).unwrap();
    assert!(
        hang_w.status.merge_conflicts[0].conflicting_paths[0].contains("timed out after 1s"),
        "expected verifier timeout conflict, got: {:?}",
        hang_w.status.merge_conflicts
    );

    // 4. Post-Verify Output Materialization (TOCTOU fix: version A at merge call -> version B at turn end -> exports B!)
    //    AND >200 event tail window in `TraceService::project_run`!
    let strict_vfy = sys
        .api
        .put_artifact(
            &pub_actor,
            b"import pathlib, sys\np = pathlib.Path(sys.argv[1]) / 'out/bundle.txt'\nif 'sha256-ok' not in p.read_text():\n    sys.exit('missing sha256-ok')\n",
            "text/x-python",
        )
        .unwrap();
    let mut toctou_tpl = single_agent_worker("toctou_pod", &[], small_quota());
    toctou_tpl.agents[0].mount_branch = "feat-author".into();
    toctou_tpl.agents[0].io_outputs = vec!["out/bundle.txt".into()];
    toctou_tpl
        .mounts
        .insert(".genome/spec/verify_bundle.py".into(), strict_vfy);
    let toctou_graph = GraphDefinition {
        edges: Vec::new(),
        images: Vec::new(),
        layers: BTreeMap::new(),
        name: "post-verify-outputs".into(),
        alias: None,
        description: String::new(),
        quota: Quota::default(),
        max_parallel_pods: 1,
        output_bindings: BTreeMap::from([(
            "final_bundle".into(),
            agentgenome::core::protocol::entities::OutputBinding {
                from_node: "n1".into(),
                key: "bundle".into(),
            },
        )]),
        nodes: vec![NodeDefinition {
            name: "n1".into(),
            alias: None,
            dependencies: Vec::new(),
            inputs: BTreeMap::new(),
            contract: StepContract {
                required_outputs: BTreeSet::from(["bundle".into()]),
                description: "must publish verified version B, never pre-merge version A".into(),
                verifier: Some("spec/verify_bundle.py".into()),
                verifier_ref: None,
            },
            start_gate: None,
            workers: vec![toctou_tpl],
            join_rule: JoinRule::All,
        }],
    };
    let draft_toctou = client
        .create_draft_run(toctou_graph, BTreeMap::new(), "toctou-1")
        .await
        .unwrap();
    let toctou_rid = draft_toctou.meta.id.clone();
    let toctou_wid = format!("{toctou_rid}:n1:toctou_pod");
    let toctou_aid = format!("{toctou_wid}:main");
    mock.inner
        .lock()
        .unwrap()
        .active_agents
        .insert(toctou_aid.clone());
    client
        .set_run_desired(
            &toctou_rid,
            agentgenome::core::protocol::entities::DesiredRunState::Running,
            draft_toctou.meta.revision,
        )
        .await
        .unwrap();
    wait_until(|| {
        sys.api
            .get_agent(&toctou_aid)
            .map(|a| a.status.phase == AgentPhase::Active)
            .unwrap_or(false)
    })
    .await;

    let t_spec = mock.inner.lock().unwrap().started[&toctou_aid].clone();
    let t_wt = PathBuf::from(&t_spec.worktree_path);
    fs::create_dir_all(t_wt.join("out")).unwrap();
    let t_env = AgentPodEnv {
        endpoint: t_spec.tool_endpoint.unwrap(),
        token: t_spec.tool_token.unwrap(),
        worktree: t_wt.clone(),
        mount_branch: "feat-author".into(),
        granted_tools: BTreeSet::from(["merge".into(), "put_artifact".into()]),
    };

    // 4a. Stale `put_artifact` (A) + `merge(outputs: {bundle: stale_ref})` while workspace has verified (B)
    //     MUST be rejected because `stale_ref` does not match verified `io_outputs` (`out/bundle.txt`)!
    let stale_ref = client
        .put_artifact(b"version-A-stale\n", "text/plain")
        .await
        .unwrap();
    fs::write(t_wt.join("out/bundle.txt"), b"version-B-sha256-ok\n").unwrap();
    let spoof_resp = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "spoofed stale outputs ref",
                    "outputs": { "bundle": stale_ref },
                    "seal_pod": true
                }
            }
        }),
        &t_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(spoof_resp["result"]["isError"], false);
    mock.inner.lock().unwrap().active_agents.remove(&toctou_aid);
    wait_until(|| {
        sys.api
            .get_worker(&toctou_wid)
            .map(|w| w.status.conflict_seq >= 1)
            .unwrap_or(false)
    })
    .await;
    assert_ne!(
        sys.api.get_run(&toctou_rid).unwrap().status.phase,
        RunPhase::Succeeded,
        "stale pre-uploaded ArtifactRef must NOT seal Pod when io_outputs has different verified bytes"
    );

    // 4b. Now on Turn 2 (`Active`), write version A first, call `merge(output_files=...)` mid-turn,
    //     then overwrite with verified version B before turn ends -> publishes B!
    mock.inner
        .lock()
        .unwrap()
        .active_agents
        .insert(toctou_aid.clone());
    wait_until(|| {
        sys.api
            .get_agent(&toctou_aid)
            .map(|a| a.status.phase == AgentPhase::Active && a.status.turns.len() >= 2)
            .unwrap_or(false)
    })
    .await;
    fs::write(t_wt.join("out/bundle.txt"), b"version-A-stale\n").unwrap();
    let m_resp = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "submitted mid-turn",
                    "output_files": { "bundle": "out/bundle.txt" },
                    "seal_pod": true
                }
            }
        }),
        &t_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(m_resp["result"]["isError"], false);

    // Before turn ends, overwrite `out/bundle.txt` with verified version B (`sha256-ok`)!
    fs::write(t_wt.join("out/bundle.txt"), b"version-B-sha256-ok\n").unwrap();
    mock.inner.lock().unwrap().active_agents.remove(&toctou_aid);
    wait_until(|| {
        sys.api
            .get_run(&toctou_rid)
            .map(|r| r.status.phase == RunPhase::Succeeded)
            .unwrap_or(false)
    })
    .await;

    let done_run = sys.api.get_run(&toctou_rid).unwrap();
    let published_bytes = client
        .get_artifact(&done_run.status.outputs["final_bundle"])
        .await
        .unwrap();
    assert_eq!(
        published_bytes, b"version-B-sha256-ok\n",
        "published Run output MUST equal verified workspace bytes B, never stale pre-merge bytes A"
    );

    // Emit >200 events and verify `TraceService::project_run` returns the LATEST 200 events (including #210)!
    for idx in 1..=210 {
        sys.api
            .record_tool_audit(
                &toctou_rid,
                None,
                Some(&toctou_wid),
                Some(&toctou_aid),
                "agent_tool_called",
                &format!("tail-marker-{idx}"),
            )
            .unwrap();
    }
    let proj = sys.trace.project_run(&toctou_rid).unwrap();
    assert_eq!(proj.recent_events.len(), 200);
    assert_eq!(
        proj.recent_events.last().map(|e| e.summary.as_str()),
        Some("tail-marker-210")
    );

    sys.server.shutdown();
}

#[tokio::test]
async fn verifier_trust_boundary_stateless_turns_codex_isolation_and_cached_usage_e2e() {
    use agentgenome::adapter::{
        codex_disables_shell, codex_needs_readonly_fs_mcp, materialize_sanitized_codex_home,
    };
    use agentgenome::cli::agent_mcp::{AgentPodEnv, filtered_tool_schemas, handle_agent_rpc};
    use agentgenome::core::controller::LocalWorktreeMaterializer;
    use agentgenome::core::protocol::compiler::compile_package_with_effort;
    use agentgenome::core::protocol::entities::{DesiredRunState, SessionMode};
    use serde_json::json;

    let tmp = TempDir::new().unwrap();

    // 1. R2: Sanitized CODEX_HOME strips host AGENTS.md, skills/, plugins/, rules/, [mcp_servers*],
    //        [plugins*], [hooks*], and ambient model_reasoning_effort while preserving auth.json
    //        and custom [model_providers.*] endpoints!
    let polluted_codex = tmp.path().join("polluted-codex");
    fs::create_dir_all(polluted_codex.join("skills/leak-skill")).unwrap();
    fs::create_dir_all(polluted_codex.join("plugins/basic-memory")).unwrap();
    fs::create_dir_all(polluted_codex.join("rules")).unwrap();
    fs::write(polluted_codex.join("AGENTS.md"), "# HOST LEAK RULES\n").unwrap();
    fs::write(polluted_codex.join("auth.json"), "{\"token\":\"ok\"}\n").unwrap();
    fs::write(
        polluted_codex.join("models_cache.json"),
        "{\"models\":[]}\n",
    )
    .unwrap();
    fs::write(
        polluted_codex.join("config.toml"),
        r#"model = "host-default-model"
model_reasoning_effort = "high"
model_provider = "custom_lab" # inline comment on top key

[model_providers.custom_lab] # inline comment on kept table
name = "Custom Lab"
base_url = "https://lab.example/v1"
env_key = "LAB_API_KEY"

[mcp_servers.agentgenome] # inline comment must NOT defeat stripping!
command = "/usr/local/bin/agentgenome"
args = ["mcp"]

[[model_providers]] # array-of-tables must NOT be confused with [model_providers]
bogus = "drop-me"

[plugins."codex@basic-memory"]
enabled = true

[hooks.state."codex@basic-memory:session_start"]
trusted_hash = "abc"
"#,
    )
    .unwrap();

    let clean_codex = tmp.path().join("clean-codex");
    materialize_sanitized_codex_home(Some(&polluted_codex), &clean_codex).unwrap();
    assert!(!clean_codex.join("AGENTS.md").exists());
    assert!(!clean_codex.join("skills").exists());
    assert!(!clean_codex.join("plugins").exists());
    assert!(!clean_codex.join("rules").exists());
    assert!(clean_codex.join("auth.json").exists());
    assert!(clean_codex.join("models_cache.json").exists());
    let sanitized_toml = fs::read_to_string(clean_codex.join("config.toml")).unwrap();
    assert!(sanitized_toml.contains("model_provider = \"custom_lab\""));
    assert!(sanitized_toml.contains("[model_providers.custom_lab]"));
    assert!(sanitized_toml.contains("base_url = \"https://lab.example/v1\""));
    assert!(!sanitized_toml.contains("mcp_servers"));
    assert!(!sanitized_toml.contains("drop-me"));
    assert!(!sanitized_toml.contains("basic-memory"));
    assert!(!sanitized_toml.contains("model_reasoning_effort"));
    assert!(!sanitized_toml.contains("host-default-model"));

    // 2. R2 + R3: Codex CLI flags for stateless + reasoning_effort + read-only host_tools,
    //             plus worktree-jailed read_worktree_file / list_worktree_files MCP tools!
    let ro_wt = tmp.path().join("ro-wt");
    fs::create_dir_all(ro_wt.join("inputs")).unwrap();
    fs::write(ro_wt.join("inputs/spec.txt"), "hello-ro\n").unwrap();
    fs::write(tmp.path().join("outside-secret.txt"), "top-secret\n").unwrap();

    let ro_spec = ContainerStartSpec {
        run_id: "r-ro".into(),
        node_id: "r-ro:n1".into(),
        worker_id: "r-ro:n1:w1".into(),
        agent_id: "r-ro:n1:w1:auditor".into(),
        agent_ref: "agent:auditor".into(),
        model: Some("gpt-6.1-sol".into()),
        reasoning_effort: Some("low".into()),
        session_mode: SessionMode::Stateless,
        instructions: "audit only".into(),
        worktree_path: ro_wt.display().to_string(),
        allow_shell: false,
        host_tools: vec!["Read".into(), "Grep".into()],
        granted_tools: vec!["diff".into()],
        bootstrap: agentgenome::core::protocol::primitives::AgentBootstrapBundle {
            run_id: "r-ro".into(),
            node_id: "r-ro:n1".into(),
            worker_id: "r-ro:n1:w1".into(),
            agent_id: "r-ro:n1:w1:auditor".into(),
            worker_goal: "audit".into(),
            mount_branch: "main".into(),
            worktree_path: ro_wt.display().to_string(),
            pod_peers: Vec::new(),
            write_paths: Vec::new(),
            io_inputs: vec!["inputs/spec.txt".into()],
            io_outputs: Vec::new(),
            is_merger: false,
            node_required_outputs: Vec::new(),
            memory_map: Vec::new(),
        },
        tool_endpoint: Some("http://127.0.0.1:18731".into()),
        tool_token: Some("tok".into()),
    };
    assert!(codex_disables_shell(&ro_spec));
    assert!(codex_needs_readonly_fs_mcp(&ro_spec));

    let codex_drv = CliDriver {
        vendor: CliVendor::Codex,
        executable: "codex".into(),
        model: None,
    };
    let ro_turn = TurnInput {
        delivery_seq: 1,
        messages: Vec::new(),
        rendered_prompt: "audit".into(),
        session_ref: None,
    };
    let ro_launch = codex_drv
        .build_launch(&ro_spec, &ro_turn, None, None)
        .unwrap();
    assert!(
        ro_launch
            .args
            .contains(&"model_reasoning_effort=\"low\"".to_string())
    );
    assert!(ro_launch.args.contains(&"--ephemeral".to_string()));
    assert!(ro_launch.args.contains(&"--ignore-rules".to_string()));
    assert!(ro_launch.args.contains(&"shell_tool".to_string()));
    assert!(ro_launch.args.contains(&"unified_exec".to_string()));
    assert!(!ro_launch.args.contains(&"resume".to_string()));

    // Verify Resumable mode omits `--ephemeral` on Turn 1 so session persists for Turn 2 `resume`
    let mut resumable_spec = ro_spec.clone();
    resumable_spec.session_mode = SessionMode::Resumable;
    let res_t1 = codex_drv
        .build_launch(&resumable_spec, &ro_turn, None, None)
        .unwrap();
    assert!(!res_t1.args.contains(&"--ephemeral".to_string()));
    let res_t2 = codex_drv
        .build_launch(&resumable_spec, &ro_turn, Some("sess-42"), None)
        .unwrap();
    let ignore_idx = res_t2
        .args
        .iter()
        .position(|a| a == "--ignore-rules")
        .unwrap();
    let resume_idx = res_t2.args.iter().position(|a| a == "resume").unwrap();
    assert!(
        ignore_idx < resume_idx,
        "--ignore-rules must precede `resume` subcommand"
    );
    assert!(res_t2.args.contains(&"sess-42".to_string()));

    // Verify jailed `read_worktree_file` & `list_worktree_files` allow inside worktree and block `../`
    let ro_env = AgentPodEnv {
        endpoint: "http://127.0.0.1:9".into(),
        token: "tok".into(),
        worktree: ro_wt.clone(),
        mount_branch: "main".into(),
        granted_tools: BTreeSet::from([
            "diff".into(),
            "read_worktree_file".into(),
            "list_worktree_files".into(),
        ]),
    };
    let tool_names: Vec<String> = filtered_tool_schemas(&ro_env)
        .into_iter()
        .filter_map(|v| v.get("name").and_then(|s| s.as_str()).map(str::to_owned))
        .collect();
    assert!(tool_names.contains(&"read_worktree_file".to_string()));
    assert!(tool_names.contains(&"list_worktree_files".to_string()));

    let ok_read = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "read_worktree_file",
                "arguments": { "path": "inputs/spec.txt" }
            }
        }),
        &ro_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(ok_read["result"]["isError"], false);
    assert_eq!(
        ok_read["result"]["structuredContent"]["content"],
        "hello-ro\n"
    );

    let escape_read = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "read_worktree_file",
                "arguments": { "path": "../outside-secret.txt" }
            }
        }),
        &ro_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(escape_read["result"]["isError"], true);

    // Block `.git` metadata exposure and intra-worktree symlink loops (`sub/loop -> ..`)!
    fs::write(ro_wt.join(".git"), "gitdir: /host/internal/pods/gitdir\n").unwrap();
    #[cfg(unix)]
    {
        fs::create_dir_all(ro_wt.join("sub")).unwrap();
        std::os::unix::fs::symlink("..", ro_wt.join("sub/loop")).unwrap();
    }
    let git_read = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "read_worktree_file",
                "arguments": { "path": ".git" }
            }
        }),
        &ro_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(git_read["result"]["isError"], true);
    let listed = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "list_worktree_files",
                "arguments": {}
            }
        }),
        &ro_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(listed["result"]["isError"], false);
    assert_eq!(
        listed["result"]["structuredContent"]["files"],
        json!(["inputs/spec.txt"])
    );

    // Also verify Claude/Qoder `cache_read_input_tokens` normalizes `input_tokens >= cached_input_tokens`!
    let claude_line = r#"{"type":"result","usage":{"input_tokens":500,"cache_read_input_tokens":4000,"cache_creation_input_tokens":200,"output_tokens":300}}"#;
    let cl_events = codex_drv.parse_event_lines(claude_line);
    let (cl_obs, _) = fold_events(&cl_events, false, false, None, None, None);
    assert_eq!(cl_obs.usage.input_tokens, Some(4_700));
    assert_eq!(cl_obs.usage.cached_input_tokens, Some(4_000));
    assert_eq!(cl_obs.usage.uncached_input_tokens(), Some(700));
    assert_eq!(cl_obs.usage.output_tokens, Some(300));
    assert_eq!(cl_obs.usage.tokens, Some(5_000));

    // 3. R4: Structured cached vs. uncached vs. reasoning token accounting from real Codex JSONL
    let codex_jsonl = [
        r#"{"type":"thread.started","thread_id":"thr-stateless-1"}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":372978,"cached_input_tokens":295552,"output_tokens":1094,"reasoning_output_tokens":8}}"#,
    ];
    let mut c_events = Vec::new();
    for line in codex_jsonl {
        c_events.extend(codex_drv.parse_event_lines(line));
    }
    let (c_obs, _) = fold_events(&c_events, false, false, None, None, None);
    assert_eq!(c_obs.usage.provider_calls, Some(1));
    assert_eq!(c_obs.usage.tokens, Some(374_072));
    assert_eq!(c_obs.usage.input_tokens, Some(372_978));
    assert_eq!(c_obs.usage.cached_input_tokens, Some(295_552));
    assert_eq!(c_obs.usage.uncached_input_tokens(), Some(77_426));
    assert_eq!(c_obs.usage.output_tokens, Some(1_094));
    assert_eq!(c_obs.usage.reasoning_tokens, Some(8));

    // 4. R5 + R1 E2E: Compiled SOP package executes `verifier_ref` OUTSIDE Agent's readable worktree,
    //    keeps verifier preview visible in `/trace/live`, and runs Turn 2 repair statelessly (`session_ref == None`)
    //    with `# Current Worktree Changes` + clipped `VERIFIER_FAILED` feedback!
    let pkg_dir = tmp.path().join("isolated-verifier-pkg");
    fs::create_dir_all(pkg_dir.join("agents")).unwrap();
    fs::create_dir_all(pkg_dir.join("spec")).unwrap();
    fs::create_dir_all(pkg_dir.join("tests/case1")).unwrap();
    fs::write(pkg_dir.join("tests/case1/task.txt"), "go\n").unwrap();
    fs::write(
        pkg_dir.join("genome.yaml"),
        r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata:
  name: verifier-isolation-sop
  version: 0.1.0
  description: "Proves verifier is hidden from Agent worktree and Turn 2 repairs statelessly"
spec:
  quota:
    maxProviderCalls: 10
    maxToolCalls: 20
    maxTokens: 50000
    maxWallSecs: 60
    maxDepth: 2
  maxParallelPods: 1
  io:
    inputs: [task]
    outputs:
      plan: { fromNode: solve_plan, key: plan }
  nodes:
    - id: solve_plan
      inputs:
        task: { fromRunInput: task }
      contract:
        description: "Verified travel plan"
        requiredOutputs: [plan]
        verifier: spec/verify_secret_judge.py
      joinRule: all
      workers:
        - id: solver_pod
          goal: "write valid out/plan.txt"
          quota:
            maxProviderCalls: 6
            maxToolCalls: 12
            maxTokens: 30000
            maxWallSecs: 30
            maxDepth: 1
          permissions:
            allowedTools: [merge]
            allowShell: true
            allowExpand: false
            allowMerge: true
          routing:
            entryAgents: [solver]
            mergers: [solver]
          agents:
            - name: solver
              ref: agents/solver.md
              mountBranch: feat-solver
"#,
    )
    .unwrap();
    fs::write(
        pkg_dir.join("agents/solver.md"),
        r#"---
name: solver
role: author
host_tools: [Read, Write, Bash]
primitives: [merge]
write_paths: ["out/plan.txt"]
io:
  inputs: [inputs/task]
  outputs: [out/plan.txt]
---
Solve `out/plan.txt` and call `merge` with `seal_pod: true`.
"#,
    )
    .unwrap();
    // Secret judge checks a token that the Agent must NOT be able to `cat` from `.genome/spec/`!
    // Also emits >4500 chars on failure to verify clean 4000-char feedback clipping.
    fs::write(
        pkg_dir.join("spec/verify_secret_judge.py"),
        r#"import pathlib, sys
root = pathlib.Path(sys.argv[1])
assert not (root / ".genome" / "spec" / "verify_secret_judge.py").exists(), "LEAKED INTO WORKTREE"
txt = (root / "out" / "plan.txt").read_text()
if "VALID_CLOCK_ORDER" not in txt:
    noise = "X" * 4500
    sys.exit(f"missing VALID_CLOCK_ORDER | {noise} | END_MARKER")
"#,
    )
    .unwrap();

    let compiled =
        compile_package_with_effort(&pkg_dir, Some("mock"), Some("gpt-6.2-astra"), Some("ultra"))
            .unwrap();
    assert_eq!(compiled.reasoning_effort.as_deref(), Some("ultra"));
    assert!(compiled.graph.nodes[0].contract.verifier_ref.is_some());
    assert!(
        !compiled.graph.nodes[0].workers[0]
            .mounts
            .contains_key(".genome/spec/verify_secret_judge.py"),
        "verifier must NEVER be mounted into WorkerTemplate.mounts"
    );

    let mock = Arc::new(MockRuntime::default());
    let mut extra: BTreeMap<String, Arc<dyn AgentRuntime>> = BTreeMap::new();
    extra.insert("mock".into(), Arc::clone(&mock) as Arc<dyn AgentRuntime>);
    let sys = launch_system(BootstrapConfig {
        data_dir: tmp.path().join("srv"),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        publisher_token: "pub-tok".into(),
        extra_runtimes: extra,
    })
    .await
    .unwrap();
    let client = CoreClient::new(&sys.server.endpoint, "pub-tok", Duration::from_secs(5)).unwrap();
    for (_, bytes) in &compiled.blobs {
        client
            .put_artifact(bytes, "application/octet-stream")
            .await
            .unwrap();
    }
    let task_art = client.put_artifact(b"go\n", "text/plain").await.unwrap();
    let draft = client
        .create_draft_run(
            compiled.graph,
            BTreeMap::from([("task".into(), task_art)]),
            "r5-r1-e2e",
        )
        .await
        .unwrap();
    let rid = draft.meta.id.clone();
    let wid = format!("{rid}:solve_plan:solver_pod");
    let aid = format!("{wid}:solver");

    // Human `/trace/live` projection MUST still preview `[control-plane]/spec/verify_secret_judge.py`!
    let draft_live = sys.trace.live_metrics(&rid).unwrap();
    assert!(
        draft_live.workers[0].mounts.is_empty(),
        "Pod worktree mounts list must be empty"
    );
    assert!(
        draft_live.workers[0].mount_files.iter().any(|mf| {
            mf.path == "[control-plane]/spec/verify_secret_judge.py"
                && mf
                    .preview
                    .as_deref()
                    .is_some_and(|p| p.contains("VALID_CLOCK_ORDER"))
        }),
        "Human Inspector in /trace/live must still preview control-plane verifier source"
    );

    // Start Run -> Turn 1 writes invalid plan -> Verifier runs outside worktree, rejects, unlinks temp file!
    mock.inner.lock().unwrap().active_agents.insert(aid.clone());
    client
        .set_run_desired(&rid, DesiredRunState::Running, draft.meta.revision)
        .await
        .unwrap();
    wait_until(|| {
        sys.api
            .get_agent(&aid)
            .map(|a| a.status.phase == AgentPhase::Active)
            .unwrap_or(false)
    })
    .await;

    let started = mock.inner.lock().unwrap().started[&aid].clone();
    assert_eq!(started.reasoning_effort.as_deref(), Some("ultra"));
    assert_eq!(started.session_mode, SessionMode::Stateless);
    let wt_path = PathBuf::from(&started.worktree_path);
    let pod_dir = PathBuf::from(
        sys.api
            .get_worker(&wid)
            .unwrap()
            .status
            .namespace_dir
            .unwrap(),
    );
    assert!(
        !wt_path.join(".genome/spec/verify_secret_judge.py").exists(),
        "Agent worktree must NOT contain verifier script"
    );
    assert!(
        !pod_dir
            .join("shared/.genome/spec/verify_secret_judge.py")
            .exists(),
        "Pod shared main worktree must NOT contain verifier script"
    );

    fs::create_dir_all(wt_path.join("out")).unwrap();
    fs::write(wt_path.join("out/plan.txt"), b"BAD_ORDER\n").unwrap();
    let solver_env = AgentPodEnv {
        endpoint: started.tool_endpoint.unwrap(),
        token: started.tool_token.unwrap(),
        worktree: wt_path.clone(),
        mount_branch: "feat-solver".into(),
        granted_tools: BTreeSet::from(["merge".into()]),
    };
    let t1_merge = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "turn 1 invalid plan",
                    "output_files": { "plan": "out/plan.txt" },
                    "seal_pod": true
                }
            }
        }),
        &solver_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(t1_merge["result"]["isError"], false);

    // Hold the repair turn until it submits its own merge. An immediately Idle
    // mock could otherwise trigger a third, unsealed nudge before we assert.
    {
        let mut st = mock.inner.lock().unwrap();
        st.hold_next_delivery.insert(aid.clone());
        st.active_agents.remove(&aid);
    }
    wait_until(|| {
        mock.inner
            .lock()
            .unwrap()
            .turn_sessions
            .get(&aid)
            .is_some_and(|v| v.len() >= 2)
    })
    .await;

    // Ensure no `.vfy_src*_verifier.py` temp script was left behind in `pod_dir`
    let leftover_temp = fs::read_dir(&pod_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with("_verifier.py"));
    assert!(!leftover_temp, "temporary verifier script must be unlinked");

    // R1 proof: Turn 2 under default `SessionMode::Stateless` received `session_ref == None`
    // AND `# Current Worktree Changes` + clipped (< 4200 chars, preserving head & END_MARKER) feedback!
    {
        let st = mock.inner.lock().unwrap();
        let sessions = &st.turn_sessions[&aid];
        assert_eq!(
            sessions,
            &vec![None, None],
            "Stateless mode must pass session_ref=None on Turn 2 instead of resuming Turn 1's failed session"
        );
        let t2_prompt = &st.prompts[&aid][1];
        assert!(t2_prompt.contains("# Current Worktree Changes"));
        assert!(t2_prompt.contains("modified: out/plan.txt"));
        assert!(t2_prompt.contains("missing VALID_CLOCK_ORDER"));
        assert!(t2_prompt.contains("...[truncated "));
        assert!(t2_prompt.contains("END_MARKER"));
    }

    let ag_t2 = sys.api.get_agent(&aid).unwrap();
    assert_eq!(ag_t2.status.turns.len(), 2);
    assert_eq!(
        ag_t2.status.turns[1].reasoning_effort.as_deref(),
        Some("ultra")
    );

    // Turn 2 fixes `out/plan.txt` and seals Pod cleanly!
    fs::write(wt_path.join("out/plan.txt"), b"VALID_CLOCK_ORDER\n").unwrap();
    let t2_merge = handle_agent_rpc(
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "merge",
                "arguments": {
                    "summary": "turn 2 repaired plan",
                    "output_files": { "plan": "out/plan.txt" },
                    "seal_pod": true
                }
            }
        }),
        &solver_env,
        &LocalWorktreeMaterializer,
    )
    .await
    .unwrap();
    assert_eq!(t2_merge["result"]["isError"], false);
    mock.inner.lock().unwrap().active_agents.remove(&aid);

    wait_until(|| {
        sys.api
            .get_run(&rid)
            .map(|r| r.status.phase == RunPhase::Succeeded)
            .unwrap_or(false)
    })
    .await;

    sys.server.shutdown();
}
