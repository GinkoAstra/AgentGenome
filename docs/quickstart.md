# Quickstart

AgentGenome separates **static package compilation**, **zero-side-effect draft preview**, and **live execution** into explicit steps. Nothing executes model calls or mutates external targets until you explicitly apply a Run.

## Prerequisites

- **OS:** Linux x86_64 (`glibc` is the primary validated target) with `git` installed (used by `PodController` to provision isolated Pod worktrees).
- **Build toolchain:** Stable Rust toolchain (`edition = "2024"`).
- **Optional execution CLIs:** One or more supported Agent CLIs configured on `PATH` when executing live Agent containers (`qodercli`, `codex`, `claude`, or `pi`), plus `python3` when running package `spec/verify_*.py` verifiers and mounted helper scripts.
- **Optional UI/installer tests:** Node.js 20+.

> [!TIP]
> Steps 1 through 4 below (`build`, `compile`, `serve`, and `draft` preview in `/trace/live`) require **zero LLM API keys and zero token spend**. You only need a configured Agent CLI when running `agentgenome apply` in Step 5.

---

## 1. Build the Native Binary

From the repository root:

```bash
cargo build --release --locked --manifest-path rust/Cargo.toml
export AG="$PWD/rust/target/release/agentgenome"
"$AG" --version
```

Inspect available commands at any time with `"$AG" --help`:

```text
usage:
  agentgenome serve [--data-dir DIR] [--bind ADDR] [--token TOKEN]
  agentgenome health [--endpoint URL]
  agentgenome compile <PKG_DIR> [--backend B] [--model M]
  agentgenome draft <PKG_DIR> [--endpoint URL] [--token TOKEN] [--backend B] [--model M]
  agentgenome apply <RUN_ID> [--endpoint URL] [--token TOKEN] [--input KEY=FILE ...]
  agentgenome teacher-prepare --endpoint URL --token TOKEN [--workspace DIR]
```

---

## 2. Statically Compile a Standard Package (0 Tokens)

Every package under [`examples/`](../examples/README.md) follows the [`agentgenome.io/v1`](package-spec.md) layout (`genome.yaml` + `agents/*.md` + `spec/verify_*.py` + `mounts/` + `tests/`).

Run the built-in static compiler to verify all 6 admission gates (path confinement, no host path leaks, read-only tool consistency, primitive/merger authorization, acyclic DAG + quota conservation, and end-to-end IO wiring):

```bash
"$AG" compile examples/create-sop
```

Expected output:

```text
compiled `create-sop` v0.3.0 (backend=qoder, model=dfmodel, nodes=3, mounts=7)
```

You can override the target backend or model during compilation or draft registration with `--backend <pi|codex|qoder|claude|program>` and `--model <MODEL_ID>`.

---

## 3. Start an Isolated Control Plane Service

Start `agentgenome serve` in a dedicated terminal with an isolated `--data-dir` and explicit publisher `--token`:

```bash
"$AG" serve \
  --data-dir /tmp/ag-quickstart \
  --bind 127.0.0.1:18791 \
  --token demo-token
```

In a second terminal, verify service health:

```bash
export AG="$PWD/rust/target/release/agentgenome"
"$AG" health --endpoint http://127.0.0.1:18791
# -> ok
```

---

## 4. Register a `not_applied` Draft and Inspect `/trace/live`

Register a compiled package as a `DesiredRunState::Draft` (`not_applied`) Run. This uploads content-addressed mounts (`mounts/` and `spec/verify_*.py`) and persists the frozen `Run -> Node -> Worker -> Agent` topology **without spawning any Pod worktrees or Agent processes**:

```bash
"$AG" draft examples/create-sop \
  --endpoint http://127.0.0.1:18791 \
  --token demo-token
```

The command prints the `run_id` and direct Web Trace URL:

```text
draft registered: run_id=<RUN_ID> status=not_applied view=http://127.0.0.1:18791/trace/live?run=<RUN_ID>
```

Open `http://127.0.0.1:18791/trace/live` in your browser to inspect:

1. **Top-level Artifact Dependency SVG DAG:** Toggle between **Forward Synthesis (`LR`)** and **Backward Provenance (`BT`)**, inspect bottleneck (`★`), shortest loop (`⚡`), and human `startGate` (`⏸`) markers.
2. **Stage `Node` Contract & Intra-Stage `Worker` Graph:** Click any stage node to view `contract.description`, `input_bindings`, `startGate` prompts, and sequential/parallel `Worker` Pods.
3. **Pod Branch Routing & Inline Source Preview:** Inspect `@feat-*` -> `main` branch merge topology and expand `<details>` blocks to read `agents/*.md` prompts and `spec/verify_*.py` scripts inline.

---

## 5. Apply Real Inputs to Start Execution

Once you have reviewed the draft topology (and ensured your configured backend CLI, such as `qodercli` or `codex`, is available), bind real input artifacts and transition the Run from `Draft` to `Running`:

```bash
"$AG" apply <RUN_ID> \
  --endpoint http://127.0.0.1:18791 \
  --token demo-token \
  --input raw_requirement=examples/create-sop/tests/sample-requirement/raw_requirement.md \
  --input existing_materials=examples/create-sop/tests/sample-requirement/existing_materials.json
```

Each `--input KEY=FILE` uploads the local file to the SHA256 artifact store, binds `KEY` on the Run, checks optimistic `expected_revision` (CAS), and flips `desired = running`. Both `Scheduler` and `PodController` reconcile immediately via the internal Watch event stream while `/trace/live` updates in real time.

---

## 6. Approve a Human `startGate` (Multi-Stage Workflows)

Workflows that perform external mutations place a declarative `startGate` on the side-effecting downstream `Node` in `genome.yaml`.

When upstream read-only planning Nodes succeed, the gated `Node` pauses in `Pending` awaiting explicit publisher approval. Inspect the Run state and approve the gate over the REST API:

```bash
# 1. Inspect the node's current revision from the Run trace
curl -s http://127.0.0.1:18791/v1/runs/<RUN_ID>/trace \
  -H "Authorization: Bearer demo-token" | python3 -m json.tool

# 2. Approve the gated node with its current expected_revision
curl -X POST http://127.0.0.1:18791/v1/nodes/<NODE_ID>/approve \
  -H "Authorization: Bearer demo-token" \
  -H "Content-Type: application/json" \
  -d '{"expected_revision": 1}'
```

---

## HTTP Control Plane Reference

All `/v1/*` endpoints require `Authorization: Bearer <TOKEN>` (publisher token or scoped `agent:<run_id>:<worker_id>:<agent_id>` token). Read-only `/healthz` and `/trace/*` observation routes require no token on loopback.

| Method & Path | Role | Purpose |
| :--- | :--- | :--- |
| `GET /healthz` | Public | Liveness check (`{"ok": true}`) |
| `POST /v1/artifacts` | Publisher | Upload base64 payload and return content-addressed `ArtifactRef` (`sha256`, `size`) |
| `POST /v1/runs` | Publisher | Create a `Draft` (`draft: true`) or `Running` Run from a `GraphDefinition` |
| `GET /v1/runs` | Publisher | List recent Runs |
| `GET /v1/runs/{run_id}` | Publisher | Fetch `Run` (`Spec`, `Status`, `revision`) |
| `POST /v1/runs/{run_id}/desired` | Publisher | CAS transition `desired` (`draft`, `running`, `paused`, `cancelled`) with optional `inputs` |
| `POST /v1/nodes/{node_id}/approve` | Publisher | CAS approve a `Node` human `startGate` |
| `GET /v1/runs/{run_id}/trace` | Publisher | Full `RunTraceProjection` (`Run`, `Nodes`, `Workers`, `Agents`, `recent_events`) |
| `GET /v1/events` | Publisher | Paginated `DomainEvent` stream (`?run_id=...&after_seq=...&limit=...`) |
| `GET /v1/memory` | Publisher | Query structured `MemoryIndex` entries for a Run |
| `POST /v1/agent/tool` | Agent | Scoped gateway for container primitives (`fork`, `diff`, `merge`, `mention`, `expand`, `put_artifact`, `query_memory`, `put_memory`) |

## Next Steps

- Learn the three-layer execution model in **[Core Concepts](concepts.md)**.
- Build your own SOP package using **[Package Specification & `create-sop`](package-spec.md)**.
- Explore the **[Live Web Trace Guide](trace.md)** and **[Architecture](architecture.md)**.
