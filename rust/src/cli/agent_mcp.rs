//! Container-scoped Pod MCP server (`agentgenome agent-mcp`) & CLI bridge (`agentgenome agent-tool`).
//!
//! Mounted automatically into `qodercli`, `claude`, `codex`, and `pi` containers via downward
//! `ToolMcpMount` IR:
//! - Dynamically exposes ONLY the tools listed in the container's `granted_tools`.
//! - Uses pluggable `WorkspaceMaterializer` so LLMs pass workspace-relative `output_files`
//!   (e.g. `{"package_archive": "out/pkg.tar.gz"}`) while `CoreApi` receives strict SHA256 `ArtifactRef`s.

use crate::core::client::CoreClient;
use crate::core::controller::LocalWorktreeMaterializer;
use crate::core::protocol::entities::{
    AgentTemplate, JoinRule, PodRoutingPolicy, SessionMode, WorkerTemplate, WorkloadPolicy,
};
use crate::core::protocol::model::{ArtifactRef, PermissionSet, Quota};
use crate::core::protocol::ports::WorkspaceMaterializer;
use crate::core::protocol::primitives::{MentionTarget, SignalImpact};
use crate::core::protocol::{Error, ErrorCode, Result};
use crate::core::tools::AgentToolCall;
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Clone)]
pub struct AgentPodEnv {
    pub endpoint: String,
    pub token: String,
    pub worktree: PathBuf,
    pub mount_branch: String,
    pub granted_tools: BTreeSet<String>,
}

impl AgentPodEnv {
    pub fn from_process_env() -> Result<Self> {
        let endpoint = std::env::var("AGENTGENOME_ENDPOINT")
            .map_err(|_| Error::unauthorized("missing AGENTGENOME_ENDPOINT"))?;
        let token = std::env::var("AGENTGENOME_TOKEN")
            .map_err(|_| Error::unauthorized("missing AGENTGENOME_TOKEN"))?;
        let worktree = std::env::var("AGENTGENOME_WORKTREE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        let mount_branch =
            std::env::var("AGENTGENOME_MOUNT_BRANCH").unwrap_or_else(|_| "main".into());
        let raw_granted = std::env::var("AGENTGENOME_GRANTED_TOOLS").unwrap_or_default();
        let granted_tools: BTreeSet<String> = raw_granted
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(Self {
            endpoint,
            token,
            worktree,
            mount_branch,
            granted_tools,
        })
    }

    pub fn allows(&self, tool_name: &str) -> bool {
        // Scheduler 不签发通配符，服务调用只认明确授权。
        let service = tool_name == "call_service" || tool_name.starts_with("call_service:");
        self.granted_tools.contains(tool_name) || (!service && self.granted_tools.contains("*"))
    }
}

pub async fn run_agent_mcp_stdio() -> Result<()> {
    let env = AgentPodEnv::from_process_env()?;
    let materializer: Arc<dyn WorkspaceMaterializer> = Arc::new(LocalWorktreeMaterializer);
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(resp) = handle_agent_rpc(&msg, &env, materializer.as_ref()).await {
            let mut encoded = serde_json::to_string(&resp)
                .map_err(|e| Error::internal(format!("encode agent-mcp response: {e}")))?;
            encoded.push('\n');
            stdout.write_all(encoded.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

pub async fn handle_agent_rpc(
    msg: &Value,
    env: &AgentPodEnv,
    materializer: &dyn WorkspaceMaterializer,
) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str)?;
    let id = msg.get("id")?.clone();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "agentgenome_pod",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "Scoped AgentGenome Pod primitives for this container. Only tools granted to your container role are exposed."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": filtered_tool_schemas(env) })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = if matches!(name, "read_worktree_file" | "list_worktree_files") {
                execute_readonly_worktree_tool(env, name, &args).map(ToolReply::Json)
            } else {
                execute_tool(env, materializer, name, &args).await
            };
            match result {
                Ok(ToolReply::Text(text)) => Ok(json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": false
                })),
                Ok(ToolReply::Json(val)) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                    }],
                    "structuredContent": val,
                    "isError": false
                })),
                Err(err) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": format!("error ({:?}): {}", err.code, err.message)
                    }],
                    "isError": true
                })),
            }
        }
        other => Err((-32601, format!("method not found: `{other}`"))),
    };

    match result {
        Ok(res) => Some(json!({ "jsonrpc": "2.0", "id": id, "result": res })),
        Err((code, message)) => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        })),
    }
}

