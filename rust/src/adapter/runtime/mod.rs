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

    fn prepare_tool_mount(&self, spec: &ContainerStartSpec) -> Result<Option<ToolMcpMount>> {
        let (Some(ep), Some(tok)) = (spec.tool_endpoint.as_deref(), spec.tool_token.as_deref())
        else {
            return Ok(None);
        };
        if spec.granted_tools.is_empty() {
            return Ok(None);
        }
        let Ok(exe) = std::env::current_exe() else {
            return Ok(None);
        };
        let server_name = "agentgenome_pod".to_owned();
        let args = vec!["agent-mcp".to_owned()];
        let env = BTreeMap::from([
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
            (
                "AGENTGENOME_GRANTED_TOOLS".into(),
                spec.granted_tools.join(","),
            ),
        ]);
        let mcp_config_file = self
            .state_root
            .join(format!("{}.mcp.json", Self::slug(&spec.agent_id)));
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
                self.summary = Some(text.chars().take(240).collect());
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
            } => {
                self.usage.accumulate(&Usage {
                    provider_calls: *provider_calls,
                    tool_calls: None,
                    tokens: *tokens,
                });
            }
            AgentEvent::ToolStarted { call_id, tool_name } => {
                self.open_tools.insert(call_id.as_str().to_owned());
                self.usage.accumulate(&Usage {
                    provider_calls: None,
                    tool_calls: Some(1),
                    tokens: None,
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
            .join(format!("{}.turn.stdout", Self::slug(&spec.agent_id)));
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
        let tool_mount = self.prepare_tool_mount(&slot.spec)?;
        let launch = self.driver.build_launch(
            &slot.spec,
            input,
            input.session_ref.as_deref(),
            tool_mount.as_ref(),
        )?;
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
            .join(format!("{}.mcp.json", Self::slug(&handle.agent_id)));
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
