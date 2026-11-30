# Core Concepts

AgentGenome brings Kubernetes-style declarative orchestration, Git worktree isolation, and deterministic contract verification to multi-Agent workflows.

Its foundational rule is simple: **a physical process exit is never a business completion.** An Agent finishing a turn only updates container status; a workflow stage succeeds only when declared artifacts pass independent review/merge rules and deterministic exit verification.

---

## 1. The Three-Layer Data Plane: `Node -> Worker -> Agent`

AgentGenome maps workflow execution onto three distinct hierarchy levels—mirroring Kubernetes **`Service/Job -> Pod -> Container`**. Every entity separates **`Spec`** (desired state, written only by the Publisher or `Scheduler`) from **`Status`** (observed facts, reported only by `PodController`), guarded by monotonic `revision` Compare-And-Swap (CAS).

```mermaid
flowchart TB
    subgraph G["Run / Graph · SOP Breadth (Milestone Artifact DAG)"]
        direction LR
        NA["Node A (Blueprint & Audit)"] --> NB["Node B (Verified Bundle)"] --> NC["Node C (Release Receipt)"]
    end

    subgraph N_DEEP["Inside Node A · Task Depth (Worker Tree + Sibling DAG)"]
        W1["Worker Pod 1: Scope Inventory"]
        W2["Worker Pod 2: Parallel Analysis"]
        W3["Worker Pod 3: Synthesis & Review"]
        W1 & W2 -->|"dependsOn (Join: All)"| W3
    end

    subgraph W_POD["Inside Worker Pod 3 · Resource Sandbox (1 : M Agents)"]
        NS["Pod Namespace: Shared main + Isolated Git Worktrees"]
        A1["Agent: Architect (@feat-dag)"]
        A2["Agent: Read-Only Auditor (@main, merger)"]
    end

    NA === N_DEEP
    W3 === W_POD
```

| Layer | Kubernetes Analogy | Boundary & Responsibility | Status Lifecycle |
| :--- | :--- | :--- | :--- |
| **`Node`** | `Service` / Stage Job | **Business acceptance boundary (Breadth):** Freezes stage `inputs`, optional human `startGate`, required output keys, and deterministic `spec/verify_*.py` exit contract. Downstream `Nodes` consume only verified stage outputs and never depend on internal `Worker` topology. | `Pending` → `Running` → `Blocked` / `Succeeded` / `Failed` / `Cancelled` |
| **`Worker`** | `Pod` | **Minimum resource & sandbox boundary (Depth):** Owns a `Pod Namespace` (shared `main` workspace + isolated Git `worktrees`), a conserved `Quota` budget, permission allowlists, and `1..M` collaborating `Agents`. Supports both vertical recursive trees (`parent_worker_id`) and horizontal sibling orchestration (`depends_on` + `JoinRule::All \| Any(k)`). | `Pending` → `Ready` → `Running` → `Waiting` (children active) → `Succeeded` / `Failed` / `Stopped` |
| **`Agent`** | `Container` | **Single-session process boundary (`Adapter` CRI):** Runs one model/CLI/program reasoning loop (`qoder`, `codex`, `claude`, `pi`, or `program`) mounted onto a specific Git branch (`mountBranch`) with strict `write_paths`, `host_tools`, and `primitives` allowlists. | `Waiting` → `Starting` → `Active` → `Idle` → `ExitedOk` / `Stopped` / `Failed` / `Unknown` |

### Why Separate Breadth (`Node`) from Depth (`Worker`)?

- **Breadth (`Graph` of `Nodes`)** speaks to humans and business milestones: every `Node` represents a concrete **noun artifact** or **verified state receipt** (never vague verbs like *"investigate"* or *"optimize"*).
- **Depth (`Workers` inside a `Node`)** handles execution mechanics: single-instance retries, map-reduce sharding, best-of-$k$ (`JoinRule::Any(1)`), and heterogeneous parallel pipelines are all expressed uniformly via **vertical quota trees + sibling `depends_on` edges + `JoinRule`**, without hardcoding workflow strategy enums.

---

## 2. Three Non-Negotiable Data Plane Invariants

1. **Physical Exit Never Implies Business Success:**
   An `Agent` reaching `Idle` or `ExitedOk` updates only `Agent.status`. For a `Worker` Pod and its enclosing `Node` to reach `Succeeded`, authorized `mergers` must cleanly merge candidate changes into the Pod's `main` branch, all declared `io.outputs` / `requiredOutputs` must exist, and the `Node`'s deterministic `spec/verify_*.py` verifier must exit `0` (otherwise `PodController` rolls `main` back).
2. **Strict Quota Conservation (`Child <= Parent`):**
   Every `Run` and `Worker` carries a 5-dimensional `Quota` (`maxProviderCalls`, `maxToolCalls`, `maxTokens`, `maxWallSecs`, `maxDepth`) and a `PermissionSet`. Whenever a task shards or calls `expand`, child permissions must be a subset of the parent's permissions, child `Quota` is deducted from the parent's remaining budget, and `child.maxDepth < parent.maxDepth`. Budgets can never be inflated out of thin air.