pub fn filtered_tool_schemas(env: &AgentPodEnv) -> Vec<Value> {
    let mut out: Vec<Value> = all_pod_tool_schemas()
        .into_iter()
        .filter(|schema| {
            schema
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| env.allows(n))
        })
        .collect();
    let targets: Vec<_> = env
        .granted_tools
        .iter()
        .filter_map(|s| s.strip_prefix("invoke_sop:"))
        .filter(|s| crate::core::protocol::entities::valid_sop_name(s))
        .collect();
    if !targets.is_empty() {
        out.push(json!({"name":"invoke_sop","description":"Start an installed SOP. If wait is true, end this turn to receive its completion report.",
        "inputSchema":{"type":"object","required":["package"],"properties":{
            "package":{"type":"string","enum":targets},
            "inputs":{"type":"object","additionalProperties":{"type":"string"}},
            "wait":{"type":"boolean","default":false}}}}));
    }
    // 控制器只注入受管路由标记。具体目标由 Sidecar 按绑定检查并审计。
    if std::env::var("AG_MANAGED_SERVICES").as_deref() == Ok("1") {
        let targets: Vec<_> = env
            .granted_tools
            .iter()
            .filter_map(|s| s.strip_prefix("call_service:"))
            .filter(|s| valid_service_name(s))
            .collect();
        if env.allows("call_service") || !targets.is_empty() {
            let mut service = json!({"type":"string","pattern":"^[a-zA-Z0-9_-]+$"});
            if !env.allows("call_service") {
                service["enum"] = json!(targets);
            }
            out.push(json!({
                "name": "call_service",
                "description": "Query a service declared in policy.uses through the Pod sidecar.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"service": service, "payload": {"type": "object"}},
                    "required": ["service", "payload"]
                }
            }));
        }
    }
    if env.granted_tools.contains("read_worktree_file") {
        out.push(json!({
            "name": "read_worktree_file",
            "description": "Read a UTF-8 text file inside this container's read-only Pod worktree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside the Pod worktree" }
                },
                "required": ["path"]
            }
        }));
    }
    if env.granted_tools.contains("list_worktree_files") {
        out.push(json!({
            "name": "list_worktree_files",
            "description": "List relative file paths inside this container's read-only Pod worktree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prefix": { "type": "string", "description": "Optional relative directory prefix" }
                }
            }
        }));
    }
    out
}

fn has_dot_git_component(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == ".git")
}

fn execute_readonly_worktree_tool(env: &AgentPodEnv, name: &str, args: &Value) -> Result<Value> {
    if !env.granted_tools.contains(name) {
        return Err(Error::unauthorized(format!(
            "tool `{name}` is not granted to this container"
        )));
    }
    let canon_wt = std::fs::canonicalize(&env.worktree)
        .map_err(|e| Error::invalid(format!("worktree unavailable: {e}")))?;
    match name {
        "read_worktree_file" => {
            let rel = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::invalid("missing `path`"))?;
            if Path::new(rel).is_absolute() || has_dot_git_component(Path::new(rel)) {
                return Err(Error::unauthorized("forbidden worktree path"));
            }
            let target = std::fs::canonicalize(canon_wt.join(rel))
                .map_err(|e| Error::not_found(format!("`{rel}`: {e}")))?;
            let Ok(rel_canon) = target.strip_prefix(&canon_wt) else {
                return Err(Error::unauthorized("path escapes Pod worktree"));
            };
            if has_dot_git_component(rel_canon) {
                return Err(Error::unauthorized("forbidden `.git` metadata access"));
            }
            let bytes = std::fs::read(&target)?;
            let clipped = &bytes[..bytes.len().min(65_536)];
            let text = String::from_utf8_lossy(clipped).into_owned();
            Ok(json!({
                "path": rel,
                "size": bytes.len(),
                "truncated": bytes.len() > 65_536,
                "content": text
            }))
        }
        "list_worktree_files" => {
            let prefix = args
                .get("prefix")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if Path::new(prefix).is_absolute() || has_dot_git_component(Path::new(prefix)) {
                return Err(Error::unauthorized("forbidden worktree prefix"));
            }
            let start = if prefix.is_empty() {
                canon_wt.clone()
            } else {
                std::fs::canonicalize(canon_wt.join(prefix))
                    .map_err(|e| Error::not_found(format!("`{prefix}`: {e}")))?
            };
            let Ok(rel_start) = start.strip_prefix(&canon_wt) else {
                return Err(Error::unauthorized("prefix escapes Pod worktree"));
            };
            if has_dot_git_component(rel_start) {
                return Err(Error::unauthorized("forbidden `.git` metadata access"));
            }
            let mut files = Vec::new();
            collect_worktree_files(&canon_wt, &start, &mut files);
            files.sort();
            Ok(json!({ "files": files }))
        }
        _ => Err(Error::not_found(name)),
    }
}

