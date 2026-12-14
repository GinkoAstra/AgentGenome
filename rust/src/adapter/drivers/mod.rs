//! Thin vendor drivers (`PiDriver`, `CliDriver` for Codex/Qoder/Claude, `ProgramDriver`):
//! - Downward: translates canonical `ContainerStartSpec` + `ToolMcpMount` IR into vendor CLI flags.
//! - Upward: translates vendor `stream-json` / JSONL lines into unified `adapter::ir::AgentEvent`.

use crate::adapter::ir::{AgentEvent, DriverLaunch, ToolMcpMount, VendorDriver};
use crate::core::protocol::Result;
use crate::core::protocol::cri::{ContainerStartSpec, RuntimeCapabilities, TurnInput};
use crate::core::protocol::entities::SessionMode;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn common_env(spec: &ContainerStartSpec) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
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
    if let Some(ep) = spec.tool_endpoint.as_deref() {
        env.insert("AGENTGENOME_ENDPOINT".into(), ep.to_owned());
    }
    if let Some(tok) = spec.tool_token.as_deref() {
        env.insert("AGENTGENOME_TOKEN".into(), tok.to_owned());
    }
    env
}

// ── 1. Pi Driver ────────────────────────────────────────────────────────────

pub struct PiDriver {
    pub executable: PathBuf,
    pub model: Option<String>,
}

impl VendorDriver for PiDriver {
    fn name(&self) -> &str {
        "pi"
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            resumable_session: true,
            checkpoint: true,
            exact_provider_usage: false,
            native_tools: vec!["read".into(), "write".into(), "edit".into(), "bash".into()],
        }
    }

    fn build_launch(
        &self,
        spec: &ContainerStartSpec,
        input: &TurnInput,
        session_ref: Option<&str>,
        _tool_mount: Option<&ToolMcpMount>,
    ) -> Result<DriverLaunch> {
        let mut args = vec![
            "--print".into(),
            "--mode".into(),
            "json".into(),
            "--no-extensions".into(),
            "--no-context-files".into(),
        ];
        if spec.host_tools.is_empty() {
            args.push("--no-builtin-tools".into());
        } else {
            let lowered: Vec<String> = spec
                .host_tools
                .iter()
                .map(|t| t.to_ascii_lowercase())
                .collect();
            args.push("--tools".into());
            args.push(lowered.join(","));
        }
        if let Some(m) = spec.model.as_deref().or(self.model.as_deref()) {
            args.push("--model".into());
            args.push(m.to_owned());
        }
        if let Some(sess) = session_ref {
            args.push("--session".into());
            args.push(sess.to_owned());
        }
        Ok(DriverLaunch {
            program: PathBuf::from(&self.executable),
            args,
            env: common_env(spec),
            stdin_payload: input.rendered_prompt.clone(),
        })
    }

    fn parse_event_line(&self, line: &str) -> Option<AgentEvent> {
        let v: Value = serde_json::from_str(line).ok()?;
        let kind = v.get("type")?.as_str()?;
        match kind {
            "session" => Some(AgentEvent::SessionBound {
                session_id: v.get("id")?.as_str()?.to_owned(),
            }),
            "tool_execution_start" => Some(AgentEvent::ToolStarted {
                call_id: v
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("call")
                    .into(),
                tool_name: v
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .into(),
            }),
            "tool_execution_end" => Some(AgentEvent::ToolFinished {
                call_id: v
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("call")
                    .into(),
                tool_name: v
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .into(),
                ok: !v.get("isError").and_then(Value::as_bool).unwrap_or(false),
                error: None,
            }),
            "message_end" => parse_pi_assistant(&v),
            "usage" => {
                let (input_tokens, cached_input_tokens) = normalize_input_and_cached_tokens(&v);
                Some(AgentEvent::UsageReported {
                    provider_calls: v.get("provider_calls").and_then(Value::as_u64),
                    tokens: v.get("tokens").and_then(Value::as_u64),
                    input_tokens,
                    cached_input_tokens,
                    output_tokens: v.get("output_tokens").and_then(Value::as_u64),
                    reasoning_tokens: v
                        .get("reasoning_output_tokens")
                        .or_else(|| v.get("reasoning_tokens"))
                        .and_then(Value::as_u64),
                })
            }
            _ => None,
        }
    }
}

fn parse_pi_assistant(v: &Value) -> Option<AgentEvent> {
    let msg = v.get("message")?;
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let text = msg
        .get("content")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|p| p.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some(AgentEvent::AssistantText { text })
}

// ── 2. CLI Driver (Codex / Qoder / Claude) ──────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliVendor {
    Codex,
    Qoder,
    Claude,
}

impl CliVendor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Qoder => "qoder",
            Self::Claude => "claude",
        }
    }
}

pub struct CliDriver {
    pub vendor: CliVendor,
    pub executable: PathBuf,
    pub model: Option<String>,
}

