//! Thin vendor drivers (`PiDriver`, `CliDriver` for Codex/Qoder/Claude, `ProgramDriver`)
//! translating vendor wire protocols into unified `adapter::ir::AgentEvent`.

use crate::adapter::ir::{AgentEvent, DriverLaunch, VendorDriver};
use crate::core::protocol::Result;
use crate::core::protocol::cri::{ContainerStartSpec, RuntimeCapabilities, TurnInput};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn build_prompt_payload(spec: &ContainerStartSpec, input: &TurnInput) -> String {
    let b = &spec.bootstrap;
    let mut buf = format!(
        "# Pod Goal\n{}\n\n# Sandbox & IO Contract\nbranch={} peers={:?}\nwrite_paths={:?}\nio.inputs={:?}\nio.outputs={:?}\nis_merger={} stage_required_outputs_across_pods={:?}\n\n# Agent Instructions\n{}\n\n# Incoming Mail\n",
        b.worker_goal,
        b.mount_branch,
        b.pod_peers,
        b.write_paths,
        b.io_inputs,
        b.io_outputs,
        b.is_merger,
        b.node_required_outputs,
        spec.instructions,
    );
    for msg in &input.messages {
        buf.push_str(&format!(
            "- [seq={}] from @{}: {}\n",
            msg.seq, msg.from, msg.summary
        ));
    }
    buf
}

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
    ) -> Result<DriverLaunch> {
        let mut args = vec!["--print".into(), "--mode".into(), "json".into()];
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
            stdin_payload: build_prompt_payload(spec, input),
        })
    }

    fn parse_event_line(&self, line: &str) -> Option<AgentEvent> {
        let v: Value = serde_json::from_str(line).ok()?;
        match v.get("type")?.as_str()? {
            "session" => Some(AgentEvent::SessionBound {
                session_id: v.get("session_id")?.as_str()?.to_owned(),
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
            "usage" => Some(AgentEvent::UsageReported {
                provider_calls: v.get("provider_calls").and_then(Value::as_u64),
                tokens: v.get("tokens").and_then(Value::as_u64),
            }),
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
    ) -> Result<DriverLaunch> {
        let mut args = build_cli_args(self.vendor, session_ref, &spec.host_tools);
        if let Some(m) = spec.model.as_deref().or(self.model.as_deref()) {
            args.push("-m".into());
            args.push(m.to_owned());
        }
        Ok(DriverLaunch {
            program: PathBuf::from(&self.executable),
            args,
            env: common_env(spec),
            stdin_payload: build_prompt_payload(spec, input),
        })
    }

    fn parse_event_line(&self, line: &str) -> Option<AgentEvent> {
        let v: Value = serde_json::from_str(line).ok()?;
        match v.get("type")?.as_str()? {
            "thread.started" => Some(AgentEvent::SessionBound {
                session_id: v.get("thread_id")?.as_str()?.to_owned(),
            }),
            "system" | "init" => {
                v.get("session_id")
                    .and_then(Value::as_str)
                    .map(|s| AgentEvent::SessionBound {
                        session_id: s.to_owned(),
                    })
            }
            "result" | "turn.completed" => Some(AgentEvent::TurnCompleted {
                summary: v.get("result").and_then(Value::as_str).map(str::to_owned),
            }),
            "error" | "turn.failed" => Some(AgentEvent::TurnFailed {
                message: v
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("cli turn failed")
                    .to_owned(),
            }),
            _ => None,
        }
    }
}

fn build_cli_args(
    vendor: CliVendor,
    session_ref: Option<&str>,
    host_tools: &[String],
) -> Vec<String> {
    match vendor {
        CliVendor::Codex => {
            let mut a = vec!["exec".into()];
            if let Some(s) = session_ref {
                a.push("resume".into());
                a.push(s.to_owned());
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
            for tool in host_tools {
                a.push("--allowed-tools".into());
                a.push(tool.as_str().to_owned());
            }
            a
        }
        CliVendor::Claude => {
            let mut a = vec![
                "-p".into(),
                "--verbose".into(),
                "--output-format".into(),
                "stream-json".into(),
            ];
            if let Some(s) = session_ref {
                a.push("--resume".into());
                a.push(s.to_owned());
            }
            for tool in host_tools {
                a.push("--allowedTools".into());
                a.push(tool.as_str().to_owned());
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