fn collect_worktree_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    if out.len() >= 512 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= 512 {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let p = entry.path();
        if p.file_name().and_then(|n| n.to_str()) == Some(".git") {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(&p) else {
            continue;
        };
        let Ok(rel) = canon.strip_prefix(root) else {
            continue;
        };
        if has_dot_git_component(rel) {
            continue;
        }
        if ft.is_dir() {
            collect_worktree_files(root, &canon, out);
        } else if ft.is_file() {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
}

fn all_pod_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "name": "diff",
            "description": "Read-only Git diff between two Pod branches (includes uncommitted worktree edits on head_ref without mutating Git state).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "base_ref": { "type": "string", "description": "Base branch (default: main)" },
                    "head_ref": { "type": "string", "description": "Branch to inspect (e.g. feat-work)" }
                },
                "required": ["head_ref"]
            }
        }),
        json!({
            "name": "mention",
            "description": "Send a Pod collaboration message (@agent, @role, or @all). Routed safely at turn boundaries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_agent": { "type": "string", "description": "Peer agent name (e.g. reviewer)" },
                    "target_role": { "type": "string", "description": "Peer role (e.g. checker)" },
                    "broadcast_all": { "type": "boolean", "description": "Set true to address @all peers" },
                    "summary": { "type": "string", "description": "Concise one-line message summary" },
                    "detail": { "type": "string", "description": "Optional detailed note stored in Memory Index" },
                    "branch_ref": { "type": "string", "description": "Optional branch reference (defaults to current mount branch)" },
                    "impact": {
                        "type": "string",
                        "enum": ["alters_next_decision", "informational_only", "invalidates_premise"],
                        "description": "Default: alters_next_decision"
                    }
                },
                "required": ["summary"]
            }
        }),
        json!({
            "name": "merge",
            "description": "Merge a source branch into Pod `main` (authorized mergers only). Pass `output_files` (map of output key -> worktree-relative file path) to materialize artifacts automatically; set `seal_pod: true` when closing the Pod contract.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_branch": { "type": "string", "description": "Source branch to merge (defaults to current mount branch)" },
                    "target_branch": { "type": "string", "description": "Target branch (default: main)" },
                    "expected_main_rev": { "type": "string", "description": "Optional expected target HEAD SHA (auto-resolved from local Git ref when omitted)" },
                    "summary": { "type": "string", "description": "Merge summary" },
                    "output_files": {
                        "type": "object",
                        "description": "Map of required output key -> relative file path in worktree",
                        "additionalProperties": { "type": "string" }
                    },
                    "seal_pod": { "type": "boolean", "description": "Set true to run stage verifier and seal Pod on success" }
                },
                "required": ["summary"]
            }
        }),
        json!({
            "name": "fork",
            "description": "Create an isolated Git worktree branch inside this Pod.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "branch_name": { "type": "string" },
                    "base_rev": { "type": "string" },
                    "bind_to_agent": { "type": "string" }
                },
                "required": ["branch_name"]
            }
        }),
        json!({
            "name": "expand",
            "description": "Decompose current task into parallel/dependent child Worker Pods within remaining conserved Quota (`join` automatically resumes you with child outputs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "children": {
                        "type": "array",
                        "description": "List of child sub-tasks (`{id, goal, instructions, depends_on, write_paths}` or full `WorkerTemplate`)",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "description": "Short local ID (e.g. `part_a`)" },
                                "goal": { "type": "string", "description": "Child Pod objective" },
                                "instructions": { "type": "string", "description": "Detailed instructions for child Agent" },
                                "depends_on": { "type": "array", "items": { "type": "string" } },
                                "write_paths": { "type": "array", "items": { "type": "string" } }
                            },
                            "required": ["id", "goal"]
                        }
                    },
                    "join_rule": { "description": "`\"all\"` (default) or `{\"any\": k}`" }
                },
                "required": ["children"]
            }
        }),
        json!({
            "name": "query_memory",
            "description": "Pull structured Memory Index entries across the Run on demand.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node_id": { "type": "string" },
                    "worker_id": { "type": "string" },
                    "tag": { "type": "string" },
                    "keyword": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "put_memory",
            "description": "Record a structured finding or summary into the Run's Memory Index.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tag": { "type": "string" },
                    "summary": { "type": "string" },
                    "branch": { "type": "string" }
                },
                "required": ["tag", "summary"]
            }
        }),
        json!({
            "name": "put_artifact",
            "description": "Upload a worktree file (`file_path`) or raw `content_base64` as an immutable SHA256 ArtifactRef.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file_path": { "type": "string", "description": "Relative file path inside current worktree" },
                    "media_type": { "type": "string" },
                    "content_base64": { "type": "string" }
                }
            }
        }),
    ]
}

