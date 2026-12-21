//! Single shared CRI (`AgentRuntime`) implementation over `VendorDriver` + `AgentEvent` fold.

use crate::adapter::ir::{AgentEvent, ToolMcpMount, VendorDriver};
use crate::core::protocol::cri::{
    AgentRuntime, CheckpointMeta, ContainerHandle, ContainerObservation, ContainerStartSpec,
    DeliveryReceipt, LogPage, RedactedLogEntry, RuntimeCapabilities, StopReceipt, TurnInput,
};
use crate::core::protocol::entities::AgentPhase;
use crate::core::protocol::model::Usage;
use crate::core::protocol::{Error, ErrorCode, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// Ephemeral single-turn OS process slot.
/// Authoritative session handles, delivered sequence numbers, prompts, and turn histories
/// live exclusively in `CoreApi` (`AgentStatus`); this slot tracks ONLY the active OS child process.
struct ProcessSlot {
    spec: ContainerStartSpec,
    active_seq: u64,
    turn_stdout: PathBuf,
    child: Option<Child>,
    stopped_by_user: bool,
    exit_failed: Option<String>,
}

pub struct SharedAgentRuntime<D: VendorDriver> {
    state_root: PathBuf,
    driver: D,
    slots: Mutex<BTreeMap<String, ProcessSlot>>,
}

impl<D: VendorDriver> SharedAgentRuntime<D> {
    pub fn new(state_root: impl AsRef<Path>, driver: D) -> Result<Self> {
        let dir = state_root.as_ref().join(driver.name());
        fs::create_dir_all(&dir)?;
        Ok(Self {
            state_root: dir,
            driver,
            slots: Mutex::new(BTreeMap::new()),
        })
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ProcessSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn read_events(&self, path: &Path) -> Vec<AgentEvent> {
        let Ok(raw) = fs::read_to_string(path) else {
            return Vec::new();
        };
        raw.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .flat_map(|l| {
                if let Ok(ev) = serde_json::from_str::<AgentEvent>(l) {
                    vec![ev]
                } else {
                    self.driver.parse_event_lines(l)
                }
            })
            .collect()
    }
}
fn slug(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn tool_mount(
    state_root: &Path,
    driver: &str,
    spec: &ContainerStartSpec,
    managed_services: Option<&str>,
) -> Result<Option<ToolMcpMount>> {
    let (Some(ep), Some(tok)) = (spec.tool_endpoint.as_deref(), spec.tool_token.as_deref()) else {
        return Ok(None);
    };
    let need_codex_ro_fs =
        driver == "codex" && crate::adapter::drivers::codex_needs_readonly_fs_mcp(spec);
    if spec.granted_tools.is_empty() && !need_codex_ro_fs {
        return Ok(None);
    }
    let Ok(exe) = std::env::current_exe() else {
        return Ok(None);
    };
    let server_name = "agentgenome_pod".to_owned();
    let args = vec!["agent-mcp".to_owned()];
    let mut mcp_tools = spec.granted_tools.clone();
    if need_codex_ro_fs {
        mcp_tools.push("read_worktree_file".into());
        mcp_tools.push("list_worktree_files".into());
    }
    let mut env = BTreeMap::from([
        ("AGENTGENOME_ENDPOINT".into(), ep.to_owned()),
        ("AGENTGENOME_TOKEN".into(), tok.to_owned()),
        ("AGENTGENOME_RUN_ID".into(), spec.run_id.as_str().to_owned()),
        (
            "AGENTGENOME_NODE_ID".into(),
            spec.node_id.as_str().to_owned(),
        ),
        (
            "AGENTGENOME_WORKER_ID".into(),
            spec.worker_id.as_str().to_owned(),
        ),
        (
            "AGENTGENOME_AGENT_ID".into(),
            spec.agent_id.as_str().to_owned(),
        ),
        (
            "AGENTGENOME_WORKTREE".into(),
            spec.worktree_path.as_str().to_owned(),
        ),
        (
            "AGENTGENOME_MOUNT_BRANCH".into(),
            spec.bootstrap.mount_branch.as_str().to_owned(),
        ),
        ("AGENTGENOME_GRANTED_TOOLS".into(), mcp_tools.join(",")),
    ]);
    if let Some(marker) = managed_services {
        env.insert("AG_MANAGED_SERVICES".into(), marker.to_owned());
    }
    let mcp_config_file = state_root.join(format!("{}.mcp.json", slug(&spec.agent_id)));
    let cfg_json = serde_json::json!({
        "mcpServers": {
            &server_name: {
                "type": "stdio",
                "command": exe.display().to_string(),
                "args": &args,
                "env": &env,
            }
        }
    });
    let body = serde_json::to_string_pretty(&cfg_json)
        .map_err(|e| Error::internal(format!("serialize pod mcp config: {e}")))?;
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&mcp_config_file)?;
    f.write_all(body.as_bytes())?;
    f.write_all(b"\n")?;

    Ok(Some(ToolMcpMount {
        server_name,
        executable: exe,
        args,
        env,
        mcp_config_file,
    }))
}

#[derive(Default)]
struct FoldState {
    session_ref: Option<String>,
    usage: Usage,
    summary: Option<String>,
    error: Option<String>,
    open_tools: BTreeSet<String>,
    logs: Vec<RedactedLogEntry>,
}

impl FoldState {
    fn step(&mut self, offset: u64, ev: &AgentEvent) {
        match ev {
            AgentEvent::SessionBound { session_id } => {
                self.session_ref = Some(session_id.as_str().to_owned());
                self.push(
                    offset,
                    "session_bound",
                    format!("session={session_id}"),
                    false,
                );
            }
            AgentEvent::TurnStarted { delivery_seq } => {
                self.push(
                    offset,
                    "turn_started",
                    format!("delivery_seq={delivery_seq}"),
                    false,
                );
            }
            AgentEvent::AssistantText { text } => {
                // Check the inner control message before any display truncation of the vendor JSONL.
                if text.len() > 2048 && text.trim_start().starts_with('{') {
                    #[derive(serde::Deserialize)]
                    struct Header {
                        kind: crate::core::protocol::entities::BriefKind,
                    }
                    if let Ok(h) = serde_json::from_str::<Header>(text) {
                        self.error = Some(format!("oversized {:?} control envelope", h.kind));
                    }
                }
                // Preserve complete control JSON until agentd has validated it.
                self.summary = Some(
                    if text.trim_start().starts_with('{') && text.len() <= 65536 {
                        text.clone()
                    } else {
                        text.chars().take(240).collect()
                    },
                );
                self.push(
                    offset,
                    "assistant_text",
                    format!("{} bytes", text.len()),
                    false,
                );
            }
            AgentEvent::UsageReported {
                provider_calls,
                tokens,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
            } => {
                self.usage.accumulate(&Usage {
                    provider_calls: *provider_calls,
                    tool_calls: None,
                    tokens: *tokens,
                    input_tokens: *input_tokens,
                    cached_input_tokens: *cached_input_tokens,
                    output_tokens: *output_tokens,
                    reasoning_tokens: *reasoning_tokens,
                });
            }
            AgentEvent::ToolStarted { call_id, tool_name } => {
                self.open_tools.insert(call_id.as_str().to_owned());
                self.usage.accumulate(&Usage {
                    tool_calls: Some(1),
                    ..Usage::default()
                });
                self.push(
                    offset,
                    "tool_started",
                    format!("{tool_name} ({call_id})"),
                    false,
                );
            }
            AgentEvent::ToolFinished {
                call_id,
                tool_name,
                ok,
                error,
            } => {
                self.open_tools.remove(call_id);
                let msg = match error {
                    Some(e) => format!("{tool_name}: {e}"),
                    None => format!("{tool_name}: ok={ok}"),
                };
                self.push(offset, "tool_finished", msg, !*ok);
            }
            AgentEvent::TurnCompleted { summary } => {
                if let Some(s) = summary {
                    self.summary = Some(s.as_str().to_owned());
                }
                let label = self.summary.as_deref().unwrap_or("done").to_owned();
                self.push(offset, "turn_completed", label, false);
            }
            AgentEvent::TurnFailed { message } => {
                self.error = Some(message.as_str().to_owned());
                self.push(offset, "turn_failed", message.as_str().to_owned(), true);
            }
        }
    }

    fn push(&mut self, offset: u64, kind: &str, summary: String, is_error: bool) {
        self.logs.push(RedactedLogEntry {
            offset,
            kind: kind.into(),
            summary,
            is_error,
        });
    }
}

/// Pure deterministic fold of `AgentEvent` stream into `ContainerObservation` & `RedactedLogEntry`.
pub fn fold_events(
    events: &[AgentEvent],
    process_alive: bool,
    stopped_by_user: bool,
    exit_failed: Option<&str>,
    pid: Option<u32>,
    fallback_session: Option<String>,
) -> (ContainerObservation, Vec<RedactedLogEntry>) {
    let mut st = FoldState {
        session_ref: fallback_session,
        error: exit_failed.map(str::to_owned),
        ..FoldState::default()
    };
    for (idx, ev) in events.iter().enumerate() {
        st.step(idx as u64, ev);
    }
    let phase = if process_alive {
        AgentPhase::Active
    } else if !st.open_tools.is_empty() {
        st.error = Some(format!("unclosed tool calls on exit: {:?}", st.open_tools));
        AgentPhase::Unknown
    } else if st.error.is_some() {
        AgentPhase::Failed
    } else if stopped_by_user {
        AgentPhase::Stopped
    } else if events.is_empty() {
        AgentPhase::Waiting
    } else {
        AgentPhase::Idle
    };
    let events_jsonl = if events.is_empty() {
        None
    } else {
        let mut buf = String::new();
        for ev in events {
            if let Ok(line) = serde_json::to_string(ev) {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
        Some(buf)
    };
    (
        ContainerObservation {
            phase,
            session_ref: st.session_ref,
            pid,
            usage: st.usage,
            summary: st.summary,
            produced_artifacts: Vec::new(),
            events_jsonl,
            error: st.error,
        },
        st.logs,
    )
}

impl<D: VendorDriver> AgentRuntime for SharedAgentRuntime<D> {
    fn name(&self) -> &str {
        self.driver.name()
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        self.driver.capabilities()
    }

    fn start(&self, spec: &ContainerStartSpec) -> Result<ContainerHandle> {
        let mut slots = self.lock_slots();
        let stdout_path = self
            .state_root
            .join(format!("{}.turn.stdout", slug(&spec.agent_id)));
        let entry = slots
            .entry(spec.agent_id.as_str().to_owned())
            .or_insert_with(|| ProcessSlot {
                spec: spec.clone(),
                active_seq: 0,
                turn_stdout: stdout_path,
                child: None,
                stopped_by_user: false,
                exit_failed: None,
            });
        entry.spec.clone_from(spec);
        entry.stopped_by_user = false;
        let pid = entry.child.as_ref().map(Child::id);
        Ok(ContainerHandle {
            agent_id: spec.agent_id.as_str().to_owned(),
            backend_ref: self.driver.name().to_owned(),
            worktree_path: spec.worktree_path.as_str().to_owned(),
            session_ref: None,
            pid,
        })
    }

    fn deliver(&self, handle: &ContainerHandle, input: &TurnInput) -> Result<DeliveryReceipt> {
        let mut slots = self.lock_slots();
        let slot = slots
            .get_mut(&handle.agent_id)
            .ok_or_else(|| Error::not_found(&handle.agent_id))?;
        if input.delivery_seq == slot.active_seq && slot.active_seq > 0 {
            return Ok(DeliveryReceipt {
                delivery_seq: input.delivery_seq,
                accepted: true,
                duplicate: true,
            });
        }
        if let Some(child) = &mut slot.child
            && child.try_wait()?.is_none()
        {
            return Err(Error::new(ErrorCode::Busy, "container turn still active"));
        }
        let tool_mount = tool_mount(&self.state_root, self.driver.name(), &slot.spec, None)?;
        let mut launch = self.driver.build_launch(
            &slot.spec,
            input,
            input.session_ref.as_deref(),
            tool_mount.as_ref(),
        )?;
        if self.driver.name() == "codex" {
            let codex_home = self.state_root.join("codex-home");
            materialize_sanitized_codex_home(resolve_host_codex_home().as_deref(), &codex_home)?;
            launch
                .env
                .insert("CODEX_HOME".into(), codex_home.display().to_string());
        }
        if !launch.env.contains_key("AGENTGENOME_BIN")
            && std::env::var_os("AGENTGENOME_BIN").is_none()
            && let Ok(exe) = std::env::current_exe()
            && matches!(
                exe.file_name().and_then(|n| n.to_str()),
                Some("agentgenome" | "agentgenome.exe")
            )
        {
            launch
                .env
                .insert("AGENTGENOME_BIN".into(), exe.display().to_string());
        }
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let log_file = opts.open(&slot.turn_stdout)?;
        let mut cmd = Command::new(&launch.program);
        cmd.current_dir(&slot.spec.worktree_path)
            .args(&launch.args)
            .envs(&launch.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::new(ErrorCode::BackendUnavailable, e.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(launch.stdin_payload.as_bytes());
        }
        slot.child = Some(child);
        slot.active_seq = input.delivery_seq;
        slot.exit_failed = None;
        Ok(DeliveryReceipt {
            delivery_seq: input.delivery_seq,
            accepted: true,
            duplicate: false,
        })
    }

    fn observe(&self, handle: &ContainerHandle) -> Result<ContainerObservation> {
        let mut slots = self.lock_slots();
        let slot = slots
            .get_mut(&handle.agent_id)
            .ok_or_else(|| Error::not_found(&handle.agent_id))?;
        let mut alive = false;
        let mut pid = None;
        if let Some(child) = &mut slot.child {
            match child.try_wait()? {
                None => {
                    alive = true;
                    pid = Some(child.id());
                }
                Some(status) => {
                    if !status.success() && !slot.stopped_by_user {
                        slot.exit_failed = Some(format!("process exited with {status}"));
                    }
                    slot.child = None;
                }
            }
        }
        let events = self.read_events(&slot.turn_stdout);
        let fallback = handle.session_ref.as_deref().map(str::to_owned);
        let (mut obs, _) = fold_events(
            &events,
            alive,
            slot.stopped_by_user,
            slot.exit_failed.as_deref(),
            pid,
            fallback,
        );
        if !alive && slot.active_seq > 0 && obs.phase == AgentPhase::Waiting {
            obs.phase = AgentPhase::Idle;
        }
        Ok(obs)
    }

    fn stop(&self, handle: &ContainerHandle, request_id: &str) -> Result<StopReceipt> {
        let mut slots = self.lock_slots();
        let slot = slots
            .get_mut(&handle.agent_id)
            .ok_or_else(|| Error::not_found(&handle.agent_id))?;
        slot.stopped_by_user = true;
        let mcp_file = self
            .state_root
            .join(format!("{}.mcp.json", slug(&handle.agent_id)));
        let _ = fs::remove_file(&mcp_file);
        let Some(mut child) = slot.child.take() else {
            let _ = fs::remove_file(&slot.turn_stdout);
            return Ok(StopReceipt {
                request_id: request_id.to_owned(),
                accepted: true,
                already_stopped: true,
            });
        };
        #[cfg(unix)]
        unsafe {
            let pgid = -(child.id() as i32);
            let _ = libc::kill(pgid, libc::SIGTERM);
            let _ = libc::kill(pgid, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&slot.turn_stdout);
        Ok(StopReceipt {
            request_id: request_id.to_owned(),
            accepted: true,
            already_stopped: false,
        })
    }

    fn checkpoint(&self, handle: &ContainerHandle) -> Result<CheckpointMeta> {
        if !self.driver.capabilities().checkpoint {
            return Err(Error::new(
                ErrorCode::CapabilityUnsupported,
                format!(
                    "runtime `{}` does not support checkpoint",
                    self.driver.name()
                ),
            ));
        }
        let slots = self.lock_slots();
        let slot = slots
            .get(&handle.agent_id)
            .ok_or_else(|| Error::not_found(&handle.agent_id))?;
        let raw = fs::read(&slot.turn_stdout).unwrap_or_default();
        let digest = format!("sha256:{:x}", Sha256::digest(&raw));
        let cp_path = slot.turn_stdout.with_extension("checkpoint.jsonl");
        fs::write(&cp_path, &raw)?;
        Ok(CheckpointMeta {
            digest,
            session_ref: handle.session_ref.as_deref().unwrap_or_default().to_owned(),
            path: cp_path.to_string_lossy().to_string(),
        })
    }

    fn restore(
        &self,
        spec: &ContainerStartSpec,
        checkpoint: &CheckpointMeta,
    ) -> Result<ContainerHandle> {
        if !self.driver.capabilities().checkpoint {
            return Err(Error::new(
                ErrorCode::CapabilityUnsupported,
                format!("runtime `{}` does not support restore", self.driver.name()),
            ));
        }
        let mut handle = self.start(spec)?;
        let mut slots = self.lock_slots();
        if let Some(slot) = slots.get_mut(&spec.agent_id) {
            let bytes = fs::read(&checkpoint.path)?;
            fs::write(&slot.turn_stdout, bytes)?;
        }
        if !checkpoint.session_ref.is_empty() {
            handle.session_ref = Some(checkpoint.session_ref.as_str().to_owned());
        }
        Ok(handle)
    }

    fn read_log(&self, agent_id: &str, offset: u64, limit: usize) -> Result<LogPage> {
        let slots = self.lock_slots();
        let slot = slots
            .get(agent_id)
            .ok_or_else(|| Error::not_found(agent_id))?;
        let events = self.read_events(&slot.turn_stdout);
        let (_, mut all_logs) = fold_events(&events, false, slot.stopped_by_user, None, None, None);
        let total = all_logs.len();
        let start = (offset as usize).min(total);
        let end = start.saturating_add(limit.max(1)).min(total);
        let entries = all_logs.drain(start..end).collect();
        Ok(LogPage {
            entries,
            offset: start as u64,
            next_offset: end as u64,
            has_more: end < total,
        })
    }
}

pub(crate) fn resolve_host_codex_home() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("CODEX_HOME") {
        let p = PathBuf::from(explicit.trim());
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))
}

/// Builds an isolated `CODEX_HOME` directory that preserves host authentication & custom
/// `model_provider` endpoints while stripping host `AGENTS.md`, `skills/`, `plugins/`, `rules/`,
/// `[mcp_servers*]`, `[plugins*]`, `[hooks*]`, `[marketplaces*]`, and default `model_reasoning_effort`.
pub fn materialize_sanitized_codex_home(src_home: Option<&Path>, dst_home: &Path) -> Result<()> {
    fs::create_dir_all(dst_home)?;
    for banned in ["AGENTS.md", "skills", "plugins", "rules"] {
        let p = dst_home.join(banned);
        let _ = if p.is_dir() {
            fs::remove_dir_all(&p)
        } else {
            fs::remove_file(&p)
        };
    }
    if let Some(src) = src_home.filter(|p| p.is_dir()) {
        for fname in [
            "auth.json",
            "models_cache.json",
            "version.json",
            "installation_id",
        ] {
            let sp = src.join(fname);
            let dp = dst_home.join(fname);
            if sp.is_file() && fs::symlink_metadata(&dp).is_err() {
                #[cfg(unix)]
                {
                    if std::os::unix::fs::symlink(&sp, &dp).is_err() {
                        let _ = fs::copy(&sp, &dp);
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = fs::copy(&sp, &dp);
                }
            }
        }
        let sanitized = fs::read_to_string(src.join("config.toml"))
            .map(|raw| sanitize_codex_config_toml(&raw))
            .unwrap_or_default();
        write_private_config_atomic(
            &dst_home.join("config.toml"),
            dst_home,
            sanitized.as_bytes(),
        )?;
    } else {
        write_private_config_atomic(&dst_home.join("config.toml"), dst_home, b"")?;
    }
    Ok(())
}

fn strip_unquoted_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return line[..idx].trim(),
                _ => {}
            }
        }
    }
    line.trim()
}

pub fn sanitize_codex_config_toml(raw: &str) -> String {
    const ALLOWED_TOP_KEYS: &[&str] = &[
        "model_provider",
        "oss_provider",
        "chatgpt_base_url",
        "openai_base_url",
        "forced_login_method",
        "cli_auth_credentials_store",
        "ca_certificate",
    ];
    let mut out = String::new();
    let mut in_table = false;
    let mut keep_table = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        let code = strip_unquoted_toml_comment(trimmed);
        if code.is_empty() {
            if in_table && keep_table {
                out.push_str(line);
                out.push('\n');
            }
            continue;
        }
        if code.starts_with("[[") && code.ends_with("]]") {
            in_table = true;
            keep_table = false;
            continue;
        }
        if code.starts_with('[') && code.ends_with(']') {
            in_table = true;
            let header = code[1..code.len() - 1].trim();
            keep_table = header == "model_providers"
                || header.starts_with("model_providers.")
                || header == "shell_environment_policy"
                || header.starts_with("shell_environment_policy.");
            if keep_table {
                if !out.is_empty() && !out.ends_with("\n\n") {
                    out.push('\n');
                }
                out.push_str(code);
                out.push('\n');
            }
            continue;
        }
        if !in_table {
            if let Some((k, _)) = code.split_once('=') {
                let key = k.trim().trim_matches('"').trim_matches('\'');
                if ALLOWED_TOP_KEYS.contains(&key)
                    && !code.contains("\"\"\"")
                    && !code.contains("'''")
                {
                    out.push_str(code);
                    out.push('\n');
                }
            }
        } else if keep_table {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn write_private_config_atomic(path: &Path, parent_dir: &Path, bytes: &[u8]) -> Result<()> {
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(parent_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.persist(path).map_err(|e| Error::from(e.error))?;
    Ok(())
}

use crate::core::protocol::{cri::*, model::new_id, primitives::MailEnvelope};
pub struct Services;
impl RuntimeServices for Services {
    fn render(
        &self,
        spec: &ContainerStartSpec,
        backend: &str,
        messages: &[MailEnvelope],
        changes: &[String],
    ) -> String {
        render_turn_prompt(spec, backend, messages, changes)
    }
    fn one_shot(
        &self,
        runtime: Option<&dyn AgentdRuntime>,
        task: ScriptTask<'_>,
    ) -> Result<Option<String>> {
        let shared = task.workspace;
        let pod_dir = shared
            .parent()
            .ok_or_else(|| Error::invalid("missing namespace"))?;
        let vpath = task.path;
        let bytes = if let Some(bytes) = task.source {
            bytes
        } else {
            let root = shared.join(".genome");
            let in_pod = root.join(vpath);
            if !in_pod.is_file() || !in_pod.canonicalize()?.starts_with(&root.canonicalize()?) {
                return Ok(Some(format!("declared verifier {vpath} not found")));
            }
            std::fs::read(&in_pod)?
        };
        let mut file = tempfile::NamedTempFile::new_in(pod_dir)?;
        file.write_all(&bytes)?;
        let temp_path = file.into_temp_path();
        let cmd = resolve_verifier_command(&temp_path, vpath, shared, &bytes)?;
        let result = if let Some(rt) = runtime {
            crate::adapter::agentd::one_shot(rt, task.id, task.parent, cmd, shared, task.timeout)
        } else {
            run_verifier_with_timeout(&cmd, shared, pod_dir, vpath, task.timeout)
        };
        drop(temp_path);
        result.map(|opt| opt.map(|s| clip_verifier_feedback(&s, 4000)))
    }
}
fn render_turn_prompt(
    spec: &ContainerStartSpec,
    backend_ref: &str,
    messages: &[MailEnvelope],
    worktree_changes: &[String],
) -> String {
    let b = &spec.bootstrap;
    let mut buf = format!(
        "# Pod Goal\n{}\n\n# Sandbox & IO Contract\nbranch={} peers={:?}\nwrite_paths={:?}\nio.inputs={:?}\nio.outputs={:?}\nis_merger={} stage_required_outputs_across_pods={:?}\ngranted_primitives={:?}\n",
        b.worker_goal,
        b.mount_branch,
        b.pod_peers,
        b.write_paths,
        b.io_inputs,
        b.io_outputs,
        b.is_merger,
        b.node_required_outputs,
        spec.granted_tools,
    );
    if !worktree_changes.is_empty() {
        buf.push_str("\n# Current Worktree Changes\n");
        for item in worktree_changes {
            buf.push_str("- ");
            buf.push_str(item);
            buf.push('\n');
        }
    }
    if backend_ref == "pi"
        && !spec.granted_tools.is_empty()
        && spec.tool_endpoint.is_some()
        && let Ok(exe) = std::env::current_exe()
    {
        buf.push_str(&format!(
            "\n# Pod Primitives CLI Bridge\nInvoke granted Pod primitives via: `{}` agent-tool <tool_name> '<json_args>'\n",
            exe.display()
        ));
    }
    buf.push_str(&format!(
        "\n# Agent Instructions\n{}\n\n# Incoming Mail\n",
        spec.instructions
    ));
    for msg in messages {
        buf.push_str(&format!(
            "- [seq={}] from @{}: {}\n",
            msg.seq, msg.from, msg.summary
        ));
    }
    buf
}

fn clip_verifier_feedback(raw: &str, max_chars: usize) -> String {
    let total = raw.chars().count();
    if total <= max_chars || max_chars < 64 {
        return raw.to_owned();
    }
    let head_len = max_chars * 2 / 3;
    let tail_len = max_chars.saturating_sub(head_len + 32);
    let head: String = raw.chars().take(head_len).collect();
    let tail: String = raw.chars().skip(total.saturating_sub(tail_len)).collect();
    format!(
        "{head}\n...[truncated {} chars]...\n{tail}",
        total.saturating_sub(head_len + tail_len)
    )
}

fn resolve_verifier_command(
    path: &Path,
    declared_path: &str,
    shared: &Path,
    bytes: &[u8],
) -> Result<Vec<String>> {
    let head = &bytes[..bytes.len().min(4)];
    let has_native_or_shebang = head.starts_with(b"#!")
        || head.starts_with(b"\x7fELF")
        || matches!(
            head,
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
        );

    if has_native_or_shebang {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o500))?;
        }
        return Ok(vec![
            path.display().to_string(),
            shared.display().to_string(),
        ]);
    }

    let ext = Path::new(declared_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let prog = match ext {
        "sh" => Some("sh"),
        "py" => Some("python3"),
        _ => None,
    };
    let mut cmd = Vec::with_capacity(3);
    if let Some(p) = prog {
        cmd.push(p.to_owned());
    }
    cmd.push(path.display().to_string());
    cmd.push(shared.display().to_string());
    Ok(cmd)
}

fn run_verifier_with_timeout(
    command: &[String],
    shared: &Path,
    pod_dir: &Path,
    vpath: &str,
    timeout_secs: u64,
) -> Result<Option<String>> {
    use std::fs::{self, File};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let Some((prog, rest)) = command.split_first() else {
        return Err(Error::invalid("empty verifier command"));
    };
    let nonce = new_id("vfy");
    let out_path = pod_dir.join(format!(".{nonce}.stdout"));
    let err_path = pod_dir.join(format!(".{nonce}.stderr"));
    let out_file = File::create(&out_path)?;
    let err_file = match File::create(&err_path) {
        Ok(f) => f,
        Err(e) => {
            let _ = fs::remove_file(&out_path);
            return Err(Error::from(e));
        }
    };

    let mut cmd = Command::new(prog);
    cmd.args(rest)
        .current_dir(shared)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    if std::env::var_os("AGENTGENOME_BIN").is_none()
        && let Ok(exe) = std::env::current_exe()
        && matches!(
            exe.file_name().and_then(|n| n.to_str()),
            Some("agentgenome" | "agentgenome.exe")
        )
    {
        cmd.env("AGENTGENOME_BIN", exe);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            return Ok(Some(format!("failed to spawn verifier `{vpath}`: {e}")));
        }
    };

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    #[cfg(unix)]
                    // SAFETY: the unreaped child owns the process group created above.
                    unsafe {
                        let pgid = -(child.id() as i32);
                        let _ = libc::kill(pgid, libc::SIGTERM);
                        let _ = libc::kill(pgid, libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&out_path);
                let _ = fs::remove_file(&err_path);
                return Err(Error::from(e));
            }
        }
    };

    let stdout_raw = fs::read_to_string(&out_path).unwrap_or_default();
    let stderr_raw = fs::read_to_string(&err_path).unwrap_or_default();
    let _ = fs::remove_file(&out_path);
    let _ = fs::remove_file(&err_path);

    let Some(exit_status) = status else {
        return Ok(Some(format!(
            "verifier `{vpath}` timed out after {}s",
            timeout_secs.max(1)
        )));
    };
    if exit_status.success() {
        Ok(None)
    } else {
        let err = stderr_raw.trim().to_owned();
        let fallback = stdout_raw.trim().to_owned();
        Ok(Some(if err.is_empty() { fallback } else { err }))
    }
}
