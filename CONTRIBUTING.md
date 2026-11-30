# Contributing to AgentGenome

AgentGenome's runtime is a single Rust crate under [`rust/`](rust/Cargo.toml) structured as a **6-module hexagonal architecture**. Before making changes, read the [README](README.md), [Control Plane & Data Plane Architecture](docs/architecture.md), and [Module-to-Interface Reference](docs/module-interface-map.md).

---

## Development Prerequisites

- **Rust:** Stable Rust toolchain supporting `edition = "2024"`, `rustfmt`, and `clippy`.
- **Git:** Required at runtime and during E2E tests for `GitNamespaceManager` Pod worktree provisioning.
- **Python 3:** Used by deterministic `spec/verify_*.py` verifiers in [`examples/create-sop/`](examples/create-sop/genome.yaml). Python is not linked into the Core binary.
- **Node.js 20+:** Used to run `/trace/live` UI verification (`rust/tests/trace_live_ui.test.mjs`).

---

## Build and Verification Gates

Run the verification suite from the repository root before submitting any change:

```bash
# 1. Formatting, locked build, and Rust hexagonal E2E suite
cargo fmt --manifest-path rust/Cargo.toml -- --check
cargo build --locked --manifest-path rust/Cargo.toml
cargo test --locked --manifest-path rust/Cargo.toml

# 2. Zero-warning Clippy check (forbids unwrap/expect in production library code)
cargo clippy --manifest-path rust/Cargo.toml --lib -- \
  -D warnings -D clippy::unwrap_used -D clippy::expect_used

# 3. Live Web Trace 3-layer SVG & strict CSP verification
node --test rust/tests/trace_live_ui.test.mjs
```

---

## Architectural Invariants

1. **Hexagonal Dependency Direction (`core` Out-Degree = 0):**
   - `rust/src/core/` defines domain protocols, CAS APIs, `Scheduler`, `PodController`, HTTP server, and client SDK with **zero imports** from `database`, `adapter`, `trace`, `teacher`, or `cli`.
   - Satellite modules (`database`, `adapter`, `trace`, `teacher`) depend only on `core` and never import one another laterally.
   - `cli::bootstrap` is the sole composition root.
2. **Strict `Spec` vs. `Status` Ownership & CAS:**
   - Only Publishers and `Scheduler` mutate `Worker`/`Agent` `Spec` and `Run`/`Node` lifecycle phases.
   - `PodController` performs physical Git worktree and `AgentRuntime` operations inside non-blocking tasks and reports only observed `Status` via `CoreApi` CAS (`expected_revision`).
3. **Physical Exit != Business Success:**
   - Never treat an `Agent` process exiting `0` as stage completion. Outputs must pass `write_paths` checks, authorized `merge`, output presence verification, and `spec/verify_*.py` exit `0`.
4. **No Speculative Dependencies or Silent Fallbacks:**
   - Keep `rust/Cargo.toml` minimal (`--locked`). When `requireExactModel: true` is declared, never silently fall back to an unverified model.
5. **Standard Package Hygiene (`examples/`):**
   - Packages under `examples/` must pass `agentgenome compile`, contain zero hardcoded host paths (`/home/`, `/Users/`, `/root/`, `~/`), and keep `spec/verify_*.py` verified against both passing and adversarial fixtures.

---

## Pull Request Hygiene

- Keep each change focused on a clear, single responsibility and document exact verification commands and outputs.
- Never commit API keys, bearer tokens, `.agentgenome-data/` SQLite runtime directories, session logs, or local environments.
- Preserve existing license headers and third-party attribution notices.
