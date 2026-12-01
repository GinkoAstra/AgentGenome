# Changelog

Notable changes to AgentGenome are documented in this file.

## Unreleased (`0.2.1-dev`)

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
