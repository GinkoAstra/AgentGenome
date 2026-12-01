# Module-to-Interface Reference

This document maps every physical directory in `rust/src/` to its architectural layer, responsibility, and strongly typed Rust interfaces (`Trait` / `Struct`).

---

## 1. Physical Directory Tree (`rust/src/`)

**Directory structure equals architecture:** `core/` has out-degree `0`; the four L1 satellites (`database`, `adapter`, `trace`, `teacher`) depend solely on `core` with zero lateral coupling; `cli::bootstrap` is the sole dependency-injection root.

```text
rust/src/
├── main.rs                          # Thin binary entrypoint -> cli::run()
├── lib.rs                           # Exports the 6 top-level modules + Error / ErrorCode / Result
│
├── core/                            # [Subject 1 · L0] Control plane & data plane center (out-degree = 0)
│   ├── protocol/                    # Domain language, package compiler & abstract port traits
│   │   ├── error.rs                 # ErrorCode / Error / Result<T>
│   │   ├── model.rs                 # Actor / ArtifactRef / Quota (conserved deduction) / Usage / PermissionSet
│   │   ├── entities.rs              # Run / Node (Service) / Worker (Pod) / Agent (Container) Spec + Status
│   │   ├── primitives.rs            # 6 primitives (Fork/Diff/Merge/Mention/Expand/Join) + MemoryIndex + 3-tier Mail
│   │   ├── cri.rs                   # Single-container runtime interface: trait AgentRuntime (CRI)
│   │   ├── ports.rs                 # Port traits: StateRepository / ArtifactStore / NamespaceManager / WorkspaceMaterializer / TraceObserver
│   │   ├── graph.rs                 # GraphDefinition (Node DAG + output_bindings) & Worker tree/DAG validator
│   │   ├── yaml_lite.rs             # Zero-dependency YAML & Markdown frontmatter parser
│   │   └── compiler.rs              # agentgenome.io/v1 static Compiler (6 admission gates -> CompiledPackage)
│   ├── api/                         # Authoritative state machine (RBAC, Spec/Status CAS, idempotency, Watch broadcast)
│   ├── tools/                       # AgentToolGateway (primitive auth, QueryMemory/PutMemory/PutArtifact/Fork/Diff/Merge/Mention/Expand)
│   ├── scheduler/                   # Logical orchestrator (Watch loop, Node/Worker DAG advancement, quota & intent resolution)
│   ├── controller/                  # Local Kubelet (GitNamespaceManager Pod worktrees, sandbox & verifier checks, AgentRuntime)
│   ├── server/                      # Axum loopback HTTP/JSON server (/healthz, /v1/*) & async loop supervisor
│   └── client/                      # Official typed remote SDK (CoreClient)
│
├── database/                        # [Subject 4 · L1] Persistence adapter (depends only on core::protocol)
│   ├── schema.sql                   # runs / nodes / workers / agents / intents / memory_index / events / idempotency
│   ├── pool.rs                      # SQLite WAL connection pool (<= 8 pooled connections)
│   ├── repositories/                # SqliteRepository (impl StateRepository, strict single-column CAS)
│   └── artifacts.rs                 # FsArtifactStore (impl ArtifactStore, SHA256 content-addressed blobs)
│
├── adapter/                         # [Subject 2 · L1] Agent container CRI adapter (depends only on core::protocol)
│   ├── ir/                          # Unified AgentEvent stream & trait VendorDriver contract
│   ├── runtime/                     # Single shared event reducer fold_events() + SharedAgentRuntime (impl AgentRuntime)
│   └── drivers/                     # Thin vendor drivers: PiDriver / CliDriver (Codex, Qoder, Claude) / ProgramDriver
│
├── trace/                           # [Subject 5 · L1] Read-only observation domain (depends only on core)
│   ├── mod.rs                       # TraceService (impl TraceObserver), mount source previews & /trace/* Axum routes
│   ├── dag_stats.rs                 # Static out-degree bottleneck (★), topological layer & shortest tracer path (⚡)
│   ├── live_model.rs                # 3-layer LiveMetrics projection (strict null != 0 semantics)
│   └── assets/                      # Dependency-free interactive SVG Web UI (live.html, live.css, live.mjs; strict CSP)
│
├── teacher/                         # [Subject 3 · L1] Teacher DaemonSet helper (depends only on core::client + core::protocol)
│   └── mod.rs                       # TeacherDaemon workspace preparation & remote health verification
│
└── cli/                             # [Outer Shell · L2] Composition root & CLI subcommand dispatcher
    ├── bootstrap.rs                 # Instantiates database + adapter + trace and wires core::server::launch_system()
    ├── daemon.rs                    # Auto-starting ~/.agentgenome background daemon manager
    ├── packages.rs                  # Orthogonal RuntimeProfile + Package registry (<name|path>) + Run output export
    ├── install.rs                   # Non-destructive /agentgenome host installer (Qoder, Claude, Codex, Pi)
    ├── mcp.rs                       # Host-facing MCP stdio server (Package · Run · Artifact operations)
    ├── agent_mcp.rs                 # Container-scoped Pod MCP server & CLI bridge (diff / mention / merge / fork / expand / memory)
    └── mod.rs                       # CLI commands: install / up / packages / package-install / compile / draft / apply / export / serve
```

