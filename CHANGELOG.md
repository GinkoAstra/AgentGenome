# Changelog

Notable changes to AgentGenome are documented in this file.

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