fn resolve_git_ref_sha(worktree: &Path, git_ref: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(worktree)
        .args(["rev-parse", git_ref])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if s.is_empty() { None } else { Some(s) }
}

fn valid_service_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

enum ToolReply {
    Json(Value),
    Text(String),
}

// Sidecar 统一标注 application/json，按实际响应体区分 JSON 和纯文本。
fn service_reply(body: &[u8]) -> Result<ToolReply> {
    if let Ok(value) = serde_json::from_slice(body) {
        return Ok(ToolReply::Json(value));
    }
    let text = std::str::from_utf8(body)
        .map_err(|e| Error::internal(format!("invalid UTF-8 service response: {e}")))?;
    Ok(ToolReply::Text(text.to_owned()))
}

async fn call_service(env: &AgentPodEnv, args: &Value) -> Result<ToolReply> {
    let service = args["service"]
        .as_str()
        .filter(|s| valid_service_name(s))
        .ok_or_else(|| Error::invalid("service must match [a-zA-Z0-9_-]+"))?;
    if !env.allows("call_service") && !env.allows(&format!("call_service:{service}")) {
        return Err(Error::unauthorized(
            "call_service not granted for this service",
        ));
    }
    let payload = args["payload"]
        .as_object()
        .ok_or_else(|| Error::invalid("payload must be an object"))?;
    let addr = WorkloadPolicy::service_address(&env.endpoint)?;
    if !addr.ip().is_loopback() {
        return Err(Error::invalid("expected a loopback sidecar endpoint"));
    }
    let transport = |e: reqwest::Error| {
        let message = if e.is_timeout() {
            format!("call_service timed out for {service}")
        } else {
            e.to_string()
        };
        Error::new(ErrorCode::BackendUnavailable, message)
    };
    let response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(transport)?
        .post(format!("http://{addr}/v1/data/{service}"))
        .bearer_auth(&env.token)
        .json(payload)
        .send()
        .await
        .map_err(transport)?;
    let status = response.status();
    let body = response.bytes().await.map_err(transport)?;
    if !status.is_success() {
        let code = match status.as_u16() {
            400 => ErrorCode::InvalidArgument,
            401 | 403 => ErrorCode::Unauthorized,
            _ => ErrorCode::BackendUnavailable,
        };
        let mut message = format!("HTTP {status}");
        if !body.is_empty() {
            message.push_str(": ");
            message.push_str(&String::from_utf8_lossy(&body));
        }
        return Err(Error::new(code, message));
    }
    service_reply(&body)
}

pub async fn execute_container_tool(
    env: &AgentPodEnv,
    materializer: &dyn WorkspaceMaterializer,
    tool_name: &str,
    args: &Value,
) -> Result<Value> {
    // agent-tool 以 JSON 输出所有成功值，纯文本按字符串无损传递。
    match execute_tool(env, materializer, tool_name, args).await? {
        ToolReply::Json(value) => Ok(value),
        ToolReply::Text(text) => Ok(Value::String(text)),
    }
}

