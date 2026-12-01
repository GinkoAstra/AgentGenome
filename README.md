<div align="center">

# AgentGenome

**Stop trusting *"All done!"* — turn repeatable SOPs into visual, verifiable AI workflows.**

Preview the entire plan at **0 token cost**, pause before risky actions, and require runnable proof at every step.

[![Interactive Tour](https://img.shields.io/badge/Live_Demo-Interactive_Tour-38bdf8?style=flat-square)](https://ginkoastra.github.io/AgentGenome/)
[![CLI Support](https://img.shields.io/badge/Works_With-Claude_%7C_Codex_%7C_Qoder_%7C_Pi-818cf8?style=flat-square)](docs/quickstart.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-34d399?style=flat-square)](LICENSE)

[Why AgentGenome](#why-agentgenome) · [Key Capabilities](#key-capabilities) · [Built-In Meta-SOP](#built-in-meta-sop-create-sop) · [Quickstart](#quickstart) · [Docs](#documentation) · [Citation](#citation)

</div>

<p align="center">
  <img src="docs/assets/hero-workflow.svg" alt="AgentGenome Workflow: Package SOP, Preview at 0 Tokens, Pause at Human Gate, Deliver with Auto Verification" width="100%">
</p>

---

## Why AgentGenome

Chat-based AI agents are great for one-off exploration, but they break down on **repeatable operational and engineering SOPs**: you end up pasting the same 10-step instructions into every new session, burning tokens before seeing the execution plan, and discovering silent mistakes after an agent claims *"Task complete!"*

<p align="center">
  <img src="docs/assets/why-agentgenome.svg" alt="Without AgentGenome vs With AgentGenome" width="100%">
</p>

---

## Key Capabilities

- **Generate Reusable SOPs from Plain Rules (`create-sop`)** — Feed raw requirements and your existing scripts into the built-in meta-workflow to automatically produce a reusable SOP package with hard token/time budgets and rule-by-rule verification checks.
- **0-Token Visual Draft Preview (`/trace/live`)** — Register any workflow as a draft to inspect its dependency graph, critical bottlenecks (`★`), shortest path (`⚡`), prompts, and check scripts in your browser before spending a single token.
- **Look-Before-You-Leap Safety (`⏸ Human Gate`)** — Run read-only discovery and security audits first, then automatically pause for your approval before modifying configs, packing archives, or mutating external targets.
- **Proof Over Promises (Isolated Review & Auto-Rollback)** — Parallel agents work in isolated workspaces without overwriting each other; deliverables only pass when independent read-only review and deterministic check scripts succeed (failures roll back cleanly).
- **Bring Your Own AI CLI** — Run workflows with **Claude Code**, **Codex**, **Qoder**, **Pi**, or pure local scripts without rewriting your SOP.

<p align="center">
  <img src="docs/assets/trace-live-preview.png" alt="AgentGenome Live Web Trace UI showing visual dependency graph, bottleneck badges, human approval gate, and contract inspector" width="100%">
</p>

---

## Built-In Meta-SOP: `create-sop`

Instead of hand-writing YAML from scratch, AgentGenome ships with **[`examples/create-sop/`](examples/create-sop/genome.yaml)** — a self-verifying workflow generator that turns any repeatable task into a ready-to-run package:

1. **Extract Rules & Reuse Your Scripts** — Parses plain-language SOP requirements into numbered rules and mounts your existing helper scripts (`100%` reuse check) instead of letting LLMs guess deterministic logic.
2. **Design a Minimal, Safe Graph** — Works backward from the final deliverable to derive only necessary stages, automatically enforcing read-only audits or `⏸ Human Gates` ahead of external side effects.
3. **Self-Test Every Check Script (`mutation_score == 1.0`)** — Generates both passing and rule-violating test fixtures for every `verify_*.py` gate so broken outputs can never slip through, then outputs a clickable `/trace/live` preview link.

Explore the package in **[`examples/README.md`](examples/README.md)**.

---

## Quickstart

### 1. Install on macOS or Linux

```bash
curl -fsSL https://raw.githubusercontent.com/GinkoAstra/AgentGenome/main/install.sh | sh
```

This downloads the prebuilt release binary (**macOS Apple Silicon**, **macOS Intel**, or **Linux x86_64**), verifies its SHA256 checksum, and registers `/agentgenome` into your installed AI CLIs (**Claude Code**, **Qoder**, **Codex**, **Pi**).

### 2. Open Your AI CLI and Run `/agentgenome`

```text
/agentgenome
```

`/agentgenome` connects to your local AgentGenome server (or **starts it automatically in the background** if it isn't running yet).

### 3. Example: Create, Inspect & Reuse Your Own SOP (`release-guard`)

```text
# 1) Create once from plain rules (+ optional existing scripts) via built-in `create-sop`:
> Create a reusable `release-guard` SOP: run a read-only secret scan and ./scripts/check_changelog.py
  first, pause for my approval, then build a release tarball verified by SHA256.
  -> Saved to ~/.agentgenome/packages/release-guard & drafted at 0 tokens:
     http://127.0.0.1:18731/trace/live?run=run-...

# 2) Inspect the graph at 0 tokens in /trace/live, then run & approve the ⏸ gate:
> Run release-guard on ./repo_manifest.json, pause at the audit gate, and export outputs to ./dist

# 3) Reuse anytime later in any new CLI session (or terminal / CI) by package name:
> /agentgenome   ->   Run release-guard on ./another-service
```

```bash
# Equivalent terminal / CI commands by package name:
agentgenome packages
agentgenome draft release-guard
agentgenome apply <RUN_ID> --input repo_manifest=./repo_manifest.json
agentgenome export <RUN_ID> --out ./dist
```

<details>
<summary><b>Build from source (Rust)</b></summary>

```bash
cargo build --release --locked --manifest-path rust/Cargo.toml
./rust/target/release/agentgenome install
```
</details>

Want a zero-install click-through first? Open the **[Interactive Browser Tour](https://ginkoastra.github.io/AgentGenome/)**.

---

## Documentation

- **[Quickstart Guide](docs/quickstart.md)** — Full walkthrough: draft preview, running workflows, and approving human gates.
- **[Authoring SOP Packages](docs/package-spec.md)** — Standard `agentgenome.io/v1` package spec and `create-sop` rules.
- **[Live Web Trace Guide](docs/trace.md)** — Navigating forward/backward dependency graphs, bottlenecks, and live run progress.
- **[Core Concepts](docs/concepts.md)** & **[Architecture](docs/architecture.md)** — Design principles and internals for contributors ([Contributing](CONTRIBUTING.md)).

## Citation

```bibtex
@software{agentgenome2026,
  author = {GinkoAstra},
  title = {AgentGenome: Verification-Pinned Executable Task Graphs for LLM Agents},
  year = {2026},
  url = {https://github.com/GinkoAstra/AgentGenome}
}
```

## License

[MIT](LICENSE). Existing copyright notices are preserved in the license file.