3. **Monotonic Revision & Epoch Isolation:**
   Every state mutation supplies an `expected_revision` checked via SQLite single-column CAS. Stale writes or late tool calls from preempted/stopped `Workers` or `Agents` are deterministically rejected by `CoreApi`.

---

## 3. Pod Namespace & the 6 Declarative Primitives

`Agents` never manipulate sibling directories or spawn OS processes directly. Instead, `PodController` manages a dual-layer **Pod Namespace**—a shared `main` baseline plus zero-copy Git `worktrees` per branch—and `Agents` submit declarative intents through `AgentToolGateway`:

| Primitive | Scope | Agent Request | `Scheduler` `Spec` Update | `PodController` Physical Action & `Status` Report |
| :--- | :--- | :--- | :--- | :--- |
| **`fork`** | Intra-Pod | Request a new branch from baseline | Registers branch in `Worker.spec.branches` and binds target `Agent` | Provisions an isolated Git `worktree` and reports branch `head_rev` |
| **`diff`** | Intra-Pod (RO) | Compare `(base, head)` | *(Read-only query; no `Spec` mutation)* | Computes structured Git patch & artifact delta |
| **`merge`** | Intra-Pod | Authorized `merger` requests merge into `main` | Verifies `routing.mergers` & base revision; writes merge intent | Atomically merges into Pod `main` (runs verifier before sealing; cleanly aborts & reports conflict list on conflict) |
| **`mention` (`@`)** | Intra-Pod | Send message to `@agent` / `@role` / `@all` | Checks `allowedMentions` routing policy & quota; appends to target `inbox` | Wakes or injects target `Agent` according to 3-tier `Mail` priority |
| **`expand`** | Vertical Recursion | Propose sub-task decomposition | Verifies `maxDepth`, acyclicity & remaining `Quota`; creates child `Workers`; sets parent `Waiting` | Initializes child Pod Namespaces and starts child `Agent` containers |
| **`join`** | Vertical Convergence | *(Triggered automatically when children finish)* | Aggregates child outputs per `JoinRule`, posts summary to parent `inbox`, restores parent to `Running` | Resumes parent `Agent` and reclaims completed child Pod processes |

Supporting storage primitives (`put_artifact`, `put_memory`, `query_memory`) allow containers to register content-addressed SHA256 outputs and share structured findings across the Run.

---

## 4. Context Hygiene: Bootstrap Bundle, `Memory Index`, and 3-Tier `Mail`

Multi-Agent systems commonly fail from context window bloat. AgentGenome enforces strict context discipline through three mechanisms:

1. **Minimal Bootstrap Bundle:**
   When `Adapter` launches an `Agent`, it injects only the Pod goal, the container's exact sandbox/IO contract (`mountBranch`, `pod_peers`, `write_paths`, `io.inputs`, `io.outputs`, `is_merger`, `node_required_outputs`), and the `agents/<name>.md` instructions—never dumping raw upstream transcripts.
2. **Pull-on-Demand `Memory Index` (`query_memory`):**
   Conclusions, diffs, and artifact metadata across `Nodes`, `Workers`, and `Agents` are indexed in SQLite. Containers pull specific records via `query_memory` only when needed—**if unqueried, it never enters the context window**.
3. **First-Principles 3-Tier `Mail` Filtering (`classify_signal`):**
   Incoming messages are filtered by a single criterion: *"Would ignoring this message right now turn the container's current action into wasted or invalid work?"*
   - **Tier 1 — Premise Invalidated (`Preempt / Stop`):** Parent Run/Node cancelled, contract rebound, sibling won a `JoinRule::Any` race, or `Quota` exhausted → `PodController` immediately stops the container.
   - **Tier 2 — Course Correction (`Tool-Boundary Inject`):** Peer merged an interface change, a question was answered, or a new constraint arrived → injected at the next turn/tool boundary as a one-line summary + `Memory Index` ID.
   - **Tier 3 — Routine Progress (`Silent Index`):** Unrelated sibling progress or intermediate checkpoints → **zero push**, stored silently in `Memory Index`.

---

## 5. `Draft` (`not_applied`) vs. `Running` Lifecycle

Before spending tokens or touching external systems, any compiled package can be registered with `DesiredRunState::Draft` (`agentgenome draft <PKG_DIR>`):

- **In `Draft` (`not_applied`):** The full `GraphDefinition`, `Node` contracts, `Worker` templates, `Agent` bindings, and mounted scripts are persisted and rendered interactively in `/trace/live`, while `Scheduler` and `PodController` hold execution at zero processes.
- **On `Apply` (`agentgenome apply <RUN_ID>`):** Concrete input artifacts replace draft placeholders via CAS (`expected_revision`), `DesiredRunState` switches to `Running`, and the watch-driven control loops begin scheduling ready `Nodes` and `Worker` Pods.
- **Human `startGate`:** Any `Node` declaring `startGate` pauses even in a `Running` Run until an authenticated publisher approves `POST /v1/nodes/{node_id}/approve`, ensuring read-only previews precede external mutations.