async fn execute_tool(
    env: &AgentPodEnv,
    materializer: &dyn WorkspaceMaterializer,
    tool_name: &str,
    args: &Value,
) -> Result<ToolReply> {
    if tool_name == "call_service" {
        return call_service(env, args).await;
    }

    // Do NOT short-circuit `granted_tools` purely client-side when a server is reachable:
    // forwarding to `/v1/agent/tool` ensures `CoreApi` enforces RBAC AND records
    // `agent_tool_rejected` in the central SQLite `events` audit log!
    let client = CoreClient::new(&env.endpoint, &env.token, Duration::from_secs(15))?;

    let call = match tool_name {
        "invoke_sop" => AgentToolCall::InvokeSop {
            package: args["package"]
                .as_str()
                .ok_or_else(|| Error::invalid("missing package"))?
                .into(),
            inputs: serde_json::from_value(args.get("inputs").cloned().unwrap_or(json!({})))
                .map_err(|e| Error::invalid(e.to_string()))?,
            wait: serde_json::from_value(args.get("wait").cloned().unwrap_or(json!(false)))
                .map_err(|e| Error::invalid(e.to_string()))?,
        },
        "diff" => {
            let base_ref = args
                .get("base_ref")
                .and_then(Value::as_str)
                .unwrap_or("main")
                .to_owned();
            let head_ref = args
                .get("head_ref")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `head_ref`"))?
                .to_owned();
            AgentToolCall::Diff { base_ref, head_ref }
        }
        "mention" => {
            let target = if args
                .get("broadcast_all")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                MentionTarget::All
            } else if let Some(ag) = args.get("target_agent").and_then(Value::as_str) {
                MentionTarget::AgentName(ag.to_owned())
            } else if let Some(role) = args.get("target_role").and_then(Value::as_str) {
                MentionTarget::Role(role.to_owned())
            } else {
                return Err(Error::invalid(
                    "mention requires `target_agent`, `target_role`, or `broadcast_all: true`",
                ));
            };
            let summary = args
                .get("summary")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `summary`"))?
                .to_owned();
            let detail = args
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let branch_ref = args
                .get("branch_ref")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| Some(env.mount_branch.clone()));
            let impact = match args
                .get("impact")
                .and_then(Value::as_str)
                .unwrap_or("alters_next_decision")
            {
                "informational_only" => SignalImpact::InformationalOnly,
                "invalidates_premise" => SignalImpact::InvalidatesPremise,
                _ => SignalImpact::AltersNextDecision,
            };
            AgentToolCall::Mention {
                target,
                summary,
                detail,
                branch_ref,
                impact,
            }
        }
        "merge" => {
            let source_branch = args
                .get("source_branch")
                .and_then(Value::as_str)
                .unwrap_or(&env.mount_branch)
                .to_owned();
            let target_branch = args
                .get("target_branch")
                .and_then(Value::as_str)
                .unwrap_or("main")
                .to_owned();
            let summary = args
                .get("summary")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `summary`"))?
                .to_owned();
            let seal_pod = args
                .get("seal_pod")
                .and_then(Value::as_bool)
                .unwrap_or(target_branch == "main");

            let outputs: BTreeMap<String, ArtifactRef> = args
                .get("outputs")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();

            let mut output_files: BTreeMap<String, String> = BTreeMap::new();
            if env.allows("merge")
                && let Some(files_map) = args.get("output_files").and_then(Value::as_object)
            {
                // Validate path confinement & existence immediately for fast caller feedback,
                // while deferring final SHA256 artifact capture until AFTER `PodController` merges and runs verifier.
                let source_wt = resolve_source_worktree(&env.worktree, &source_branch);
                for (out_key, rel_val) in files_map {
                    let rel_path = rel_val.as_str().ok_or_else(|| {
                        Error::invalid(format!("output_files.`{out_key}` must be a string path"))
                    })?;
                    let _ = materializer
                        .read_output(&source_wt, rel_path)
                        .or_else(|_| materializer.read_output(&env.worktree, rel_path))?;
                    output_files.insert(out_key.clone(), rel_path.to_owned());
                }
            }

            let expected_main_rev = args
                .get("expected_main_rev")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    if source_branch == target_branch {
                        None
                    } else {
                        resolve_git_ref_sha(&env.worktree, &target_branch)
                    }
                })
                .unwrap_or_default();

            AgentToolCall::Merge {
                source_branch,
                target_branch: Some(target_branch),
                expected_main_rev,
                summary,
                outputs,
                output_files,
                seal_pod,
            }
        }
        "fork" => {
            let branch_name = args
                .get("branch_name")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `branch_name`"))?
                .to_owned();
            let base_rev = args
                .get("base_rev")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let bind_to_agent = args
                .get("bind_to_agent")
                .and_then(Value::as_str)
                .map(str::to_owned);
            AgentToolCall::Fork {
                branch_name,
                base_rev,
                bind_to_agent,
            }
        }
        "expand" => {
            if !env.allows("expand") {
                AgentToolCall::Expand {
                    children: Vec::new(),
                    join_rule: JoinRule::All,
                }
            } else {
                let children_val = args
                    .get("children")
                    .cloned()
                    .ok_or_else(|| Error::invalid("missing `children`"))?;
                let children =
                    match serde_json::from_value::<Vec<WorkerTemplate>>(children_val.clone()) {
                        Ok(full) => full,
                        Err(_) => {
                            compile_simple_expand_children(&client, &env.token, &children_val)
                                .await?
                        }
                    };
                let join_rule: JoinRule = args
                    .get("join_rule")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or(JoinRule::All);
                AgentToolCall::Expand {
                    children,
                    join_rule,
                }
            }
        }
        "query_memory" => AgentToolCall::QueryMemory {
            node_id: args
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            worker_id: args
                .get("worker_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            tag: args.get("tag").and_then(Value::as_str).map(str::to_owned),
            keyword: args
                .get("keyword")
                .and_then(Value::as_str)
                .map(str::to_owned),
            limit: args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
        },
        "put_memory" => {
            let tag = args
                .get("tag")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `tag`"))?
                .to_owned();
            let summary = args
                .get("summary")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `summary`"))?
                .to_owned();
            let branch = args
                .get("branch")
                .and_then(Value::as_str)
                .map(str::to_owned);
            AgentToolCall::PutMemory {
                tag,
                summary,
                branch,
                content_ref: None,
            }
        }
        "put_artifact" => {
            if !env.allows("put_artifact") {
                AgentToolCall::PutArtifact {
                    media_type: "application/octet-stream".into(),
                    content_base64: String::new(),
                }
            } else if let Some(rel_path) = args.get("file_path").and_then(Value::as_str) {
                let (bytes, inferred_media) = materializer.read_output(&env.worktree, rel_path)?;
                let media_type = args
                    .get("media_type")
                    .and_then(Value::as_str)
                    .unwrap_or(&inferred_media)
                    .to_owned();
                let content_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                AgentToolCall::PutArtifact {
                    media_type,
                    content_base64,
                }
            } else {
                let content_base64 = args
                    .get("content_base64")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::invalid("provide `file_path` or `content_base64`"))?
                    .to_owned();
                let media_type = args
                    .get("media_type")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream")
                    .to_owned();
                AgentToolCall::PutArtifact {
                    media_type,
                    content_base64,
                }
            }
        }
        other => return Err(Error::invalid(format!("unknown Pod primitive `{other}`"))),
    };

    serde_json::to_value(client.call_agent_tool(&call).await?)
        .map(ToolReply::Json)
        .map_err(|e| Error::internal(e.to_string()))
}

