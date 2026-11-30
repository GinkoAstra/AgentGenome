# Live Web Trace (`/trace/live`) & Read-Only Observation

`trace/` is an optional L1 read-only observation module that projects authoritative `CoreApi` state (`Run -> Node -> Worker -> Agent`, `DomainEvent` stream, `MemoryIndex`, and mounted script previews) into a real-time, dependency-free browser UI.

> [!NOTE]
> **Strict Read-Only Boundary:** `TraceService` never mutates `Spec` or `Status`, never holds execution credentials, and cannot advance, cancel, or approve a Run. Closing or refreshing `/trace/live` has zero impact on active Runs.

---

## 1. Opening `/trace/live`

When `agentgenome serve` is running (for example on `http://127.0.0.1:18731` or `http://127.0.0.1:18791`), open:

```text
http://127.0.0.1:18791/trace/live
```

Or jump directly to a specific `Draft` (`not_applied`) or `Running` Run printed by `agentgenome draft`:

```text
http://127.0.0.1:18791/trace/live?run=<RUN_ID>
```

The UI automatically polls `/trace/view/*` every `1.5s`, preserving open `<details>` panels and scroll positions across refreshes so you can read Agent prompts and verifier source code undisturbed while a Run progresses.

---

## 2. Three-Layer Interactive SVG Visualization

`/trace/live` renders the exact `Node -> Worker Pod -> Agent Container` hierarchy across three coordinated interactive SVG and detail panels:

### Layer 1: Goal-Oriented Artifact Dependency DAG (Overview SVG)
- **End-to-End Artifact Wiring:** Draws Bezier directed edges from **Raw Inputs (`Run Inputs`) → Stage Milestone Boxes (`Nodes`) → Final Deliverables (`Target Outputs`)**, labeling exact artifact keys along edges.
- **Dual Layout Toggle (`LR` / `BT`):** Switch with one click between **Forward Synthesis (`Left → Right`)** for execution monitoring and **Backward Provenance (`Bottom → Top`, matching `create-sop` retrosynthesis `flowchart BT`)** for dependency auditing.
- **Topological Analytics (`trace/dag_stats.rs`):**
  - `★` **High-Out-Degree Bottleneck Badge:** Highlights upstream artifacts consumed by multiple downstream stages.
  - `⚡` **Shortest End-to-End Tracer Path:** Highlights the minimal critical loop from raw input to final deliverable.
  - `⏸` **Human `startGate` Marker:** Marks stages awaiting explicit publisher confirmation before first Pod dispatch.

### Layer 2: Stage `Node` Contract & Intra-Stage `Worker` DAG
Clicking any `Node` in the overview DAG or left navigation sidebar opens the Stage Contract Inspector:
- Displays human-readable `alias` (alongside raw `id`), `contract.description`, `requiredOutputs`, `spec/verify_*.py` path, `startGate` prompt text, and upstream `input_bindings`.
- Renders a dedicated **intra-stage `Worker` SVG subgraph** showing parallel Pods and `dependsOn` diamond joins (for example, `config_plan_pod ‖ handoff_doc_pod`).

### Layer 3: Pod Multi-Container Branch Routing & Inline Source Reader
Selecting a `Worker` Pod displays its internal sandbox and container collaboration state:
- **Pod Collaboration SVG:** Visualizes `▶ Entry Agents → @feat-* Isolated Git Worktree Containers → @mention Peer Routing → Authorized Mergers → main (Shared Baseline)` alongside branch heads and merge conflicts.
- **Honest Quota, Usage & `Memory Index`:** Displays real Pod/Container `Quota` ceilings, measured provider/tool/token usage (`null` is never fabricated as `0`), and indexed `MemoryEntry` items.
- **Collapsible Inline Code & Prompt Previews:** Expand `<details>` blocks directly in the browser to read `agents/*.md` system instructions, `spec/verify_*.py` contract scripts, and mounted `mounts/*` helpers (up to 32 KB per text blob, served safely from content-addressed artifacts).

---

## 3. Security, CSP, and Read-Only HTTP Endpoints

`/trace/*` assets (`live.html`, `live.css`, `live.mjs`) are embedded into the Rust binary with zero external CDN dependencies and served under a strict Content Security Policy (`style-src 'self'`, zero inline `style=` attributes).

| Endpoint | Auth on Loopback | Payload |
| :--- | :--- | :--- |
| `GET /trace` / `GET /trace/live` | None (Read-only UI) | Full-viewport HTML shell loading `/trace/live.css` and `/trace/live.mjs` |
| `GET /trace/view/runs?limit=50` | None (Read-only JSON) | `LiveRunsPayload` summarizing recent `Draft` and active/completed Runs |
| `GET /trace/view/runs/{run_id}` | None (Read-only JSON) | Raw `RunTraceProjection` (`Run`, `Nodes`, `Workers`, `Agents`, `recent_events`) |
| `GET /trace/view/runs/{run_id}/trace` | None (Read-only JSON) | Enriched `LiveTracePayload` with `dag_stats`, `output_edges`, `MemoryIndex`, and text mount previews |

*(Authenticated programmatic consumers can also query `GET /v1/runs/{run_id}/trace` with `Authorization: Bearer <TOKEN>`.)*

### Planned Optional Enhancement

`/trace/live` intentionally keeps zero mutation capabilities so loopback observation requires no bearer token. An optional future enhancement is an explicit token-gated operator bar allowing publishers who supply a valid Publisher Token to trigger `Apply` (for `not_applied` drafts) and `Approve Gate` (for paused `startGate` nodes) directly from the browser.
