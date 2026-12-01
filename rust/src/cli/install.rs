//! Multi-host `/agentgenome` installer (`qoder`, `claude`, `codex`, `pi`) and embedded
//! `create-sop` v0.3.0 package materializer so standalone release binaries work anywhere.

use super::daemon::resolve_home;
use super::packages::RuntimeProfile;
use crate::core::protocol::{Error, Result};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const TOML_BEGIN: &str = "# >>> agentgenome managed entry >>>";
const TOML_END: &str = "# <<< agentgenome managed entry <<<";

const SKILL_MD: &str = "\
---
name: agentgenome
description: Connect to the local AgentGenome service (auto-starting it if needed) to create, preview at 0 tokens, and run verified SOP workflows.
---

# AgentGenome (`/agentgenome`)

You are operating the user's local **AgentGenome** workflow control plane across three orthogonal objects (`Package` · `Run` · `Artifact`) bound to the host's `RuntimeProfile`.

## Immediate Startup Action
1. Call `ag_connect` first (or run `agentgenome up` + `agentgenome packages` if MCP is unavailable).
   - `ag_connect` connects to the running local service (or **auto-starts `~/.agentgenome`** in the background) and returns:
     * `trace_live_url` (`<endpoint>/trace/live`)
     * `runtime` (`~/.agentgenome/runtime.json` default CLI/model binding)
     * `packages` (all reusable SOPs installed in `~/.agentgenome/packages/<name>`, including `create-sop` and any user-created SOPs)
     * `recent_runs`

## Standard Lifecycle Workflows
1. **Create a Reusable SOP (`create-sop` -> `Package`):**
   - Save the user's plain-language requirement to a workspace file (e.g. `.agentgenome-tmp/raw_requirement.md`) and any existing script paths to `.agentgenome-tmp/existing_materials.json` (`{\"scripts\": []}` if none).
   - Draft & apply `create-sop` via `ag_draft_package` (`package: \"create-sop\"`) -> `ag_apply_run`.
   - Once `create-sop` succeeds, call `ag_install_package` with `from_run_id` to register the verified `package_archive` into `~/.agentgenome/packages/<name>` so it is permanently reusable across future sessions, and share its `not_applied` `/trace/live` preview link.
2. **Preview Any SOP at `0` Tokens (`Package` -> Draft `Run`):**
   - Call `ag_draft_package` with `package` set to an installed package name (e.g. `\"release-guard\"`) or a local directory path, and share the returned `view_url` (`<endpoint>/trace/live?run=<RUN_ID>`).
3. **Execute, Approve Human Gates & Export Deliverables (`Run` -> `Artifact`):**
   - After user confirmation, call `ag_apply_run` with `run_id` and file `inputs`.
   - Monitor with `ag_get_run_trace`; if a stage pauses at a `⏸ startGate` (`gate_approved == false`), display the gate prompt and call `ag_approve_gate` **only** after explicit user approval.
   - When `Succeeded`, call `ag_export_outputs` to write verified `Run` deliverables into the user's target directory.
";