/// When a `reviewer` mounted on `main` (`<pod>/shared`) merges `source_branch = "feat-work"`,
/// resolve `<pod>/worktrees/feat-work` so `output_files` produced on `feat-work` can be materialized directly!
fn resolve_source_worktree(current_wt: &Path, source_branch: &str) -> PathBuf {
    if source_branch == "main" {
        if current_wt.file_name().and_then(|n| n.to_str()) == Some("shared") {
            return current_wt.to_path_buf();
        }
        if let Some(pod_dir) = current_wt.parent().and_then(Path::parent) {
            let shared = pod_dir.join("shared");
            if shared.is_dir() {
                return shared;
            }
        }
        return current_wt.to_path_buf();
    }
    let slug: String = source_branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // If `current_wt` is `<pod>/shared`, sibling is `<pod>/worktrees/<slug>`
    if current_wt.file_name().and_then(|n| n.to_str()) == Some("shared")
        && let Some(pod_dir) = current_wt.parent()
    {
        let candidate = pod_dir.join("worktrees").join(&slug);
        if candidate.is_dir() {
            return candidate;
        }
    }
    // If `current_wt` is `<pod>/worktrees/<other>`, sibling is `<pod>/worktrees/<slug>`
    if let Some(wt_parent) = current_wt.parent() {
        let candidate = wt_parent.join(&slug);
        if candidate.is_dir() {
            return candidate;
        }
    }
    current_wt.to_path_buf()
}

#[derive(serde::Deserialize)]
struct SimpleChildSpec {
    id: String,
    #[serde(default)]
    alias: Option<String>,
    goal: String,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    write_paths: Option<Vec<String>>,
    #[serde(default)]
    host_tools: Option<Vec<String>>,
    #[serde(default)]
    primitives: Option<Vec<String>>,
}