---

## 2. Star Dependency Graph (`core` Out-Degree = 0)

```mermaid
flowchart TD
    CLI["cli/ (L2 · Composition Root)"]
    DATABASE["database/ (L1)"]
    ADAPTER["adapter/ (L1)"]
    TRACE["trace/ (L1)"]
    TEACHER["teacher/ (L1)"]
    CORE["core/ (L0 · Out-Degree = 0)"]

    CLI --> CORE & DATABASE & ADAPTER & TRACE & TEACHER
    DATABASE --> CORE
    ADAPTER --> CORE
    TRACE --> CORE
    TEACHER --> CORE
```

---

## 3. Module <-> Capability <-> Typed Interface Matrix

| Module | Layer | Primary Responsibility | Key Public Types (`Trait` / `Struct` / `fn`) |
| :--- | :--- | :--- | :--- |
| `core::protocol` | L0 | Defines `Run -> Node -> Worker -> Agent` `Spec`/`Status`, 6 primitives, conserved `Quota`, 3-tier `Mail`, static `agentgenome.io/v1` compiler, and abstract ports | `Run`, `Node`, `Worker`, `Agent`, `Quota`, `PrimitiveIntent`, `classify_signal()`, `compile_package()`, `CompiledPackage`, `trait AgentRuntime`, `trait StateRepository`, `trait ArtifactStore`, `trait NamespaceManager`, `trait TraceObserver` |
| `core::api` & `core::tools` | L0 | Enforces actor permissions, single-column `Spec`/`Status` CAS mutations, Watch event broadcast, and container tool gateway | `CoreApi`, `AgentToolGateway`, `AgentToolCall`, `AgentToolOutput` |
| `core::scheduler` | L0 | Consumes Watch events, advances `Node` breadth DAG & `Worker` depth tree/`dependsOn` DAG, enforces `output_bindings` & `Quota` conservation | `Scheduler::{new, reconcile_run, run_watch_loop}` |
| `core::controller` | L0 | Local Kubelet: manages Pod shared `main` + Git worktrees, enforces `write_paths` & `spec/verify_*.py`, drives `AgentRuntime`, reports `Status` | `PodController`, `GitNamespaceManager` |
| `core::server` & `core::client` | L0 | Loopback Axum HTTP/JSON server and remote client SDK | `start_server()`, `RunningServer`, `CoreClient` |
| `database` | L1 | SQLite WAL pool, CAS entity repositories, and immutable SHA256 artifact store | `SqlitePool`, `SqliteRepository`, `FsArtifactStore` |
| `adapter` | L1 | Unified `AgentEvent` reducer and thin vendor CLI/Pi/Program translators | `AgentEvent`, `trait VendorDriver`, `SharedAgentRuntime`, `PiDriver`, `CliDriver`, `ProgramDriver` |
| `trace` | L1 | Read-only 3-layer projection, DAG bottleneck/tracer analytics, and `/trace/live` interactive SVG UI | `TraceService`, `RunTraceProjection`, `LiveMetrics` |
| `teacher` | L1 | Prepares workspaces and session descriptors against a running Core endpoint | `TeacherDaemon`, `TeacherSessionDescriptor` |
| `cli` | L2 | Sole dependency-injection root and command-line entrypoint | `BootstrapConfig`, `launch_system()`, `cli::run()` |