const EMBEDDED_CREATE_SOP: &[(&str, &str)] = &[
    (
        "genome.yaml",
        include_str!("../../../examples/create-sop/genome.yaml"),
    ),
    (
        "agents/dag-architect.md",
        include_str!("../../../examples/create-sop/agents/dag-architect.md"),
    ),
    (
        "agents/dag-auditor.md",
        include_str!("../../../examples/create-sop/agents/dag-auditor.md"),
    ),
    (
        "agents/draft-registrar.md",
        include_str!("../../../examples/create-sop/agents/draft-registrar.md"),
    ),
    (
        "agents/pkg-builder.md",
        include_str!("../../../examples/create-sop/agents/pkg-builder.md"),
    ),
    (
        "agents/scope-analyst.md",
        include_str!("../../../examples/create-sop/agents/scope-analyst.md"),
    ),
    (
        "agents/sop-reviewer.md",
        include_str!("../../../examples/create-sop/agents/sop-reviewer.md"),
    ),
    (
        "mounts/scripts/check_static_rules.py",
        include_str!("../../../examples/create-sop/mounts/scripts/check_static_rules.py"),
    ),
    (
        "mounts/scripts/run_verifier_selftest.py",
        include_str!("../../../examples/create-sop/mounts/scripts/run_verifier_selftest.py"),
    ),
    (
        "mounts/scripts/validate_dag_spec.py",
        include_str!("../../../examples/create-sop/mounts/scripts/validate_dag_spec.py"),
    ),
    (
        "mounts/spec/package_rules.json",
        include_str!("../../../examples/create-sop/mounts/spec/package_rules.json"),
    ),
    (
        "spec/verify_blueprint.py",
        include_str!("../../../examples/create-sop/spec/verify_blueprint.py"),
    ),
    (
        "spec/verify_draft_receipt.py",
        include_str!("../../../examples/create-sop/spec/verify_draft_receipt.py"),
    ),
    (
        "spec/verify_package_bundle.py",
        include_str!("../../../examples/create-sop/spec/verify_package_bundle.py"),
    ),
    (
        "tests/sample-requirement/existing_materials.json",
        include_str!(
            "../../../examples/create-sop/tests/sample-requirement/existing_materials.json"
        ),
    ),
    (
        "tests/sample-requirement/raw_requirement.md",
        include_str!("../../../examples/create-sop/tests/sample-requirement/raw_requirement.md"),
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostClient {
    Qoder,
    Claude,
    Codex,
    Pi,
}

impl HostClient {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "qoder" | "qodercli" => Some(Self::Qoder),
            "claude" | "claude-code" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qoder => "qoder",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }
}

pub fn materialize_builtin_packages(ag_home: &Path) -> Result<PathBuf> {
    let pkg_root = ag_home.join("packages").join("create-sop");
    for (rel, content) in EMBEDDED_CREATE_SOP {
        let target = pkg_root.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let needs_write = match fs::read_to_string(&target) {
            Ok(existing) => existing != *content,
            Err(_) => true,
        };
        if needs_write {
            fs::write(&target, content)?;
        }
    }
    Ok(pkg_root)
}

fn user_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| Error::internal("cannot resolve HOME directory"))
}

