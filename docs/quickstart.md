# Quickstart

AgentGenome is designed to run directly from inside your existing AI CLI (**Claude Code**, **Qoder**, **Codex**, or **Pi**) with **zero manual server setup**.

---

## 1. One-Line Install (macOS & Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/GinkoAstra/AgentGenome/main/install.sh | sh
```

Supported prebuilt platforms:
- **macOS (Apple Silicon `arm64`)**
- **macOS (Intel `x86_64`)**
- **Linux (`x86_64`)**

What the installer does:
1. Downloads the prebuilt `agentgenome` binary from [GitHub Releases](https://github.com/GinkoAstra/AgentGenome/releases) and verifies its `SHA256SUMS` digest.
2. Installs `agentgenome` to `~/.local/bin/agentgenome` and unpacks the built-in [`create-sop`](../examples/create-sop/genome.yaml) meta-workflow into `~/.agentgenome/packages/create-sop`.
3. Non-destructively registers the `/agentgenome` entry and MCP bridge into your detected AI CLIs (`~/.claude`, `~/.qoder`, `~/.codex`, `~/.pi/agent`).

*(To target a single CLI explicitly, pass `-- --client qoder`, `claude`, `codex`, or `pi`.)*

---

## 2. Activate `/agentgenome` Inside Your AI CLI

Open a new session in **Claude Code**, **Qoder (`qodercli`)**, **Codex**, or **Pi**, and enter:

```text
/agentgenome
```

### What happens automatically:
1. **Connect or Auto-Start:** `/agentgenome` checks your local AgentGenome daemon (`~/.agentgenome`). If it is already running, it connects immediately; if not, it **automatically starts the persistent background daemon** and returns your clickable **Live Web Trace** URL (`http://127.0.0.1:18731/trace/live`).
2. **Preview at 0 Token Cost (`Draft`):** Ask `/agentgenome` to preview `create-sop` or any SOP directory. It registers a `not_applied` draft and gives you a direct `/trace/live?run=<RUN_ID>` link to inspect the 5-column SVG dependency graph, bottlenecks (`★`), human gates (`⏸`), prompts, and check scripts before spending a single token.
3. **Create & Run Verified SOPs:** Describe a repeatable workflow in plain language (pointing to any existing scripts you want reused). `/agentgenome` compiles, previews, runs isolated branch pods, pauses at `⏸ startGate` checkpoints for your confirmation, and verifies outputs automatically.

Closing your CLI session **never terminates** active Runs—reconnect anytime with `/agentgenome` or inspect `/trace/live` in your browser.

---

## 3. Direct CLI Commands (Optional)

Every action performed by `/agentgenome` is also available directly on the command line (automatically connecting to or starting `~/.agentgenome` when `--endpoint` is omitted):

```bash
# Check or start the background daemon (~/.agentgenome)
agentgenome up

# Preview the built-in create-sop workflow at 0 tokens & print /trace/live URL
agentgenome draft

# Preview or statically validate a custom SOP directory (0 tokens, 6 gates)
agentgenome compile ./my-sop
agentgenome draft ./my-sop

# Run a draft with concrete input files
agentgenome apply <RUN_ID> \
  --input raw_requirement=examples/create-sop/tests/sample-requirement/raw_requirement.md \
  --input existing_materials=examples/create-sop/tests/sample-requirement/existing_materials.json

# Stop the background daemon when no longer needed
agentgenome stop
```

---

## 4. Build from Source (Optional)

If you prefer building from source (requires stable Rust `edition = "2024"` and `git`):

```bash
git clone https://github.com/GinkoAstra/AgentGenome.git
cd AgentGenome
cargo build --release --locked --manifest-path rust/Cargo.toml
./rust/target/release/agentgenome install
```

## Next Steps

- Learn the execution model in **[Core Concepts](concepts.md)**.
- Author custom SOP packages using **[Package Specification & `create-sop`](package-spec.md)**.
- Explore the **[Live Web Trace Guide](trace.md)** and **[Architecture](architecture.md)**.
