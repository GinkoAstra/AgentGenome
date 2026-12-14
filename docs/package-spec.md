# Standard Package Specification & `create-sop` Guide (`agentgenome.io/v1`)

This specification defines the directory layout, declarative schema, static `Compiler` admission gates, and retrosynthetic `create-sop` authoring methodology for standard **AgentGenome Packages** under `examples/<pkg-name>/`.

Every field obeys a strict minimalism rule: **no field exists without an active runtime or compiler consumer.**

---

## 1. Package Directory Layout

An `agentgenome.io/v1` package aligns directly with Kubernetes declarative resources:

```text
examples/<pkg-name>/
├── genome.yaml          # [Required · kind: Genome] Orchestrates Nodes (Service) -> Workers (Pod), Runtime & Quota
├── agents/              # [Required · kind: Agent]  Stateless container images: <name>.md (YAML frontmatter + prompt)
├── spec/                # [Required · Contract]     Deterministic exit verifiers: verify_*.py (exit 0 = pass)
├── mounts/              # [Optional · ConfigMap]    Read-only helper scripts (scripts/) & reference assets (examples/)
└── tests/               # [Required · Fixtures]     End-to-end sample inputs & adversarial verifier test cases
```

---

## 2. Resource Schemas and Runtime Consumers

### 2.1 Stateless Container Definition: `agents/<name>.md`

An `Agent` file is **stateless**—persistent branches, artifacts, and shared memory belong to its enclosing `Worker` Pod. Frontmatter declares capability allowlists, sandbox write boundaries, and IO wiring, while the Markdown body serves as the container's system instructions:

```markdown
---
name: stop-that-shit-reviewer
alias: Read-Only Reviewer
role: checker
host_tools: [Read, Glob, Grep]
primitives: [diff, mention, merge, query_memory]
write_paths: []
io:
  inputs: []
  outputs: []
---
You are the independent read-only review container inside this Pod.
Inspect `diff` between `feat-work` and `main`, reject speculative changes, and call `merge` only when all contract rules hold.
```

| Field | Consumer | Exact Runtime / Compiler Behavior |
| :--- | :--- | :--- |
| `name` | `Compiler` | Logical identifier matched by `agents[].ref` in `genome.yaml`. |
| `alias` | `Trace` (`live_model` / `live.mjs`) | Language-neutral human-readable display title (shown ahead of raw `snake_case` IDs in `/trace/live`). |
| `role` | `Scheduler` / `Trace` | `@role` group routing target, `mergers` authorization display, and `/trace/live` role badge. |
| `host_tools` | `Adapter` (`CliDriver`) | Translated into the host CLI's `--allowed-tools` flag, physically disabling ungranted built-in tools. |
| `primitives` | `Core` (`AgentToolGateway`) | Mapped to `AgentSpec.granted_tools`; ungranted control-plane primitives are rejected (`[]` = zero primitives, `["*"]` = explicit wildcard). |
| `write_paths` | `PodController` | Checked against Git worktree dirty paths after every turn; out-of-bounds writes immediately roll back the worktree and fail the turn (`[]` = strictly read-only, `["*"]` = unrestricted within worktree). |
| `io.{inputs,outputs}` | `Compiler` + `PodController` | Verified statically at compile time and checked on container entry (`inputs` present) and prior to Pod sealing (`outputs` written). |
| `Markdown body` | `Adapter` | Injected as container system instructions. **Hardcoded host paths (`/home/`, `/Users/`, `/root/`, `~/`) are rejected at compile time.** |

### 2.2 Workflow Manifest: `genome.yaml` (`kind: Genome`)