fn default_host_root(client: HostClient, home: &Path) -> PathBuf {
    match client {
        HostClient::Qoder => std::env::var_os("QODER_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".qoder")),
        HostClient::Claude => std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude")),
        HostClient::Codex => std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex")),
        HostClient::Pi => std::env::var_os("PI_CODING_AGENT_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".pi").join("agent")),
    }
}

fn mcp_args(explicit_data_dir: Option<&Path>) -> Vec<String> {
    let mut a = vec!["mcp".to_owned()];
    if let Some(d) = explicit_data_dir {
        a.push("--data-dir".to_owned());
        a.push(d.display().to_string());
    }
    a
}

fn upsert_json_mcp_entry(
    json_path: &Path,
    exe: &Path,
    explicit_data_dir: Option<&Path>,
    with_stdio_type: bool,
) -> Result<()> {
    if let Some(parent) = json_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut root_obj: Map<String, Value> = if json_path.exists() {
        let raw = fs::read_to_string(json_path)?;
        if raw.trim().is_empty() {
            Map::new()
        } else {
            serde_json::from_str::<Value>(&raw)
                .map_err(|e| {
                    Error::invalid(format!("invalid JSON in `{}`: {e}", json_path.display()))
                })?
                .as_object()
                .cloned()
                .ok_or_else(|| {
                    Error::invalid(format!(
                        "`{}` root must be a JSON object",
                        json_path.display()
                    ))
                })?
        }
    } else {
        Map::new()
    };

    let servers_val = root_obj
        .entry("mcpServers".to_owned())
        .or_insert_with(|| json!({}));
    let servers = servers_val.as_object_mut().ok_or_else(|| {
        Error::invalid(format!(
            "`mcpServers` in `{}` is not an object",
            json_path.display()
        ))
    })?;

    let mut entry = Map::new();
    if with_stdio_type {
        entry.insert("type".into(), json!("stdio"));
    }
    entry.insert("command".into(), json!(exe.display().to_string()));
    entry.insert("args".into(), json!(mcp_args(explicit_data_dir)));
    servers.insert("agentgenome".into(), Value::Object(entry));

    let body = serde_json::to_string_pretty(&Value::Object(root_obj))
        .map_err(|e| Error::internal(format!("serialize JSON: {e}")))?;
    fs::write(json_path, body + "\n")?;
    Ok(())
}

fn remove_json_mcp_entry(json_path: &Path) -> Result<()> {
    if !json_path.exists() {
        return Ok(());
    }
    let raw = fs::read_to_string(json_path)?;
    let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    if let Some(servers) = val.get_mut("mcpServers").and_then(Value::as_object_mut) {
        servers.remove("agentgenome");
        let body = serde_json::to_string_pretty(&val)
            .map_err(|e| Error::internal(format!("serialize JSON: {e}")))?;
        fs::write(json_path, body + "\n")?;
    }
    Ok(())
}

fn strip_toml_managed_block(src: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in src.lines() {
        if line.trim() == TOML_BEGIN {
            skipping = true;
            continue;
        }
        if line.trim() == TOML_END {
            skipping = false;
            continue;
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn upsert_codex_toml(toml_path: &Path, exe: &Path, explicit_data_dir: Option<&Path>) -> Result<()> {
    if let Some(parent) = toml_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = if toml_path.exists() {
        fs::read_to_string(toml_path)?
    } else {
        String::new()
    };
    let mut base = strip_toml_managed_block(&existing);
    if !base.is_empty() && !base.ends_with("\n\n") {
        base.push('\n');
    }
    let cmd_escaped = serde_json::to_string(&exe.display().to_string()).unwrap_or_default();
    let args_escaped = serde_json::to_string(&mcp_args(explicit_data_dir)).unwrap_or_default();
    let block = format!(
        "{TOML_BEGIN}\n[mcp_servers.agentgenome]\ncommand = {cmd_escaped}\nargs = {args_escaped}\n{TOML_END}\n"
    );
    base.push_str(&block);
    fs::write(toml_path, base)?;
    Ok(())
}

fn remove_codex_toml(toml_path: &Path) -> Result<()> {
    if !toml_path.exists() {
        return Ok(());
    }
    let existing = fs::read_to_string(toml_path)?;
    let cleaned = strip_toml_managed_block(&existing);
    fs::write(toml_path, cleaned)?;
    Ok(())
}

pub fn install_for_client(
    client: HostClient,
    exe: &Path,
    explicit_config_root: Option<&Path>,
    explicit_data_dir: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    let home = user_home()?;
    let root = explicit_config_root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_host_root(client, &home));
    let mut touched = Vec::new();

    // 1. Write `/agentgenome` Skill entry
    let skill_file = root.join("skills").join("agentgenome").join("SKILL.md");
    if let Some(p) = skill_file.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(&skill_file, SKILL_MD)?;
    touched.push(skill_file);

    // 2. Host-specific MCP server & direct slash-command entries
    match client {
        HostClient::Qoder => {
            let cfg = root.join("settings.json");
            upsert_json_mcp_entry(&cfg, exe, explicit_data_dir, false)?;
            touched.push(cfg);
        }
        HostClient::Claude => {
            let claude_json = if explicit_config_root.is_some() {
                root.join(".claude.json")
            } else {
                home.join(".claude.json")
            };
            upsert_json_mcp_entry(&claude_json, exe, explicit_data_dir, true)?;
            touched.push(claude_json);

            let cmd_md = root.join("commands").join("agentgenome.md");
            if let Some(p) = cmd_md.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(&cmd_md, SKILL_MD)?;
            touched.push(cmd_md);
        }
        HostClient::Codex => {
            let cfg = root.join("config.toml");
            upsert_codex_toml(&cfg, exe, explicit_data_dir)?;
            touched.push(cfg);
        }
        HostClient::Pi => {
            let prompt_md = root.join("prompts").join("agentgenome.md");
            if let Some(p) = prompt_md.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(&prompt_md, SKILL_MD)?;
            touched.push(prompt_md);
        }
    }

    Ok(touched)
}

pub fn uninstall_for_client(client: HostClient, explicit_config_root: Option<&Path>) -> Result<()> {
    let home = user_home()?;
    let root = explicit_config_root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_host_root(client, &home));

    let skill_dir = root.join("skills").join("agentgenome");
    if skill_dir.exists() {
        let _ = fs::remove_dir_all(&skill_dir);
    }

    match client {
        HostClient::Qoder => remove_json_mcp_entry(&root.join("settings.json"))?,
        HostClient::Claude => {
            let claude_json = if explicit_config_root.is_some() {
                root.join(".claude.json")
            } else {
                home.join(".claude.json")
            };
            remove_json_mcp_entry(&claude_json)?;
            let _ = fs::remove_file(root.join("commands").join("agentgenome.md"));
        }
        HostClient::Codex => remove_codex_toml(&root.join("config.toml"))?,
        HostClient::Pi => {
            let _ = fs::remove_file(root.join("prompts").join("agentgenome.md"));
        }
    }
    Ok(())
}

pub fn run_install_cmd(
    client_arg: Option<&str>,
    explicit_config_root: Option<&Path>,
    explicit_data_dir: Option<&Path>,
) -> Result<()> {
    let exe = std::env::current_exe()
        .map_err(|e| Error::internal(format!("resolve executable path failed: {e}")))?;
    let ag_home = resolve_home(explicit_data_dir)?;
    let pkg_dir = materialize_builtin_packages(&ag_home)?;

    let targets: Vec<HostClient> = match client_arg.unwrap_or("auto") {
        "all" => vec![
            HostClient::Qoder,
            HostClient::Claude,
            HostClient::Codex,
            HostClient::Pi,
        ],
        "auto" => {
            let home = user_home()?;
            let mut detected = Vec::new();
            for c in [
                HostClient::Qoder,
                HostClient::Claude,
                HostClient::Codex,
                HostClient::Pi,
            ] {
                if default_host_root(c, &home).exists() {
                    detected.push(c);
                }
            }
            if detected.is_empty() {
                vec![HostClient::Qoder, HostClient::Claude]
            } else {
                detected
            }
        }
        specific => {
            let c = HostClient::parse(specific).ok_or_else(|| {
                Error::invalid(format!(
                    "unknown `--client {specific}` (expected qoder, claude, codex, pi, or all)"
                ))
            })?;
            vec![c]
        }
    };

    println!("installed built-in SOP package: {}", pkg_dir.display());
    if let Some(primary) = targets.first() {
        let explicit_single = matches!(client_arg, Some(v) if v != "auto" && v != "all");
        let prof = RuntimeProfile {
            backend: primary.as_str().to_owned(),
            model: None,
        };
        let saved = prof.save(&ag_home, explicit_single)?;
        println!(
            "host runtime profile: backend={}{}",
            saved.backend,
            saved
                .model
                .as_deref()
                .map(|m| format!(" model={m}"))
                .unwrap_or_default()
        );
    }
    for c in &targets {
        let paths = install_for_client(*c, &exe, explicit_config_root, explicit_data_dir)?;
        println!(
            "configured `{}` (/agentgenome) -> {}",
            c.as_str(),
            paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!("\nready! Open your AI CLI and type: /agentgenome");
    Ok(())
}

pub fn run_uninstall_cmd(
    client_arg: Option<&str>,
    explicit_config_root: Option<&Path>,
) -> Result<()> {
    let targets: Vec<HostClient> = match client_arg.unwrap_or("all") {
        "all" => vec![
            HostClient::Qoder,
            HostClient::Claude,
            HostClient::Codex,
            HostClient::Pi,
        ],
        specific => {
            let c = HostClient::parse(specific).ok_or_else(|| {
                Error::invalid(format!(
                    "unknown `--client {specific}` (expected qoder, claude, codex, pi, or all)"
                ))
            })?;
            vec![c]
        }
    };
    for c in targets {
        uninstall_for_client(c, explicit_config_root)?;
        println!("removed `/agentgenome` entry from `{}`", c.as_str());
    }
    Ok(())
}