impl VendorDriver for CliDriver {
    fn name(&self) -> &str {
        self.vendor.as_str()
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            resumable_session: true,
            checkpoint: false,
            exact_provider_usage: false,
            native_tools: vec![
                "read_file".into(),
                "write_file".into(),
                "run_command".into(),
            ],
        }
    }

    fn build_launch(
        &self,
        spec: &ContainerStartSpec,
        input: &TurnInput,
        session_ref: Option<&str>,
        tool_mount: Option<&ToolMcpMount>,
    ) -> Result<DriverLaunch> {
        let model = spec.model.as_deref().or(self.model.as_deref());
        let disable_codex_shell = self.vendor == CliVendor::Codex && codex_disables_shell(spec);
        let ephemeral =
            self.vendor == CliVendor::Codex && spec.session_mode == SessionMode::Stateless;
        let args = build_cli_args(
            self.vendor,
            session_ref,
            model,
            spec.reasoning_effort.as_deref(),
            &spec.host_tools,
            spec.allow_shell,
            disable_codex_shell,
            ephemeral,
            tool_mount,
        );
        Ok(DriverLaunch {
            program: PathBuf::from(&self.executable),
            args,
            env: common_env(spec),
            stdin_payload: input.rendered_prompt.clone(),
        })
    }

    fn parse_event_line(&self, line: &str) -> Option<AgentEvent> {
        self.parse_event_lines(line).into_iter().next()
    }

    fn parse_event_lines(&self, line: &str) -> Vec<AgentEvent> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let Some(kind) = v.get("type").and_then(Value::as_str) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        match kind {
            "thread.started" => {
                if let Some(tid) = v.get("thread_id").and_then(Value::as_str) {
                    out.push(AgentEvent::SessionBound {
                        session_id: tid.to_owned(),
                    });
                }
            }
            "system" | "init" => {
                if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                    out.push(AgentEvent::SessionBound {
                        session_id: sid.to_owned(),
                    });
                }
            }
            "assistant" => {
                if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                    out.push(AgentEvent::SessionBound {
                        session_id: sid.to_owned(),
                    });
                }
                if self.vendor == CliVendor::Qoder
                    && v.pointer("/message/stop_reason")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    && let Some(u) = v.pointer("/message/usage")
                    && let Some(usage_ev) = extract_usage_from_value(u)
                {
                    out.push(usage_ev);
                }
                if let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) {
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str) {
                            Some("tool_use") => {
                                let id = b.get("id").and_then(Value::as_str).unwrap_or("call");
                                let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                                out.push(AgentEvent::ToolStarted {
                                    call_id: id.to_owned(),
                                    tool_name: name.to_owned(),
                                });
                            }
                            Some("text") => {
                                if let Some(txt) = b.get("text").and_then(Value::as_str) {
                                    out.push(AgentEvent::AssistantText {
                                        text: txt.to_owned(),
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "user" => {
                if let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                            let id = b
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("call");
                            let is_err =
                                b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                            out.push(AgentEvent::ToolFinished {
                                call_id: id.to_owned(),
                                tool_name: "tool".into(),
                                ok: !is_err,
                                error: None,
                            });
                        }
                    }
                }
            }
            "item.started" => {
                if let Some(item) = v.get("item") {
                    let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(itype, "mcp_tool_call" | "command_execution") {
                        let id = item.get("id").and_then(Value::as_str).unwrap_or("call");
                        let name = item
                            .get("tool")
                            .or_else(|| item.get("command"))
                            .and_then(Value::as_str)
                            .unwrap_or(itype);
                        out.push(AgentEvent::ToolStarted {
                            call_id: id.to_owned(),
                            tool_name: name.to_owned(),
                        });
                    }
                }
            }
            "item.completed" => {
                if let Some(item) = v.get("item") {
                    let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                    match itype {
                        "mcp_tool_call" | "command_execution" => {
                            let id = item.get("id").and_then(Value::as_str).unwrap_or("call");
                            let ok = item.get("status").and_then(Value::as_str) != Some("failed");
                            out.push(AgentEvent::ToolFinished {
                                call_id: id.to_owned(),
                                tool_name: itype.to_owned(),
                                ok,
                                error: None,
                            });
                        }
                        "agent_message" => {
                            if let Some(txt) = item.get("text").and_then(Value::as_str) {
                                out.push(AgentEvent::AssistantText {
                                    text: txt.to_owned(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "result" | "turn.completed" => {
                if let Some(usage_ev) = extract_usage_event(&v) {
                    out.push(usage_ev);
                }
                let is_err = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                if is_err {
                    let msg = v
                        .get("result")
                        .or_else(|| v.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("cli turn returned error")
                        .to_owned();
                    out.push(AgentEvent::TurnFailed { message: msg });
                } else {
                    out.push(AgentEvent::TurnCompleted {
                        summary: v.get("result").and_then(Value::as_str).map(str::to_owned),
                    });
                }
            }
            "error" | "turn.failed" => {
                let message = v
                    .get("message")
                    .or_else(|| v.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("cli turn failed")
                    .to_owned();
                out.push(AgentEvent::TurnFailed { message });
            }
            _ => {}
        }
        out
    }
}

fn normalize_input_and_cached_tokens(u: &Value) -> (Option<u64>, Option<u64>) {
    let raw_inp = u.get("input_tokens").and_then(Value::as_u64);
    let codex_cached = u.get("cached_input_tokens").and_then(Value::as_u64);
    let claude_cache_read = u.get("cache_read_input_tokens").and_then(Value::as_u64);
    let claude_cache_create = u
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if codex_cached.is_some() {
        (raw_inp, codex_cached)
    } else if let Some(cr) = claude_cache_read {
        (
            Some(
                raw_inp
                    .unwrap_or(0)
                    .saturating_add(cr)
                    .saturating_add(claude_cache_create),
            ),
            Some(cr),
        )
    } else {
        (raw_inp, None)
    }
}

fn extract_usage_event(v: &Value) -> Option<AgentEvent> {
    extract_usage_from_value(v.get("usage")?)
}

fn extract_usage_from_value(u: &Value) -> Option<AgentEvent> {
    let (input_tokens, cached_input_tokens) = normalize_input_and_cached_tokens(u);
    let output_tokens = u.get("output_tokens").and_then(Value::as_u64);
    let reasoning_tokens = u
        .get("reasoning_output_tokens")
        .or_else(|| u.get("reasoning_tokens"))
        .and_then(Value::as_u64);
    let tokens = if let Some(total) = u.get("total_tokens").and_then(Value::as_u64) {
        total
    } else {
        let inp = input_tokens.unwrap_or(0);
        let out = output_tokens.unwrap_or(0);
        if inp > 0 || out > 0 {
            inp.saturating_add(out)
        } else {
            return None;
        }
    };
    Some(AgentEvent::UsageReported {
        provider_calls: Some(1),
        tokens: Some(tokens),
        input_tokens,
        cached_input_tokens,
        output_tokens,
        reasoning_tokens,
    })
}

/// Returns true when a Codex container has no write or shell execution capability.
pub fn codex_disables_shell(spec: &ContainerStartSpec) -> bool {
    if spec.bootstrap.write_paths.is_empty() {
        return true;
    }
    if spec.host_tools.is_empty() {
        return !spec.allow_shell;
    }
    let has_write_tool = spec.host_tools.iter().any(|t| {
        matches!(
            t.trim().to_ascii_lowercase().as_str(),
            "*" | "write" | "edit" | "write_file"
        )
    });
    let has_shell_tool = spec.host_tools.iter().any(|t| {
        matches!(
            t.trim().to_ascii_lowercase().as_str(),
            "*" | "bash" | "sh" | "shell" | "run_command" | "command_execution"
        )
    });
    if has_write_tool {
        return false;
    }
    !(spec.allow_shell && has_shell_tool)
}

/// Returns true when Codex has shell disabled for a non-empty read-only `host_tools` declaration
/// (e.g. `[Read, Glob, Grep]`), so `agent-mcp` should expose worktree-jailed `read_file`/`list_files`.
pub fn codex_needs_readonly_fs_mcp(spec: &ContainerStartSpec) -> bool {
    !spec.host_tools.is_empty() && codex_disables_shell(spec)
}

#[allow(clippy::too_many_arguments)]
fn build_cli_args(
    vendor: CliVendor,
    session_ref: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    host_tools: &[String],
    allow_shell: bool,
    disable_codex_shell: bool,
    ephemeral: bool,
    tool_mount: Option<&ToolMcpMount>,
) -> Vec<String> {
    match vendor {
        CliVendor::Codex => {
            let mut a = vec!["exec".into()];
            if let Some(eff) = reasoning_effort.map(str::trim).filter(|s| !s.is_empty()) {
                let eff_str = serde_json::to_string(eff).unwrap_or_else(|_| format!("\"{eff}\""));
                a.push("-c".into());
                a.push(format!("model_reasoning_effort={eff_str}"));
            }
            if let Some(tm) = tool_mount {
                let cmd_str =
                    serde_json::to_string(&tm.executable.display().to_string()).unwrap_or_default();
                let args_str = serde_json::to_string(&tm.args).unwrap_or_default();
                a.push("-c".into());
                a.push(format!("mcp_servers.{}.command={cmd_str}", tm.server_name));
                a.push("-c".into());
                a.push(format!("mcp_servers.{}.args={args_str}", tm.server_name));
                for (k, v) in &tm.env {
                    let val_str = serde_json::to_string(v).unwrap_or_default();
                    a.push("-c".into());
                    a.push(format!("mcp_servers.{}.env.{k}={val_str}", tm.server_name));
                }
            }
            if disable_codex_shell {
                a.push("--disable".into());
                a.push("shell_tool".into());
                a.push("--disable".into());
                a.push("unified_exec".into());
            }
            a.push("--ignore-rules".into());
            if let Some(s) = session_ref {
                a.push("resume".into());
                a.push(s.to_owned());
            } else if ephemeral {
                a.push("--ephemeral".into());
            }
            a.push("--dangerously-bypass-approvals-and-sandbox".into());
            a.push("--skip-git-repo-check".into());
            if let Some(m) = model {
                a.push("-m".into());
                a.push(m.to_owned());
            }
            a.push("--json".into());
            a.push("-".into());
            a
        }
        CliVendor::Qoder => {
            let mut a = vec![
                "-p".into(),
                "-o".into(),
                "stream-json".into(),
                "--permission-mode".into(),
                "bypass_permissions".into(),
            ];
            if let Some(s) = session_ref {
                a.push("--resume".into());
                a.push(s.to_owned());
            }
            if host_tools.is_empty() {
                a.push("--tools".into());
                a.push(String::new());
            } else {
                for tool in host_tools {
                    a.push("--allowed-tools".into());
                    a.push(tool.as_str().to_owned());
                }
                let declares_shell = host_tools.iter().any(|t| {
                    matches!(
                        t.trim().to_ascii_lowercase().as_str(),
                        "*" | "bash" | "sh" | "shell" | "run_command"
                    )
                });
                if !allow_shell && !declares_shell {
                    a.push("--disallowed-tools".into());
                    a.push("Bash".into());
                }
            }
            if let Some(tm) = tool_mount {
                a.push("--mcp-config".into());
                a.push(tm.mcp_config_file.display().to_string());
                a.push("--strict-mcp-config".into());
                a.push("--allowed-tools".into());
                a.push(format!("mcp__{}__*", tm.server_name));
            }
            if let Some(m) = model {
                a.push("-m".into());
                a.push(m.to_owned());
            }
            a
        }
        CliVendor::Claude => {
            let mut a = vec![
                "-p".into(),
                "--verbose".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--permission-mode".into(),
                "bypassPermissions".into(),
            ];
            if let Some(s) = session_ref {
                a.push("--resume".into());
                a.push(s.to_owned());
            }
            for tool in host_tools {
                a.push("--allowedTools".into());
                a.push(tool.as_str().to_owned());
            }
            if let Some(tm) = tool_mount {
                a.push("--mcp-config".into());
                a.push(tm.mcp_config_file.display().to_string());
                a.push("--allowedTools".into());
                a.push(format!("mcp__{}__*", tm.server_name));
            }
            if let Some(m) = model {
                a.push("-m".into());
                a.push(m.to_owned());
            }
            a
        }
    }
}

// ── 3. Program Driver (Trusted External Script / JSONL Program) ─────────────

pub struct ProgramDriver {
    pub backend_name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl VendorDriver for ProgramDriver {
    fn name(&self) -> &str {
        &self.backend_name
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            resumable_session: true,
            checkpoint: true,
            exact_provider_usage: true,
            native_tools: Vec::new(),
        }
    }

    fn build_launch(
        &self,
        spec: &ContainerStartSpec,
        input: &TurnInput,
        session_ref: Option<&str>,
        _tool_mount: Option<&ToolMcpMount>,
    ) -> Result<DriverLaunch> {
        let stdin_payload = serde_json::to_string(&serde_json::json!({
            "spec": spec,
            "input": input,
            "session_ref": session_ref,
        }))
        .unwrap_or_default();
        Ok(DriverLaunch {
            program: PathBuf::from(&self.program),
            args: self.args.iter().map(|s| s.as_str().to_owned()).collect(),
            env: common_env(spec),
            stdin_payload,
        })
    }

    fn parse_event_line(&self, line: &str) -> Option<AgentEvent> {
        serde_json::from_str::<AgentEvent>(line).ok()
    }
}

/// A deterministic program has no model, provider session or prompt.
pub struct ScriptDriver;

impl ScriptDriver {
    pub fn launch(
        cmd: &[String],
        input: &crate::core::protocol::cri::ActivationInput,
    ) -> Result<DriverLaunch> {
        let Some((program, args)) = cmd.split_first().filter(|(s, _)| !s.trim().is_empty()) else {
            return Err(crate::core::protocol::Error::invalid(
                "missing script command",
            ));
        };
        Ok(DriverLaunch {
            program: program.into(),
            args: args.to_vec(),
            env: BTreeMap::new(),
            stdin_payload: serde_json::to_string(input)
                .map_err(|e| crate::core::protocol::Error::invalid(e.to_string()))?,
        })
    }
}
