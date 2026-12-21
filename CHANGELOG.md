# Changelog

Notable changes to AgentGenome are documented in this file.

## v0.4.1 - 2026-12-21

### Added

- **Native Package Builder (`agentgenome build`) & `create-sop` v0.9.0:** Added pure-Rust `agentgenome build <PKG_DIR> [-o <ARCHIVE.tar.gz>]` enforcing static compilation, positive/negative/empty/zero-byte `spec/verify_*` replay, live execution of deterministic `Script` entrypoints, and reproducible archive packaging; upgraded built-in [`examples/create-sop`](examples/create-sop/genome.yaml) (`v0.9.0`) with four-section `USAGE.md`, control/data/state table decomposition, three-way `Probe + Agent` adaptation recipes, and golden output template freezing.
- **Standard `Layer` Directory Cards & Service Discovery (`ag_connect.services` / `call_service`):** Standardized `layer.json` (`entry: "INDEX.md"` + `required_tools`) with single-line `<layer>` XML directory cards injected at container startup (scoping per-layer `INDEX.md` paths without cross-layer collisions), exposed running local services in host `ag_connect`, and added container-scoped `call_service` in `agent-mcp` strictly gated by Worker `allowedTools` and `spec.policy.uses`.
- **Deterministic `agent-hub` v0.3.0 Contracts:** Upgraded [`examples/agent-hub`](examples/agent-hub/genome.yaml) (`v0.3.0`) to a zero-LLM single-container deterministic contract service indexing `USAGE.md` and typed `inputs`/`outputs` ports across skills, subagents, and SOP packages, with mandatory `spec/verify_hub.py` integrity checks before snapshot publication and socket bind.

### Changed

- **Unified `entrypoint` Manifest Field & Strict Input Validation (Action Required for Custom Packages):** Replaced legacy `agents[].entry` in `genome.yaml` with `agents[].entrypoint` (command array for deterministic Scripts or `.md` path for LLM Agents, preserving `ref` and `mounts`), removed `mode: "nl"` from `agent-hub` (`400 InvalidArgument`, delegating semantic selection to the caller), and enforced required `Run` input presence in `ag_apply_run` while allowing optional inputs to remain unset.

---

## v0.4.0 - 2026-12-14

### Added

- **Layered v2 Container Runtime (`adapter/agentd`) & Daemon Workflows:** Introduced local Unix-socket `agentd` supervisor managing `TurnBased` and `LongRunning` containers, content-addressed `Layer` / `AgentImage` assembly, named read-only/read-write host volume bindings (`agentgenome volume bind`), fixed loopback listener ownership verification, `daemon apply/stop`, and child SOP invocation (`invoke_sop`).
- **Unified Teacher MCP Channel (`ag_channel` & Compact `/brief`):** Added bounded `ControlBrief` summaries (`GET /v1/runs/{id}/brief`, `<= 2 KB` with native `Usage`), unified `POST /v1/runs/{id}/channel` (`ag_channel` for turn-based `Run` messaging, CAS subtree gate approval, and authenticated loopback `Daemon` service RPC), lossless single-line JSON `content[0].text` parity for MCP hosts, and `--client agy|gemini --mcp-only` installation.
- **`create-sop` v0.8.0 & New Examples (`hello-rocm-ppt`, `agent-hub`):** Upgraded built-in `create-sop` to two-stage clarify/build authoring with deterministic script embedding and synthetic pass/fail verifier replay (`examples/test_create_sop.py`), added the [`examples/hello-rocm-ppt`](examples/hello-rocm-ppt/README.md) editable PowerPoint SOP pair (`content-brief` + `dashi-ppt-v2`), and included the self-contained local capability service [`examples/agent-hub`](examples/agent-hub/README.md) (`v0.1.0`).

### Fixed

- **Process Identity, Cancellation & Blocking Isolation:** Verified daemon/agentd binary and PID identity across restarts, isolated blocking Git/SQLite/process work from async HTTP loops, hardened `ControlBrief` SVG/UI projection in `/trace/live` and `docs/showcase`, and embedded `hub-toolkit` v1 directly in the repository for reproducible offline compilation.

---

## v0.3.2 - 2026-12-03

### Added

- **Centralized `TurnRecord` Persistence & Stateless Adapter:** `PodController` freezes each turn's rendered prompt into `CoreApi` (`input_ref` SHA256) prior to container dispatch and records normalized `AgentEvent` JSONL (`events_ref`), `started_at_ms`, and per-turn `Usage` inside `AgentStatus.turns` (projected into `/trace/live`), leaving `Adapter` purely stateless.
- **Full Agent MCP Operation Audit & Concise `expand`:** All 8 Pod primitives (`query_memory`, `put_memory`, `put_artifact`, `diff`, `fork`, `merge`, `mention`, `expand`), including read-only queries and rejected calls, are centrally logged in `events` (`agent_tool_called` / `agent_tool_rejected`); `expand` now accepts concise `[{id, goal, ...}]` specs with conserved `Quota` splitting and strict `write_paths` / `host_tools` confinement.
- **Binary Artifact Streaming (`256 MiB`):** Raised HTTP body limit to `256 MiB` and upgraded `CoreClient::put_artifact` / `POST /v1/artifacts` to raw binary streaming via `x-artifact-media-type` (retaining backwards-compatible JSON Base64 support).

### Fixed