async fn compile_simple_expand_children(
    client: &CoreClient,
    token: &str,
    children_val: &Value,
) -> Result<Vec<WorkerTemplate>> {
    let specs: Vec<SimpleChildSpec> =
        serde_json::from_value(children_val.clone()).map_err(|e| {
            Error::invalid(format!(
                "invalid `expand.children` (expected `{{id, goal, ...}}` or `WorkerTemplate`): {e}"
            ))
        })?;
    if specs.is_empty() {
        return Err(Error::invalid("`expand.children` cannot be empty"));
    }

    let rest = token
        .strip_prefix("agent|")
        .ok_or_else(|| Error::unauthorized("invalid container token for expand"))?;
    let parts: Vec<&str> = rest.splitn(3, '|').collect();
    if parts.len() != 3 {
        return Err(Error::unauthorized("malformed container token for expand"));
    }
    let (run_id, worker_id, agent_id) = (parts[0], parts[1], parts[2]);

    let trace = client.get_run_trace(run_id).await?;
    let ctx = extract_parent_context(&trace, worker_id, agent_id)?;

    let n = specs.len() as u64;
    if ctx.rem_quota.max_depth <= 1 {
        return Err(Error::new(
            crate::ErrorCode::DepthExceeded,
            format!(
                "cannot expand: parent remaining max_depth ({}) must be > 1",
                ctx.rem_quota.max_depth
            ),
        ));
    }
    if ctx.rem_quota.max_wall_secs == 0
        || ctx.rem_quota.max_provider_calls < n
        || ctx.rem_quota.max_tool_calls < n
        || ctx.rem_quota.max_tokens < n
    {
        return Err(Error::new(
            crate::ErrorCode::QuotaExhausted,
            "insufficient remaining parent quota to split across expanded children",
        ));
    }
    let shares = n.saturating_add(1);
    let div_share = |avail: u64| -> u64 {
        if avail >= shares {
            avail / shares
        } else {
            avail / n
        }
    };
    let child_depth = ctx.rem_quota.max_depth - 1;
    let per_child_quota = Quota {
        max_provider_calls: div_share(ctx.rem_quota.max_provider_calls),
        max_tool_calls: div_share(ctx.rem_quota.max_tool_calls),
        max_tokens: div_share(ctx.rem_quota.max_tokens),
        max_wall_secs: ctx.rem_quota.max_wall_secs,
        max_depth: child_depth,
    };

    let mut out = Vec::with_capacity(specs.len());
    for s in specs {
        let granted = match s.primitives {
            Some(req) => {
                if !ctx.parent_perms.allowed_tools.contains("*")
                    && req
                        .iter()
                        .any(|t| !ctx.parent_perms.allowed_tools.contains(t))
                {
                    return Err(Error::unauthorized(
                        "expanded child primitives exceed parent allowed_tools",
                    ));
                }
                req
            }
            None => {
                let defaults = ["merge", "put_artifact", "put_memory", "query_memory"];
                if ctx.parent_perms.allowed_tools.contains("*") {
                    defaults.iter().map(|x| (*x).to_owned()).collect()
                } else {
                    defaults
                        .iter()
                        .filter(|x| ctx.parent_perms.allowed_tools.contains(**x))
                        .map(|x| (*x).to_owned())
                        .collect()
                }
            }
        };
        let allowed_set: BTreeSet<String> = granted.iter().cloned().collect();
        let instr = s.instructions.unwrap_or_else(|| s.goal.clone());
        let w_paths = match s.write_paths {
            Some(custom) => {
                if !client_write_paths_within(&custom, &ctx.write_paths) {
                    return Err(Error::unauthorized(
                        "expanded child write_paths exceed parent write_paths",
                    ));
                }
                custom
            }
            None => ctx.write_paths.clone(),
        };
        let h_tools = match s.host_tools {
            Some(custom) => {
                if !client_host_tools_within(&custom, &ctx.host_tools, ctx.parent_perms.allow_shell)
                {
                    return Err(Error::unauthorized(
                        "expanded child host_tools exceed parent host_tools",
                    ));
                }
                custom
            }
            None => ctx.host_tools.clone(),
        };

        out.push(WorkerTemplate {
            local_id: s.id,
            alias: s.alias,
            goal: s.goal,
            depends_on: s.depends_on,
            quota: per_child_quota,
            permissions: PermissionSet {
                allowed_tools: allowed_set,
                allow_shell: ctx.parent_perms.allow_shell,
                allow_expand: ctx.parent_perms.allow_expand && child_depth > 1,
                allow_merge: ctx.parent_perms.allow_merge,
            },
            mounts: BTreeMap::new(),
            agents: vec![AgentTemplate {
                name: "main".into(),
                alias: None,
                role: "worker".into(),
                backend_ref: ctx.backend_ref.clone(),
                agent_ref: "agent:expanded".into(),
                model: ctx.model.clone(),
                reasoning_effort: ctx.reasoning_effort.clone(),
                session_mode: ctx.session_mode,
                instructions: instr,
                mount_branch: "main".into(),
                host_tools: h_tools,
                granted_tools: granted,
                write_paths: w_paths,
                io_inputs: Vec::new(),
                io_outputs: Vec::new(),
            }],
            routing: PodRoutingPolicy::default(),
            max_unsealed_idle_nudges: Some(2),
        });
    }
    Ok(out)
}

