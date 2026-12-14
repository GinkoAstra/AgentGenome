# Control Plane & Data Plane Architecture

> [!IMPORTANT]
> AgentGenome's Rust runtime (`rust/src/`) follows a strict **6-module hexagonal star architecture** with zero dependency cycles, zero lateral satellite coupling, and zero production `unwrap`/`panic`.

---

## 1. Hexagonal Top-Level Modules (`core` Out-Degree = 0)

The entire workspace consists of **1 zero-dependency domain/control center (`core`)**, **4 isolated L1 satellite adapters (`database`, `adapter`, `trace`, `teacher`)** with zero lateral imports between them, and **1 thin L2 composition shell (`cli`)**.

```mermaid
flowchart TD
    CLI["cli/ (L2 · Bootstrap DI + serve / compile / draft / apply / health / teacher-prepare)"]
    TEACHER["teacher/ (L1 · Remote Teacher Workspace Daemon)"]
    ADAPTER["adapter/ (L1 · CRI Runtime + Unified AgentEvent IR + Vendor Drivers)"]
    DATABASE["database/ (L1 · SQLite WAL Pool + CAS Repositories + SHA256 Artifact Store)"]
    TRACE["trace/ (L1 · Read-Only DAG Projection + /trace/live SVG Web UI)"]
    CORE["core/ (L0 · protocol + api + tools + scheduler + controller + server + client)"]

    CLI --> CORE & ADAPTER & DATABASE & TRACE & TEACHER
    ADAPTER --> CORE
    DATABASE --> CORE
    TRACE --> CORE
    TEACHER --> CORE
```

```text
rust/src/
├── main.rs / lib.rs
├── core/                      # L0 Center: Control plane & data plane (out-degree = 0)
│   ├── protocol/              # Domain entities (Spec/Status), Layer/AgentImage, Compiler, CRI & Storage Port traits
│   ├── api/                   # Authoritative state machine (RBAC, single-column CAS, Teacher channel/brief, Watch stream)
│   ├── tools/                 # AgentToolGateway (primitive auth, Memory/Artifact, Fork/Diff/Merge/Mention/Expand/InvokeSop)
│   ├── scheduler/             # Pluggable logical orchestrator (graph_engine, mesh_policy, placement, plugin, intents)
│   ├── controller/            # Local Kubelet (Watch stream + tick -> Pod Git Worktrees, volumes, sandbox & verifier gates, agentd sync)
│   ├── server/                # Axum loopback HTTP/JSON server & async Scheduler/Controller loop host
│   └── client/                # Official typed HTTP client SDK (CoreClient)
├── database/                  # L1 Satellite: SQLite WAL pool, CAS repositories, content-addressed FsArtifactStore
├── adapter/                   # L1 Satellite: Unix-socket agentd container supervisor (TurnBased/LongRunning) + AgentEvent IR + vendor drivers
├── trace/                     # L1 Satellite: Read-only 3-layer projection, ControlBrief cards, DAG stats & /trace/live Web UI
├── teacher/                   # L1 Satellite: Teacher workspace preparation & remote health probe
└── cli/                       # L2 Shell: Dependency injection in bootstrap.rs, daemon/volume/agentd management & MCP stdio bridge
```

---

## 2. Declarative Control Loops (Kubernetes-Style Watch Reconciliation)

Instead of a single-threaded polling loop, AgentGenome runs decoupled asynchronous control loops coordinated exclusively through `CoreApi`:

```mermaid
sequenceDiagram
    participant Client as CLI / Publisher
    participant API as CoreApi (CAS + Event Log)
    participant Sched as Scheduler Loop
    participant Ctrl as PodController (Kubelet)
    participant CRI as Adapter (AgentRuntime)
    participant DB as SQLite WAL + ArtifactStore

    Client->>API: POST /v1/runs (or /desired -> Running)
    API->>DB: Persist Run/Nodes (CAS) + append DomainEvent(seq)
    API-->>Sched: Broadcast DomainEvent
    Sched->>API: Advance ready Nodes, allocate Worker Pod & Agent Specs
    API-->>Ctrl: Broadcast DomainEvent ( + 200ms fallback tick )
    Ctrl->>Ctrl: Provision Pod Namespace & Git Worktrees (main + @feat-*)
    Ctrl->>CRI: start / deliver(ContainerStartSpec, TurnInput)
    CRI-->>Ctrl: ContainerObservation (folded AgentEvent IR)
    Ctrl->>Ctrl: Verify write_paths sandbox, io.outputs & spec/verify_*.py
    Ctrl->>API: Report Worker / Agent Status (CAS)
    API-->>Sched: Broadcast DomainEvent -> unlock downstream Nodes / seal Run outputs
```

### Strict Write-Ownership Separation

- **`CoreApi`:** Single gatekeeper for authentication (`publisher` vs. `agent|<run>|<worker>|<agent>`), idempotency keys, single-column `Spec` vs. `Status` SQLite CAS updates, 100% `AgentToolGateway` operation audit (`agent_tool_called` / `agent_tool_rejected` for all 8 Pod primitives), and monotonic `DomainEvent` (`event_seq`) broadcasting.
- **`Scheduler`:** Pure logical state reconciler with **zero OS/process I/O**. Subscribes to `CoreApi` Watch events, evaluates `Node` dependencies, `startGate` approvals, top-level `output_bindings`, intra-stage `Worker` `dependsOn` / `JoinRule` convergence, `Quota` & sandbox confinement, and turn-boundary-gated `PrimitiveIntent` resolution (`Fork`, `Merge`, `Mention`, `Expand`), writing `Worker`/`Agent` `Spec` and `Run`/`Node` phase transitions.
- **`PodController` (Local Kubelet):** Subscribes to Watch events (with a `200ms` safety tick and automatic `Lagged` recovery) inside `spawn_blocking` isolation so slow Git or container operations never block the async HTTP server or `Scheduler`. Renders each turn's prompt and freezes `input_ref` (`ArtifactRef`) + `TurnRecord(Starting)` into `CoreApi` **before** dispatching `AgentRuntime::deliver` (Spec-First), manages physical Pod directories, mounts immutable blobs, enforces UTF-8-safe `write_paths` worktree rollbacks, runs `spec/verify_*.py` before sealing `main` merges, and commits `events_ref` + accumulated `Usage` back into `AgentStatus.turns`.