- **Post-Verify Output Sealing & Rollback Safety:** Deferred `merge(output_files=...)` artifact capture until after `main` merge and `spec/verify_*.py` pass, cross-checked declared `outputs` against verified `io.outputs` SHA256 digests, forbade non-`main` `seal_pod` or unsealed output publication, and restored exact `pre_sync_dst` `HEAD` on rollback.
- **Subprocess Wall-Clock Timeouts, Codex CLI Flags, UTF-8 Paths & Event Tail Window:** Enforced `max_wall_secs` process-group termination on stuck containers and bounded verifier scripts, standardized `Codex` non-interactive execution flags, added `-c core.quotepath=false` for UTF-8 Git paths, fixed root-Pod `expand` join wakeup, and updated `/trace/live` to project the latest 200 events.

---

## v0.3.1 - 2026-12-01

### Added

- **Bidirectional Agent Adapter IR (`ToolMcpMount` + `agent-mcp`):** Container-scoped Pod MCP server (`agentgenome agent-mcp`) and CLI bridge (`agentgenome agent-tool`) dynamically exposing granted Pod primitives (`diff`, `mention`, `merge`, `fork`, `expand`, `query_memory`, `put_memory`, `put_artifact`) across Claude Code, Codex, Qoder, and Pi, paired with pluggable `WorkspaceMaterializer` (`output_files` relative path materialization) and full `stream-json` tool/usage event folding.
- **Orthogonal Outer Lifecycle (`Package` · `Run` · `Artifact` + `RuntimeProfile`):** Added symmetric HTTP artifact retrieval (`GET /v1/artifacts/{sha256}` + `ag_export_outputs` / `agentgenome export`), unified `~/.agentgenome/packages/<name>` registry (`ag_install_package` / `agentgenome package-install`, `<name | path>` addressing), optional `spec.runtime` decoupled via `~/.agentgenome/runtime.json` (with strict `requireExactModel` enforcement), and an end-to-end `release-guard` Quickstart walkthrough.

### Fixed

- **Scheduler Feedback, Stall Reclaim & Turn-Boundary Safe Handoff:** Added automatic merger wakeup on `merge` / `spec/verify_*.py` rejection, bounded unsealed-idle Pod nudge & downstream `depends_on` convergence, turn-boundary intent gating (`Starting|Active` deferred, `Failed|Unknown` discarded), raw porcelain leading-space preservation on `.genome/*` sandbox checks, single-agent `main` self-seal CAS safety, and pipe-delimited container bearer tokens (`agent|<run>|<worker>|<agent>`).

---

## v0.3.0 - 2026-12-01

### Added

- **Zero-setup `/agentgenome` CLI entry & multi-platform installer:** Added `agentgenome install`, `agentgenome up/stop`, and built-in MCP `stdio` bridge (`agentgenome mcp`) that connects to or auto-starts `~/.agentgenome` across Claude Code, Qoder, Codex, and Pi, paired with root `install.sh` and GitHub Actions Releases (`linux-x86_64`, `macos-arm64`, `macos-x86_64`).
- **Clean-slate 6-module hexagonal runtime (`rust/src/`):** Rebuilt around zero-out-degree `core/` (`protocol`, `api`, `tools`, `scheduler`, `controller`, `server`, `client`) with isolated L1 satellites (`database`, `adapter`, `trace`, `teacher`) and `cli::bootstrap` dependency injection, verified by the 12-rule `tools/rust-diag-tool` static analyzer.
- **Kubernetes-aligned 3-layer data plane (`Node -> Worker Pod -> Agent Container`):** Single-column SQLite `Spec`/`Status` CAS isolation, Pod Namespace dual-layer Git worktrees (`main` + `@feat-*`), conserved 5-dimensional `Quota` budgets, post-turn `write_paths` sandbox rollback, and pre-seal `spec/verify_*.py` contract gates.
- **Six declarative collaboration & recursion primitives:** `fork`, `diff`, `merge`, `mention` (`@`), `expand`, and `join`, paired with `Memory Index` (`query_memory` / `put_memory`) and 3-tier `Mail` signal filtering.
- **`agentgenome.io/v1` Standard Package Compiler & Draft Lifecycle:** Zero-external-dependency static compiler enforcing 6 admission gates (`agentgenome compile`), zero-process `DesiredRunState::Draft` registration (`agentgenome draft`), and CAS input binding (`agentgenome apply`).
- **Built-in `create-sop` v0.3.0 meta-workflow (`examples/create-sop/`):** Converts plain-language SOP requirements and existing helper scripts into verified `agentgenome.io/v1` packages using retrosynthetic `flowchart BT` artifact DAG validation, 100% reusable script mounting, and rule-by-rule adversarial verifier self-testing (`mutation_score == 1.0`).
- **Interactive 3-layer SVG Live Web Trace (`/trace/live`):** Goal-oriented Artifact Dependency SVG (`LR` forward synthesis / `BT` backward provenance toggle, `★` bottleneck, `⚡` shortest tracer path, `⏸` `startGate`), intra-stage `Worker` `dependsOn` SVG, Pod multi-container branch routing SVG, and collapsible inline `agents/*.md` & `spec/verify_*.py` source previews under strict `style-src 'self'` CSP.

### Changed

- Unified vendor container drivers (`PiDriver`, `CliDriver` for `codex`/`qoder`/`claude`, `ProgramDriver`) onto a single shared `adapter::ir::AgentEvent` reducer with `--allowed-tools` and exact model flag mapping.
- Replaced legacy `Graph /2` documentation and pre-refactor examples with `agentgenome.io/v1` specifications and verified packages.

---

## v0.2.0 - 2026-11-10

### Changed

- Replaced the historical Python prototype (`07fdb94`) with a single Rust Core runtime authority.
- Added initial adapters for Pi, Codex, Qoder, and Claude alongside local release manifest tooling (`bin/setup.mjs`, `tools/prepare-release.mjs`).

### Verified

- Validated on Linux x86_64 (`glibc`) as a local build (`private: true`, not published to npm or public binary registries).