struct ParentExpandContext {
    rem_quota: Quota,
    parent_perms: PermissionSet,
    backend_ref: String,
    model: Option<String>,
    reasoning_effort: Option<String>,
    session_mode: SessionMode,
    host_tools: Vec<String>,
    write_paths: Vec<String>,
}

fn client_write_paths_within(child_paths: &[String], parent_paths: &[String]) -> bool {
    if child_paths.is_empty() {
        return true;
    }
    if parent_paths.is_empty() {
        return false;
    }
    if parent_paths.iter().any(|p| p == "*" || p == "**") {
        return true;
    }
    child_paths.iter().all(|cpat| {
        if cpat == "*" || cpat == "**" {
            return false;
        }
        if let Some(cprefix) = cpat.strip_suffix("/**") {
            parent_paths.iter().any(|ppat| {
                ppat.strip_suffix("/**")
                    .is_some_and(|pp| cprefix == pp || cprefix.starts_with(&format!("{pp}/")))
            })
        } else {
            parent_paths.iter().any(|ppat| {
                if let Some(pp) = ppat.strip_suffix("/**") {
                    cpat == pp || cpat.starts_with(&format!("{pp}/"))
                } else {
                    cpat == ppat
                }
            })
        }
    })
}

fn client_host_tools_within(
    child_tools: &[String],
    parent_tools: &[String],
    allow_shell: bool,
) -> bool {
    if !allow_shell
        && child_tools.iter().any(|t| {
            matches!(
                t.to_ascii_lowercase().as_str(),
                "bash" | "sh" | "run_command"
            )
        })
    {
        return false;
    }
    if child_tools.is_empty() || parent_tools.iter().any(|t| t == "*") {
        return true;
    }
    child_tools
        .iter()
        .all(|ct| parent_tools.iter().any(|pt| pt.eq_ignore_ascii_case(ct)))
}

fn extract_parent_context(
    trace: &Value,
    worker_id: &str,
    agent_id: &str,
) -> Result<ParentExpandContext> {
    let nodes = trace
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::internal("trace missing nodes array"))?;
    for nv in nodes {
        let Some(ws) = nv.get("workers").and_then(Value::as_array) else {
            continue;
        };
        for wn in ws {
            let wid = wn.pointer("/worker/meta/id").and_then(Value::as_str);
            if wid != Some(worker_id) {
                continue;
            }
            let rem_quota: Quota = wn
                .pointer("/worker/spec/remaining_quota")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let parent_perms: PermissionSet = wn
                .pointer("/worker/spec/permissions")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let mut backend_ref = "qoder".to_owned();
            let mut model: Option<String> = None;
            let mut reasoning_effort: Option<String> = None;
            let mut session_mode = SessionMode::default();
            let mut host_tools: Vec<String> = Vec::new();
            let mut write_paths: Vec<String> = Vec::new();
            if let Some(ags) = wn.get("agents").and_then(Value::as_array) {
                for a in ags {
                    if a.pointer("/meta/id").and_then(Value::as_str) == Some(agent_id) {
                        if let Some(b) = a.pointer("/spec/backend_ref").and_then(Value::as_str) {
                            backend_ref = b.to_owned();
                        }
                        model = a
                            .pointer("/spec/model")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        reasoning_effort = a
                            .pointer("/spec/reasoning_effort")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        session_mode = a
                            .pointer("/spec/session_mode")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        host_tools = a
                            .pointer("/spec/host_tools")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        write_paths = a
                            .pointer("/spec/write_paths")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                    }
                }
            }
            return Ok(ParentExpandContext {
                rem_quota,
                parent_perms,
                backend_ref,
                model,
                reasoning_effort,
                session_mode,
                host_tools,
                write_paths,
            });
        }
    }
    Err(Error::not_found(format!(
        "parent worker `{worker_id}` not found in run trace"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_reply_preserves_text_and_distinguishes_json_strings() {
        for text in ["hub-ready", "  原文\r\n第二行\n", ""] {
            assert!(matches!(service_reply(text.as_bytes()), Ok(ToolReply::Text(s)) if s == text));
        }
        assert!(
            matches!(service_reply(br#""hub-ready""#), Ok(ToolReply::Json(v)) if v == "hub-ready")
        );
        assert!(service_reply(&[0xff]).is_err());
    }
}