---

## 3. Pod Namespace Dual-Layer Storage & Sandbox Enforcement

Every `Worker` Pod receives an isolated physical namespace managed by `GitNamespaceManager`:

1. **Pod Shared Baseline (`main`):** Initialized as a Git repository seeded with Run/Node input files and read-only `mounts/*` blobs (such as `.genome/scripts/*.py`).
2. **Per-Agent Isolated Git Worktrees (`mountBranch`):** Each `Agent` container mounts either `main` (typically read-only reviewers with `write_paths: []`) or a dedicated Git worktree branch (`feat-work`, `feat-dag`, `feat-pkg`, etc.), preventing concurrent file-system clobbering across peer containers.
3. **Post-Turn Sandbox & Pre-Seal Verifier Gates:**
   - After every container turn, `PodController` inspects modified Git paths against `Agent.write_paths`. Any unauthorized write immediately rolls back the worktree and fails the turn.
   - Before sealing a `merge` into `main`, `PodController` verifies all declared `io.outputs` / `requiredOutputs` and executes the `Node`'s deterministic `spec/verify_*.py`. If verification exits non-zero, `main` is rolled back cleanly so invalid outputs never escape the Pod.

---

## 4. `Adapter` CRI & Unified `AgentEvent` IR

`core::protocol::cri::AgentRuntime` treats every execution backend as a single stateless container lifecycle:

- `capabilities() -> RuntimeCapabilities` (`resumable_session`, `checkpoint`, `exact_provider_usage`, `native_tools`)
- `start(&ContainerStartSpec) -> Result<ContainerHandle>`
- `deliver(&ContainerHandle, &TurnInput) -> Result<DeliveryReceipt>` *(stateless: receives pre-rendered `rendered_prompt` and authoritative `session_ref` from `CoreApi`)*
- `observe(&ContainerHandle) -> Result<ContainerObservation>` *(returns folded phase, usage, `session_ref`, and normalized `events_jsonl`)*
- `stop(&ContainerHandle, request_id: &str) -> Result<StopReceipt>`
- `checkpoint(&ContainerHandle)` / `restore(...)` *(explicitly returns `CapabilityUnsupported` when unsupported by a vendor driver)*
- `read_log(agent_id: &str, offset, limit) -> Result<LogPage>`

### Bidirectional Unified IR (`ToolMcpMount` + `AgentEvent`)

Vendor drivers (`PiDriver`, `CliDriver` for `codex` / `qoder` / `claude`, and `ProgramDriver` for deterministic scripts) translate between canonical protocol IR and vendor-specific CLI protocols:

- **Downward (`adapter::ir::ToolMcpMount`):** Translates container-scoped `granted_tools` and `host_tools` into isolated vendor flags (`--mcp-config` / `--strict-mcp-config` for Qoder & Claude, `-c mcp_servers...` for Codex, CLI bridge for Pi) backed by `agentgenome agent-mcp`, plus pluggable `WorkspaceMaterializer` (`LocalWorktreeMaterializer`) so containers pass workspace-relative `output_files` paths while `CoreApi` receives SHA256 `ArtifactRef`s.
- **Upward (`adapter::ir::AgentEvent`):** Parses vendor `stream-json` / JSONL lines into strongly typed events:

```text
SessionBound · TurnStarted · AssistantText · UsageReported · ToolStarted · ToolFinished · TurnCompleted · TurnFailed
```

Event folding into `ContainerObservation` (status transitions, token/tool usage accounting, normalized `events_jsonl`, and sanitized log pagination) is implemented **once** in `adapter::runtime::SharedAgentRuntime`, whose `ProcessSlot` holds only the active OS `Child` process (zero shadow session or history state outside `CoreApi`).

---

## 5. Persistence Schema (`database/schema.sql`)

`SqlitePool` runs SQLite in `WAL` mode (bounded connection pool) alongside content-addressed `FsArtifactStore` (`sha256` + byte length + media type):

| Table | Role |
| :--- | :--- |
| `runs` | `RunSpec` (`GraphDefinition`, `inputs`, `output_bindings`, `desired`) + `RunStatus` + `revision` CAS |
| `nodes` | Stage `NodeSpec` (`contract`, `start_gate`, `root_workers`) + `NodeStatus` (`gate_approved`, `outputs`) + `revision` CAS |
| `workers` | Pod `WorkerSpec` (`parent_worker_id`, `depends_on`, `join_rule`, `quota`, `branches`, `mounts`) + `WorkerStatus` + `revision` CAS |
| `agents` | Container `AgentSpec` (`backend`, `model`, `mount_branch`, `write_paths`, `inbox`) + `AgentStatus` (`usage`, `session_ref`, `turns: Vec<TurnRecord>`) + `revision` CAS |
| `intents` | Declarative `PrimitiveIntent` queue (`Fork`, `Merge`, `Mention`, `Expand`) and resolution receipts |
| `memory_index` | Structured cross-Run `MemoryEntry` store queried on demand via `query_memory` |
| `events` | Append-only `DomainEvent` log ordered by monotonic `seq` |
| `idempotency` | Request deduplication by `(scope, request_id)` |