```yaml
apiVersion: agentgenome.io/v1
kind: Genome
metadata:
  name: review-gate
  alias: "Dual-Container Coding & Read-Only Review"
  version: 0.1.0
  description: "Minimal branch fix followed by independent stop-that-shit read-only review and merge gate"
spec:
  # Optional: omit `runtime` in portable SOPs to bind the runner's `~/.agentgenome/runtime.json` profile;
  # specify `runtime` + `requireExactModel: true` only when pinning an exact vendor/model.
  runtime:
    backend: qoder               # pi | codex | qoder | claude | program
    model: dfmodel
    requireExactModel: true
  quota:
    maxProviderCalls: 24
    maxToolCalls: 60
    maxTokens: 200000
    maxWallSecs: 600
    maxDepth: 3
  maxParallelPods: 2
  io:
    inputs: [task_spec, source_patch_seed]
    outputs:
      verified_result: { fromNode: implement_and_review, key: verified_result }
  nodes:
    - id: implement_and_review
      alias: "Reviewed Change Patch"
      dependencies: []
      # Optional human gate before first Worker dispatch:
      # startGate: "Confirm scope snapshot before mutating target config"
      inputs:
        task_spec: { fromRunInput: task_spec }
        source_patch_seed: { fromRunInput: source_patch_seed }
      contract:
        description: "Deliver minimal patch passing independent read-only review and deterministic verifier"
        requiredOutputs: [verified_result]
        verifier: spec/verify_review.py
      joinRule: all              # all | any(k)
      workers:
        - id: review_pod
          alias: "Branch Fix & Review Merge Pod"
          goal: "coder implements minimal fix on feat-work and @mentions reviewer; read-only reviewer inspects diff and merges into main"
          dependsOn: []
          quota:
            maxProviderCalls: 20
            maxToolCalls: 50
            maxTokens: 160000
            maxWallSecs: 600
            maxDepth: 2
          permissions:
            allowedTools: [diff, mention, merge, put_artifact, query_memory, put_memory]
            allowShell: true
            allowExpand: false
            allowMerge: true
          mounts: []             # Optional: [{ from: mounts/scripts/tool.py, to: .genome/scripts/tool.py }]
          routing:
            entryAgents: [coder]
            allowedMentions:
              coder: [reviewer]
              reviewer: [coder]
            mergers: [reviewer]
          agents:
            - name: coder
              alias: "Patch Author"
              ref: agents/coder.md
              mountBranch: feat-work
            - name: reviewer
              alias: "Read-Only Reviewer"
              ref: agents/stop-that-shit-reviewer.md
              mountBranch: main
```

---

### 2.3 Fixed HTTP service addresses

A daemon that serves HTTP declares a single address in its package. For example, apply the following package with `agentgenome daemon apply hub` after adding its nodes.

```yaml
metadata:
  name: hub
spec:
  policy:
    endpoint: http://127.0.0.1:8101/events
```

A consumer declares `spec.policy.uses: [hub]` and sends a POST to `$AGENTGENOME_ENDPOINT/v1/data/hub` with its usual bearer token. The Sidecar forwards the request to the declared path. A daemon without an HTTP service can omit the endpoint. If the package leaves it out, `--service-endpoint URL` can supply it at deployment. A conflicting flag or duplicate live service name fails admission.

Use a local IP address or `localhost` (pinned to `127.0.0.1`) and a nonzero TCP port. HTTP defaults to port 80. The first allocated root worker's entry that owns the listener receives `AG_SERVICE_NAME`, `AG_SERVICE_ENDPOINT`, `AG_SERVICE_HOST` and `AG_SERVICE_PORT`. Bind to that exact host and port. On Linux, agentd checks socket ownership via `/proc` before publishing the route. This checks TCP readiness only. A missing or incorrect listener fails startup after five seconds at most. There is no automatic port selection.

Control-plane reconnection preserves a live process. A restarted service must bind the same address. Agent messages preserve a dispatched container's routing and lifecycle. Completed one-shot containers cannot be woken by a mention.

To move a service, run `agentgenome daemon stop RUN_ID`, wait for the service to exit, update its declaration and deploy it again. Restart affected consumers to pick up the new address. Existing runs retain their original binding and fail closed if the service moves.

## 3. Six Zero-Token `Compiler` Admission Gates

Running `agentgenome compile <PKG_DIR>` executes `core::protocol::compiler::compile_package` (zero external YAML crate dependencies) and enforces 6 static gates before any Run or Draft can be created:

1. **Path Confinement & Traversal Prevention:** Every `agents/*.md`, `spec/verify_*.py`, `mounts/*`, and `tests/*` path referenced by the package must exist inside `<PKG_DIR>`; `..` traversal and absolute paths are rejected.
2. **Host Path Sanitization:** `agents/*.md` instructions and test fixtures are scanned to block hardcoded host paths (`/home/`, `/Users/`, `/root/`, `~/`).
3. **Read-Only Self-Consistency:** Any `Agent` with `write_paths: []` is forbidden from listing `Write` or `Edit` in `host_tools`.
4. **Privilege & Merger Consistency:** Every `Agent`'s `primitives` must be a subset of its enclosing `Worker`'s `permissions.allowedTools`, and any container granted `merge` must appear in `routing.mergers` with `allowMerge: true`.
5. **DAG Acyclicity & Quota Conservation:** Both the `Node` breadth graph and intra-stage `Worker` `dependsOn` graph must be acyclic; sum of child `Worker` quotas in a stage/tree must be `<=` parent `Quota`, and `child.maxDepth < parent.maxDepth`.
6. **End-to-End IO & Output Closure:** Every `Node.inputs` binding must resolve to `spec.io.inputs` (`fromRunInput`) or an upstream `Node.contract.requiredOutputs` (`fromNode`), and every top-level `spec.io.outputs` entry must map to a declared `Node` output.

---

## 4. Authoring SOPs with `create-sop` (v0.3.0 Retrosynthetic Workflow)

AgentGenome ships with [`examples/create-sop/`](../examples/create-sop/genome.yaml), a **meta-SOP package** that converts raw requirements and existing scripts into verified `agentgenome.io/v1` packages by combining **E.J. Corey's Retrosynthetic Analysis**, **Backcasting**, **Bazel Artifact DAGs**, and **Hierarchical Task Networks (HTN)**:

### Step 1: Inventory Reusable Scripts, Extract `hard_rules`, and Lock One Target Artifact
- Lock a single top-level **deliverable artifact (or verified state receipt)** and identify existing raw inputs. If a prompt mixes opposite lifecycle directions (e.g., *register* vs. *prune/uninstall*), split deferred flows into `deferred_split_packages`.
- Inventory existing deterministic scripts into `reusable_scripts` (enforcing a **100% mount-and-invocation rate** at package build time) and extract numbered business rules (`hard_rules`: `R1`, `R2`, …) alongside `has_external_side_effect`.

### Step 2: Derive the `Node` Artifact DAG via Retrosynthesis (`flowchart BT`)
Work backward from the final deliverable asking *"Which precursor artifacts must exist simultaneously to synthesize this artifact?"* until every branch bottoms out at raw Run inputs:
- **Noun-Artifact Milestones Only:** Every `Node` must be an independently verifiable file bundle or state receipt JSON with a clear `alias`—never vague verbs. Across all `Nodes`, `enforced_rules` must cover **100% of `hard_rules`**.
- **Deterministic Graph Structural Checks (`validate_dag_spec.py`):**
  - *Anti-trivial linear split:* Two single-Worker `Nodes` connected `1-to-1` without a `startGate`, sharing identical privilege/side-effect tiers, and not producing an independent top-level deliverable are rejected as redundant splitting.
  - *Look-before-you-leap safety:* Any `Node` marked `external_mutation` must have a read-only preview `Node` or human `startGate` in its upstream ancestor chain (verified via reverse BFS).

### Step 3: Minimal Pod Decomposition & Adversarial Verifier Self-Testing (`mutation_score == 1.0`)
- Default to **`1 Node = 1 Worker = 1 Agent`** and prefer deterministic mounted scripts (`mounts/scripts/*`) over LLM guesswork. Split into multiple `Workers` only for true parallel branches or distinct privilege boundaries; add a second read-only `reviewer` `Agent` only when semantic judgment cannot be fully captured by `spec/verify_*.py`.
- Every `spec/verify_*.py` is tested by `run_verifier_selftest.py` against:
  - A valid `pass/` fixture directory (must exit `0`).
  - Distinct, non-empty, target-path-aligned adversarial fixtures `fail_<rule_id>/` for every rule in `enforced_rules` (must exit non-zero).
  - Package sealing requires **`mutation_score == 1.0`** across 100% of `hard_rules`, verified again on the unpacked bundle by `verify_package_bundle.py`.

### Step 4: Static Compile & Register `not_applied` Draft in `/trace/live`
Compile the generated directory with `agentgenome compile` and register it directly as a `DesiredRunState::Draft` (`not_applied`) Run so humans can inspect the full 3-layer SVG DAG in `/trace/live` before executing `agentgenome apply`.
