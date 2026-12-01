//! Container-scoped Pod MCP server (`agentgenome agent-mcp`) & CLI bridge (`agentgenome agent-tool`).
//!
//! Mounted automatically into `qodercli`, `claude`, `codex`, and `pi` containers via downward
//! `ToolMcpMount` IR:
//! - Dynamically exposes ONLY the tools listed in the container's `granted_tools`.
//! - Uses pluggable `WorkspaceMaterializer` so LLMs pass workspace-relative `output_files`
//!   (e.g. `{"package_archive": "out/pkg.tar.gz"}`) while `CoreApi` receives strict SHA256 `ArtifactRef`s.

use crate::core::client::CoreClient;
use crate::core::controller::LocalWorktreeMaterializer;
use crate::core::protocol::entities::{JoinRule, WorkerTemplate};
use crate::core::protocol::model::ArtifactRef;
use crate::core::protocol::ports::WorkspaceMaterializer;
use crate::core::protocol::primitives::{MentionTarget, SignalImpact};
use crate::core::protocol::{Error, Result};
use crate::core::tools::{AgentToolCall, AgentToolOutput};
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
        self.granted_tools.contains("*") || self.granted_tools.contains(tool_name)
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
            match execute_container_tool(env, materializer, name, &args).await {
                Ok(out) => {
                    let val = serde_json::to_value(&out).unwrap_or_else(|_| json!({}));
                    Ok(json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                        }],
                        "structuredContent": val,
                        "isError": false
                    }))
                }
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
    all_pod_tool_schemas()
        .into_iter()
        .filter(|schema| {
            schema
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| env.allows(n))
        })
        .collect()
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
            "description": "Decompose current task into child Worker Pods within remaining conserved Quota.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "children": { "type": "array", "items": { "type": "object" } },
                    "join_rule": { "description": "`\"all\"` or `{\"any\": k}`" }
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

pub async fn execute_container_tool(
    env: &AgentPodEnv,
    materializer: &dyn WorkspaceMaterializer,
    tool_name: &str,
    args: &Value,
) -> Result<AgentToolOutput> {
    if !env.allows(tool_name) {
        return Err(Error::unauthorized(format!(
            "tool `{tool_name}` is not in this container's granted_tools"
        )));
    }
    let client = CoreClient::new(&env.endpoint, &env.token, Duration::from_secs(15))?;

    let call = match tool_name {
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
                .unwrap_or(true);

            let mut outputs: BTreeMap<String, ArtifactRef> = args
                .get("outputs")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();

            if let Some(files_map) = args.get("output_files").and_then(Value::as_object) {
                // Materialize outputs from `source_branch` worktree if merging from a peer branch,
                // falling back to current container worktree.
                let source_wt = resolve_source_worktree(&env.worktree, &source_branch);
                for (out_key, rel_val) in files_map {
                    let rel_path = rel_val.as_str().ok_or_else(|| {
                        Error::invalid(format!("output_files.`{out_key}` must be a string path"))
                    })?;
                    let (bytes, media) = materializer
                        .read_output(&source_wt, rel_path)
                        .or_else(|_| materializer.read_output(&env.worktree, rel_path))?;
                    let art = client.put_artifact(&bytes, &media).await?;
                    outputs.insert(out_key.clone(), art);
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
            let children_val = args
                .get("children")
                .cloned()
                .ok_or_else(|| Error::invalid("missing `children`"))?;
            let children: Vec<WorkerTemplate> = serde_json::from_value(children_val)
                .map_err(|e| Error::invalid(format!("invalid `children`: {e}")))?;
            let join_rule: JoinRule = args
                .get("join_rule")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(JoinRule::All);
            AgentToolCall::Expand {
                children,
                join_rule,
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
            if let Some(rel_path) = args.get("file_path").and_then(Value::as_str) {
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

    client.call_agent_tool(&call).await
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
