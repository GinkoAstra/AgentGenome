//! Multi-host `/agentgenome` installer (`qoder`, `claude`, `codex`, `pi`) and embedded
//! `create-sop` v0.8.0 package materializer so standalone release binaries work anywhere.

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
   - Save the requirement or an existing blueprint with the target step number to `.agentgenome-tmp/raw_requirement.md`. Save the materials as `.agentgenome-tmp/existing_materials.json`. Use `{\"deterministic_scripts\":[]}` for no scripts. For reusable scripts include relative names and their approved UTF-8 sources keyed by name in `embedded_script_contents`. Keep private data out of the package.
   - Draft `create-sop` via `ag_draft_package`. Show the preview before applying with `ag_apply_run` and both inputs.
   - At the `build_package` approval gate, present `decision_brief`, including numbered steps, dependencies, default choices, a success and failure example, and any external writes. Explain which steps use native scripts, model judgment, approval or deferred work. Refine specific steps in a new draft or use `ag_approve_gate` after explicit approval.
   - Report the `package_archive` and its checks. Synthetic samples validate each verifier. Explain which workflow actions have actually run. With installation authorized, call `ag_install_package` with `from_run_id`, then `ag_draft_package` for the installed package and share its `view_url`.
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
        "agents/clarifier.md",
        include_str!("../../../examples/create-sop/agents/clarifier.md"),
    ),
    (
        "agents/package-author.md",
        include_str!("../../../examples/create-sop/agents/package-author.md"),
    ),
    (
        "mounts/reference/minimal-recipe.md",
        include_str!("../../../examples/create-sop/mounts/reference/minimal-recipe.md"),
    ),
    (
        "mounts/scripts/smoke_package.py",
        include_str!("../../../examples/create-sop/mounts/scripts/smoke_package.py"),
    ),
    (
        "spec/verify_brief.py",
        include_str!("../../../examples/create-sop/spec/verify_brief.py"),
    ),
    (
        "spec/verify_package.py",
        include_str!("../../../examples/create-sop/spec/verify_package.py"),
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
    let expected: std::collections::BTreeSet<&Path> = EMBEDDED_CREATE_SOP
        .iter()
        .map(|(rel, _)| Path::new(rel))
        .collect();
    if let Ok(meta) = fs::symlink_metadata(&pkg_root) {
        if meta.file_type().is_dir() {
            prune_stale_builtin_files(&pkg_root, &pkg_root, &expected)?;
        } else {
            fs::remove_file(&pkg_root)?;
        }
    }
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

fn prune_stale_builtin_files(
    root: &Path,
    dir: &Path,
    expected: &std::collections::BTreeSet<&Path>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            prune_stale_builtin_files(root, &path, expected)?;
            if fs::read_dir(&path)?.next().is_none() {
                let _ = fs::remove_dir(&path);
            }
        } else {
            let keep = ft.is_file()
                && path
                    .strip_prefix(root)
                    .ok()
                    .is_some_and(|rel| expected.contains(rel));
            if !keep {
                fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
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

fn config_snapshot(path: &Path) -> Result<(fs::File, String)> {
    let dir = fs::File::open(
        path.parent()
            .ok_or_else(|| Error::invalid("missing config directory"))?,
    )?;
    dir.lock()?;
    let raw = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::read_to_string(path)?,
        Ok(_) => return Err(Error::invalid("config must be a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    Ok((dir, raw))
}

fn replace_config(path: &Path, original: &str, body: String) -> Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| Error::invalid("missing config directory"))?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() {
            return Err(Error::invalid("config must be a regular file"));
        }
        if fs::read(path)? == body.as_bytes() {
            return Ok(());
        }
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(body.as_bytes())?;
    temp.as_file().sync_all()?;
    match fs::read_to_string(path) {
        Ok(current) if current == original => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && original.is_empty() => {}
        _ => return Err(Error::invalid("configuration changed concurrently")),
    }
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Keep this branch independent of package extraction, Skills and RuntimeProfile.
pub(super) fn mcp_only(
    client: Option<&str>,
    root: Option<&Path>,
    data: Option<&Path>,
    remove: bool,
) -> Result<()> {
    let home = user_home()?;
    let exe = std::env::current_exe()?;
    let base = |client| {
        root.map(Path::to_owned)
            .unwrap_or_else(|| default_host_root(client, &home))
    };
    let gemini = root
        .map(Path::to_owned)
        .unwrap_or_else(|| home.join(".gemini"));
    let path = match client {
        Some("agy") => gemini.join("config/mcp_config.json"),
        Some("gemini") => gemini.join("settings.json"),
        Some("qoder") => base(HostClient::Qoder).join("settings.json"),
        Some("claude") => root.unwrap_or(&home).join(".claude.json"),
        Some("codex") => {
            let path = base(HostClient::Codex).join("config.toml");
            return if remove {
                remove_codex_toml(&path)
            } else {
                upsert_codex_toml(&path, &exe, data)
            };
        }
        Some("pi") => {
            return Err(Error::invalid(
                "pi --mcp-only unsupported: no native MCP config",
            ));
        }
        _ => {
            return Err(Error::invalid(
                "--mcp-only requires exactly one --client agy|gemini|codex|qoder|claude",
            ));
        }
    };
    if remove {
        remove_json_mcp_entry(&path)
    } else {
        upsert_json_mcp_entry(&path, &exe, data, client == Some("claude"))
    }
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
    let (_guard, raw) = config_snapshot(json_path)?;
    let mut root_obj: Map<String, Value> = if raw.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str(&raw)
            .map_err(|e| Error::invalid(format!("invalid JSON object: {e}")))?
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
    replace_config(json_path, &raw, body + "\n")?;
    Ok(())
}

fn remove_json_mcp_entry(json_path: &Path) -> Result<()> {
    if !json_path.exists() {
        return Ok(());
    }
    let (_guard, raw) = config_snapshot(json_path)?;
    let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    if let Some(servers) = val.get_mut("mcpServers").and_then(Value::as_object_mut) {
        if servers.remove("agentgenome").is_none() {
            return Ok(());
        }
        let body = serde_json::to_string_pretty(&val)
            .map_err(|e| Error::internal(format!("serialize JSON: {e}")))?;
        replace_config(json_path, &raw, body + "\n")?;
    }
    Ok(())
}

fn strip_toml_managed_block(src: &str) -> Result<String> {
    let mut out = String::new();
    let mut skipping = false;
    for line in src.lines() {
        if line.trim() == TOML_BEGIN {
            if skipping {
                return Err(Error::invalid("nested MCP markers"));
            }
            skipping = true;
            continue;
        }
        if line.trim() == TOML_END {
            if !skipping {
                return Err(Error::invalid("unmatched MCP marker"));
            }
            skipping = false;
            continue;
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if skipping {
        return Err(Error::invalid("incomplete MCP block"));
    }
    Ok(out)
}

fn upsert_codex_toml(toml_path: &Path, exe: &Path, explicit_data_dir: Option<&Path>) -> Result<()> {
    if let Some(parent) = toml_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let (_guard, existing) = config_snapshot(toml_path)?;
    let mut base = strip_toml_managed_block(&existing)?;
    let mut section = String::new();
    for line in base.lines() {
        let clean = line
            .split('#')
            .next()
            .unwrap_or_default()
            .replace([' ', '"', '\'', '\t'], "");
        if clean.starts_with('[') {
            section = clean.trim_matches(['[', ']']).to_owned();
        }
        let key = clean.split('=').next().unwrap_or_default();
        // TOML basic strings allow unicode escapes in keys. Do not append a
        // table if the current key cannot be classified without decoding it.
        if key.contains('\\')
            || section.contains('\\')
            || section == "mcp_servers.agentgenome"
            || section.starts_with("mcp_servers.agentgenome.")
            || key == "mcp_servers.agentgenome"
            || key.starts_with("mcp_servers.agentgenome.")
            || key == "mcp_servers"
            || (section == "mcp_servers"
                && (key == "agentgenome" || key.starts_with("agentgenome.")))
        {
            return Err(Error::invalid(
                "unmanaged MCP definition conflicts with agentgenome",
            ));
        }
    }
    if !base.is_empty() && !base.ends_with("\n\n") {
        base.push('\n');
    }
    let cmd_escaped = serde_json::to_string(&exe.display().to_string()).unwrap_or_default();
    let args_escaped = serde_json::to_string(&mcp_args(explicit_data_dir)).unwrap_or_default();
    let block = format!(
        "{TOML_BEGIN}\n[mcp_servers.agentgenome]\ncommand = {cmd_escaped}\nargs = {args_escaped}\n{TOML_END}\n"
    );
    base.push_str(&block);
    replace_config(toml_path, &existing, base)?;
    Ok(())
}

fn remove_codex_toml(toml_path: &Path) -> Result<()> {
    if !toml_path.exists() {
        return Ok(());
    }
    let (_guard, existing) = config_snapshot(toml_path)?;
    if !existing.contains(TOML_BEGIN) {
        return Ok(());
    }
    let cleaned = strip_toml_managed_block(&existing)?;
    replace_config(toml_path, &existing, cleaned)?;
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
            reasoning_effort: None,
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
