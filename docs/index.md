# AgentGenome Documentation

AgentGenome is a Kubernetes-inspired Rust control plane and execution runtime for turning confirmed Standard Operating Procedures (SOPs) into declarative, verified, multi-container Agent workflows (`Node -> Worker Pod -> Agent Container`).

Choose the guide that matches what you want to do.

## Start and Operate

- **[Project README](../README.md)** — Overview, problem statement, quickstart, standard packages, architecture, and operational boundaries.
- **[Quickstart](quickstart.md)** — Build the native Rust binary, run zero-token static compilation, preview a `not_applied` draft in `/trace/live`, apply real inputs, and approve human `startGate` checkpoints.
- **[Live Web Trace (`trace.md`)](trace.md)** — Inspect the three-layer interactive SVG artifact DAG (`LR` forward synthesis / `BT` backward provenance), stage `Worker` graphs, Pod branch routing, and read-only HTTP endpoints.
- **[Interactive Product Tour](showcase/)** — A dependency-free static browser walkthrough using scripted data (no runtime or model credentials required).

## Domain Model and Authoring

- **[Core Concepts](concepts.md)** — Deep dive into `Run`, `Node` (Service), `Worker` (Pod + Git worktrees), `Agent` (Container CRI), `Spec`/`Status` CAS isolation, quota conservation, the 6 declarative primitives (`fork`, `diff`, `merge`, `mention`, `expand`, `join`), 3-tier `Mail` filtering, and `Memory Index`.
- **[Package Specification & `create-sop` Guide](package-spec.md)** — Authoritative reference for `agentgenome.io/v1` packages (`genome.yaml`, stateless `agents/*.md`, `spec/verify_*.py`, `mounts/`, `tests/`), the 6 static `Compiler` admission gates, and the 4-step retrosynthetic `create-sop` v0.3.0 workflow (`mutation_score == 1.0`).
- **[Standard Package Reference](../examples/README.md)** — Overview of the built-in `create-sop` (`agentgenome.io/v1`) meta-SOP package.

## Architecture and Contributing

- **[Control Plane & Data Plane Architecture](architecture.md)** — The 6-module hexagonal runtime (`core` out-degree = 0), Pod Namespace dual-layer Git worktrees, watch-driven `Scheduler` and `PodController` loops, and unified `Adapter` CRI (`AgentEvent` IR).
- **[Module-to-Interface Map](module-interface-map.md)** — Exact `rust/src/` physical layout, star-shaped dependency graph, and `Trait`/`Struct` contracts across L0/L1/L2.
- **[Contributing Guide](../CONTRIBUTING.md)** — Build requirements, verification gates, and engineering invariants.
- **[Changelog](../CHANGELOG.md)** — Release history and notable runtime changes.
