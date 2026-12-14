<div align="center">

# AgentGenome

**Stop trusting *"All done!"* — turn repeatable SOPs into visual, verifiable AI workflows.**

Just type `/agentgenome` inside your AI CLI to preview the full plan at **0 token cost**, pause at human gates before risky actions, and seal deliverables only after runnable verification passes.

[![Latest Release](https://img.shields.io/github/v/release/GinkoAstra/AgentGenome?label=Release&color=10b981&style=flat-square)](https://github.com/GinkoAstra/AgentGenome/releases/latest)
[![Interactive Tour](https://img.shields.io/badge/Live_Demo-Interactive_Tour-38bdf8?style=flat-square)](https://ginkoastra.github.io/AgentGenome/)
[![CLI Support](https://img.shields.io/badge/Works_With-Claude_%7C_Codex_%7C_Qoder_%7C_Pi-818cf8?style=flat-square)](docs/quickstart.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-34d399?style=flat-square)](LICENSE)

[Why AgentGenome](#why-agentgenome) · [Capabilities](#key-capabilities) · [Quickstart](#quickstart) · [Built-In `create-sop`](#built-in-meta-sop-create-sop) · [Docs](#documentation) · [Citation](#citation)

</div>

<p align="center">
  <img src="docs/assets/hero-workflow.svg" alt="AgentGenome Workflow: Package SOP, Preview at 0 Tokens, Pause at Human Gate, Deliver with Auto Verification" width="100%">
</p>

---

## Why AgentGenome

Chat-based AI agents excel at open-ended exploration, yet break down on **repeatable engineering and operational SOPs**: you paste the same 10-step prompt into every session, burn tokens before seeing the plan, and discover silent omissions after an agent announces *"Task complete!"*

<p align="center">
  <img src="docs/assets/why-agentgenome.svg" alt="Without AgentGenome vs With AgentGenome" width="100%">
</p>

---

## Key Capabilities

| Capability | What You Get in Practice |
| :--- | :--- |
| **Native `/agentgenome` Inside Your CLI** | Zero manual server setup — type `/agentgenome` in **Claude Code**, **Codex**, **Qoder**, or **Pi** and the local service starts automatically in the background. |
| **0-Token Visual Draft (`/trace/live`)** | Preview any SOP's forward/backward dependency graph, bottlenecks (`★`), shortest path (`⚡`), prompts, and check scripts in your browser before spending `$0`. |
| **Pause Before Risk (`⏸ Human Gate`)** | Run read-only discovery and audits first, then hold automatically in chat for your approval before modifying configs, packing releases, or touching external targets. |
| **Post-Verify Deliverable Sealing** | Agents work in isolated Git worktrees (`main` vs `@feat-*`); outputs are hashed and exported **only after** branch merge and `verify_*.py` exit `0` (failures auto-rollback). |
| **100% Centralized Turn & MCP Audit** | Every container turn freezes its exact input prompt (`SHA256`), normalized event stream, wall-clock timeout, and all Pod MCP tool calls/rejections in the local server. |
| **Plain Rules → Reusable SOP (`create-sop`)** | Built-in meta-workflow extracts rules, enforces `100%` reuse of your existing helper scripts, and adversarial-tests every generated check script (`mutation_score == 1.0`). |

---

## Quickstart

<p align="center">
  <img src="docs/assets/quickstart-demo.svg" alt="Animated /agentgenome Quickstart: Install once, type /agentgenome inside your AI CLI, preview at 0 tokens, approve human gate, and export SHA256-verified deliverables" width="100%">
</p>

### 1. Install Once (macOS & Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/GinkoAstra/AgentGenome/main/install.sh | sh
```

Downloads the prebuilt binary (**macOS Apple Silicon**, **macOS Intel**, or **Linux x86_64**), verifies `SHA256SUMS`, unpacks the built-in `create-sop` workflow, and registers **`/agentgenome`** into your installed AI CLIs (**Claude Code**, **Codex**, **Qoder**, **Pi**).

### 2. Open Your AI CLI and Type `/agentgenome`

You never need to start a server manually — open **Claude Code**, **Codex**, **Qoder**, or **Pi** and enter:

```text
/agentgenome
```

`/agentgenome` automatically starts/connects to your local background service, discovers your installed SOPs, and gives you your live workbench URL (`http://127.0.0.1:18731/trace/live`).

### 3. Preview, Create & Reuse SOPs Right in Chat

Everything happens through `/agentgenome` inside your AI CLI conversation:

```text
# Instant 0-token visual preview of the built-in `create-sop` workflow (zero files needed):
> Preview `create-sop` so I can inspect the workflow graph first
  ✔ Draft ready ($0 spent) → http://127.0.0.1:18731/trace/live?run=run-...

# Turn plain rules (+ optional existing scripts) into your own reusable SOP:
> Create a reusable `release-guard` SOP: scan for leaked secrets first,
  pause for my approval, then build a SHA256-verified release tarball.
  ✔ Verified (mutation_score=1.0) & saved to ~/.agentgenome/packages/release-guard

# Run, approve the ⏸ gate right in chat, and export verified deliverables:
> Run `release-guard` on ./manifest.json and export verified outputs to ./dist
  ⏸ Paused after read-only audit → reply "Approve" → exported to ./dist/

# Reuse anytime in any future CLI session just by name:
> /agentgenome   →   Run `release-guard` on ./another-service/manifest.json
```

<p align="center">
  <img src="docs/assets/trace-live-preview.png" alt="AgentGenome Live Web Trace UI showing visual dependency graph, bottleneck badges, human approval gate, and contract inspector" width="100%">
</p>

<details>
<summary><b>Optional: Headless CLI / CI automation & Build from Source (Rust)</b></summary>

If you want to trigger installed SOPs from CI pipelines or shell scripts without opening an AI CLI chat (or override `--backend` / `--model` per run):

```bash
export PATH="$HOME/.local/bin:$PATH"

agentgenome packages
agentgenome draft create-sop                                   # 0-token visual draft
agentgenome draft <PACKAGE> --backend codex --model o3         # optional model override
agentgenome apply <RUN_ID> --input <INPUT_KEY>=./path/to/file  # stream inputs (<= 256 MiB)
agentgenome export <RUN_ID> --out ./dist                       # export verified SHA256 outputs
```

To bind a specific default host CLI during installation or build from source with stable Rust:

```bash
# Bind a specific CLI explicitly (claude | codex | qoder | pi), or MCP-only for agy | gemini:
curl -fsSL https://raw.githubusercontent.com/GinkoAstra/AgentGenome/main/install.sh | sh -s -- --client claude
agentgenome install --client agy --mcp-only

# Or build from source:
cargo build --release --locked --manifest-path rust/Cargo.toml
./rust/target/release/agentgenome install
```
</details>

> Want a zero-install click-through first? Open the **[Interactive Browser Tour](https://ginkoastra.github.io/AgentGenome/)**.

---

## Built-In Meta-SOP: `create-sop`

Instead of hand-writing YAML from scratch, AgentGenome ships with **[`examples/create-sop/`](examples/create-sop/genome.yaml)** — a self-verifying workflow generator invoked automatically through `/agentgenome`:

1. **Extract Rules & Reuse Existing Scripts** — Converts plain-language SOP rules into structured contracts and verifies `100%` mounting/invocation of your existing scripts instead of letting LLMs re-guess deterministic logic.
2. **Synthesize a Minimal, Safe Graph** — Works backward from final deliverables to derive only necessary stages, placing read-only audits or `⏸ Human Gates` ahead of external side effects.
3. **Adversarial Self-Test (`mutation_score == 1.0`)** — Tests every generated `spec/verify_*.py` gate against both passing and rule-violating fixtures before registering the package.

Explore the full structure and included examples — including the **[`hello-rocm` editable PowerPoint SOP pair](examples/hello-rocm-ppt/README.md)** and local **[`agent-hub`](examples/agent-hub/README.md)** service — in **[`examples/README.md`](examples/README.md)**.

---

## Documentation

- **[Quickstart Guide](docs/quickstart.md)** — Full `/agentgenome` chat walkthrough, human gates, and headless CI reference.
- **[Authoring SOP Packages](docs/package-spec.md)** — `agentgenome.io/v1` specification, compiler gates, and `create-sop` rules.
- **[Live Web Trace Guide](docs/trace.md)** — Reading forward/backward dependency graphs, turn prompt/event audits, and Pod branches.
- **[Core Concepts](docs/concepts.md)** & **[Architecture](docs/architecture.md)** — Hexagonal runtime internals ([Contributing](CONTRIBUTING.md)).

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
