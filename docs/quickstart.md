# Quickstart

AgentGenome is designed to be used **directly inside your existing AI CLI** (**Claude Code**, **Codex**, **Qoder**, or **Pi**) via `/agentgenome` — with **zero manual server startup**.

Under the hood, `/agentgenome` manages three orthogonal objects for you:
- **`Package` (`~/.agentgenome/packages/<name>`):** Reusable, statically verified SOP definitions (`create-sop` is pre-installed).
- **`Run` (`not_applied → running → succeeded`):** An execution instance with a `0`-token visual draft, `⏸` human gates, wall-clock timeouts, and isolated Git worktree sandboxes.
- **`Artifact` (`put` ↔ `export`):** Binary-streamed (`<= 256 MiB`), SHA256-verified inputs and post-verify sealed deliverables.

<p align="center">
  <img src="assets/quickstart-demo.svg" alt="Animated /agentgenome Quickstart Walkthrough" width="100%">
</p>

---

## 1. One-Line Install (macOS & Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/GinkoAstra/AgentGenome/main/install.sh | sh
```

Supported prebuilt platforms: **macOS (`arm64` & `x86_64`)** and **Linux (`x86_64`)**.

What the installer configures once:
1. Verifies `SHA256SUMS` and installs `~/.local/bin/agentgenome`.
2. Unpacks the built-in [`create-sop`](../examples/create-sop/genome.yaml) package into `~/.agentgenome/packages/create-sop` and saves your host `RuntimeProfile` (`~/.agentgenome/runtime.json`).
3. Non-destructively registers `/agentgenome` and its MCP bridge into your detected AI CLIs (`~/.claude`, `~/.codex`, `~/.qoder`, `~/.pi/agent`).

*(To bind a specific default CLI explicitly: `curl -fsSL https://raw.githubusercontent.com/GinkoAstra/AgentGenome/main/install.sh | sh -s -- --client claude`, `codex`, `qoder`, or `pi`; for MCP-only hosts such as Antigravity or Gemini CLI, run `agentgenome install --client agy --mcp-only`.)*

---

## 2. Open Your AI CLI and Type `/agentgenome`

Open **Claude Code**, **Codex**, **Qoder**, or **Pi** and enter:

```text
/agentgenome
```

You do **not** need to run `agentgenome serve` or `agentgenome up` yourself — `/agentgenome` automatically connects to your local service (or spawns it detached in the background), discovers all installed SOP packages, and returns your Live Web Trace URL (`http://127.0.0.1:18731/trace/live`).

### First preview: what am I looking at?

`create-sop` builds a reusable workflow. The graph shows how that workflow is
**created**. To see the difference, imagine asking for a list of old logs.
The first run produces a workflow package. Running that package on a log
index produces the list.

Start with this request in chat:

```text
> Preview `create-sop` so I can inspect the workflow graph first
```

Open the returned link. **`not_applied` means the preview is ready.** No
worker has started. Select a stage to see what it must produce. Return to
your AI CLI chat to start a run or approve a gate.

**Using Codex?** The bundled [manifest](../examples/create-sop/genome.yaml)
pins Qoder and `dfmodel`. Installing the Codex integration connects your chat
to AgentGenome, but `--backend codex` on that package will fail the exact-model
check. To try a separate Codex draft, paste this into your chat:

```text
Copy the installed create-sop package to a new local directory named
create-sop-codex. In the copy only, set metadata.name to create-sop-codex
and remove the entire spec.runtime block. Compile that directory with
--backend codex, then draft it with the same backend. Share the preview
link and stop before applying the draft.
```

Check for `backend=codex` in the compile output. For a first run with the
[current repository sample](../examples/create-sop/tests/sample-requirement/),
use `raw_requirement.md` as `raw_requirement` and `existing_materials.json`
as `existing_materials`. Applying the draft starts model work. Review the
proposed inputs and rules before approving the build. The generated workflow
should select only `build-01.gz` (1,024 bytes) from the sample log index.

<details>
<summary>Explore the three areas of the preview</summary>

- **`① WORKFLOW DAG`:** Toggle **LR (Forward)** / **BT (Backward)** views, check bottleneck badges (`★`), and verify `⏸` human gates sit ahead of side effects.
- **`② HIERARCHY`:** Inspect isolated Pod Git branches (`main` vs `feat-*`) and conserved token/call/time quotas.
- **`③ INSPECTOR`:** Read exact container instructions, `spec/verify_*.py` check scripts, and (during/after runs) frozen per-turn prompts and MCP tool audit logs.

</details>

---

## 3. Create, Gate & Reuse Your Own SOP in `/agentgenome`

### Step A · Describe Rules Once (`create-sop` → `Package`)

Still inside `/agentgenome`, describe a repeatable workflow in plain English:

```text
Create a reusable `release-guard` SOP:
1. Run a read-only scan for leaked secrets first.
2. Pause for my approval before building any archive.
3. Pack the release tarball and verify its SHA256 checksum.
```

`/agentgenome` runs `create-sop`, self-tests every generated `spec/verify_*.py` gate against passing and rule-violating fixtures (`mutation_score == 1.0`), installs the verified package into **`~/.agentgenome/packages/release-guard`** (`ag_install_package`), and returns a `0`-token `/trace/live` preview link.

### Step B · Run, Approve the `⏸` Gate & Export Deliverables (`Run` → `Artifact`)

```text
Run `release-guard` on ./repo_manifest.json and export verified outputs to ./dist
```

1. **Read-Only Audit:** Stage 1 executes in an isolated worktree and seals `audit_report` only when `verify_audit.py` exits `0`.
2. **Human Gate Pause (`⏸`):** Stage 2 pauses (`waiting_gate`) and surfaces the audit summary right in your chat.
3. **Approve & Post-Verify Seal:** Reply **`Approve`** → `ag_approve_gate` unlocks Stage 2 → after branch merge and `verify_bundle.py` pass, `PodController` hashes the verified files and `ag_export_outputs` writes them to `./dist/`.

### Step C · Reuse Anytime Across Future Sessions

In any future chat session or repository, your SOP is immediately available by name:

```text
/agentgenome
> Run `release-guard` on ./service-b/repo_manifest.json
```

---

## 4. Optional: Headless CLI & CI Automation

When integrating installed SOPs into shell scripts or CI pipelines (without an interactive AI CLI chat), you can also invoke `~/.local/bin/agentgenome` directly:

```bash
export PATH="$HOME/.local/bin:$PATH"

# List installed SOP packages (~/.agentgenome/packages/<name>)
agentgenome packages

# Create a 0-token draft (optionally override backend & model per run)
agentgenome draft create-sop
agentgenome draft <PKG_NAME_OR_DIR> [--backend codex] [--model o3]

# Bind input files (binary-streamed up to 256 MiB) & start execution
agentgenome apply <RUN_ID> --input <KEY>=<FILE>

# Export post-verify SHA256 deliverables
agentgenome export <RUN_ID> --out <DIR>
```

---

## 5. Build from Source (Optional)

Requires stable Rust (`edition = "2024"`) and `git`:

```bash
git clone https://github.com/GinkoAstra/AgentGenome.git
cd AgentGenome
cargo build --release --locked --manifest-path rust/Cargo.toml
./rust/target/release/agentgenome install
```

## Next Steps

- Learn the execution model in **[Core Concepts](concepts.md)**.
- Author portable SOP packages in **[Package Specification & `create-sop`](package-spec.md)**.
- Explore **[Live Web Trace Guide](trace.md)** and **[Architecture](architecture.md)**.
