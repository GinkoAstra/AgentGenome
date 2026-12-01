# Quickstart

AgentGenome runs directly from inside your existing AI CLI (**Claude Code**, **Qoder**, **Codex**, or **Pi**) with **zero manual server setup**, organized around three orthogonal concepts:
- **`Package` (`~/.agentgenome/packages/<name>`):** Reusable, statically verified SOP definitions (`create-sop` is pre-installed).
- **`Run` (`not_applied -> running -> succeeded`):** An execution instance with a `0`-token visual draft, `⏸` human gates, and branch sandboxes.
- **`Artifact` (`put` ↔ `export`):** SHA256-verified inputs and deliverables.

---

## 1. One-Line Install (macOS & Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/GinkoAstra/AgentGenome/main/install.sh | sh
```

Supported prebuilt platforms: **macOS (`arm64` & `x86_64`)** and **Linux (`x86_64`)**.

What the installer sets up:
1. Verifies `SHA256SUMS` and installs `agentgenome` to `~/.local/bin/agentgenome`.
2. Materializes the built-in [`create-sop`](../examples/create-sop/genome.yaml) package into `~/.agentgenome/packages/create-sop` and records your host `RuntimeProfile` (`~/.agentgenome/runtime.json`).
3. Non-destructively registers `/agentgenome` and its MCP bridge into your detected AI CLIs (`~/.claude`, `~/.qoder`, `~/.codex`, `~/.pi/agent`).

*(To bind a specific default CLI explicitly, pass `sh -s -- --client claude`, `codex`, `qoder`, or `pi`.)*

---

## 2. Walkthrough: Create, Inspect & Reuse Your Own SOP (`release-guard`)

### Step 1 · Activate `/agentgenome` & Create Your SOP (`create-sop` → `Package`)

Open a session in **Claude Code**, **Qoder**, **Codex**, or **Pi**, and enter:

```text
/agentgenome
```

`/agentgenome` connects to your local daemon (or **auto-starts it in the background**) and prints your Live Web Trace URL (`http://127.0.0.1:18731/trace/live`). Now describe a repeatable task in plain English:

```text
Create a reusable `release-guard` SOP:
1. Run a read-only scan for leaked secrets and execute `./scripts/check_changelog.py`.
2. Pause for my confirmation before creating any release bundle.
3. Build the release tarball and verify its SHA256 checksum.
```

Behind the scenes, `/agentgenome` runs `create-sop`, which:
- Extracts numbered rules and verifies `100%` script mounting/reuse (`./scripts/check_changelog.py`).
- Synthesizes a minimal 2-stage DAG (`audit_report` → `⏸ startGate` → `verified_bundle`).
- Self-tests every generated `spec/verify_*.py` script against both passing and rule-violating fixtures (`mutation_score == 1.0`).
- Installs the verified package into **`~/.agentgenome/packages/release-guard`** (`ag_install_package`) and registers a `not_applied` preview draft.

### Step 2 · Inspect the Plan at `0` Tokens (`Package` → Draft `Run`)

Before spending a single execution token, open the returned preview link:

```text
http://127.0.0.1:18731/trace/live?run=<DRAFT_RUN_ID>
```

In the 3-zone `/trace/live` workbench, you can verify:
- **`① WORKFLOW DAG`:** Toggle **LR (Forward)** / **BT (Backward)** views, check bottleneck badges (`★`), and confirm the `⏸` human gate sits ahead of side effects.
- **`② HIERARCHY`:** Inspect isolated Git worktree branches (`main` vs `feat-*`) and conserved token/call budgets.
- **`③ INSPECTOR`:** Read the exact container prompts and `spec/verify_*.py` exit gates inline.

### Step 3 · Run, Approve the `⏸` Gate & Export Outputs (`Run` → `Artifact`)

Back in your CLI chat:

```text
Run `release-guard` on `./repo_manifest.json` and export the verified outputs to `./dist`.
```

1. **Read-Only Audit:** Stage 1 executes inside an isolated Pod worktree and seals `audit_report` only after `verify_audit.py` exits `0`.
2. **Human Gate Pause (`⏸`):** Stage 2 automatically pauses (`waiting_gate`) and surfaces the audit summary in chat.
3. **Approve & Export:** Reply **`Approve`** → `ag_approve_gate` unlocks Stage 2 → once `verify_bundle.py` passes, `ag_export_outputs` writes the SHA256-verified deliverables directly into `./dist/`.

### Step 4 · Invoke Anytime Later Across Sessions & Projects

Because `release-guard` is registered in `~/.agentgenome/packages/release-guard`, you never need to re-describe the prompt or locate file paths again:

- **In any future AI CLI session:**
  ```text
  /agentgenome
  # ag_connect automatically discovers `release-guard` in your installed packages:
  > Run `release-guard` on `./service-b/repo_manifest.json`
  ```
- **From your terminal or CI pipeline:**
  ```bash
  # Discover all installed SOP packages & their declared inputs/outputs
  agentgenome packages

  # Preview `release-guard` by package name at 0 tokens
  agentgenome draft release-guard

  # Bind concrete input files & start execution
  agentgenome apply <RUN_ID> --input repo_manifest=./repo_manifest.json

  # Export verified Run outputs to a local directory
  agentgenome export <RUN_ID> --out ./dist
  ```

---

## 3. CLI Reference (`Package` · `Run` · `Artifact`)

```bash
# Daemon lifecycle (auto-started by all commands below when omitted)
agentgenome up
agentgenome stop

# Package registry (~/.agentgenome/packages/<name>)
agentgenome packages
agentgenome compile [<PKG_NAME_OR_DIR>]
agentgenome package-install [<DIR_OR_TAR> | --from-run <CREATE_RUN_ID>]

# Run & Artifact lifecycle
agentgenome draft [<PKG_NAME_OR_DIR>]
agentgenome apply <RUN_ID> --input <KEY>=<FILE>
agentgenome export <RUN_ID> --out <DIR>
```

---

## 4. Build from Source (Optional)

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
- Explore the **[Live Web Trace Guide](trace.md)** and **[Architecture](architecture.md)**.
