//! Standard JSON-RPC 2.0 MCP `stdio` server (`agentgenome mcp`):
//! Activated by `/agentgenome` inside Qoder, Claude Code, Codex, or Pi.
//! Exposes orthogonal `Package`, `Run`, and `Artifact` operations bound to `RuntimeProfile`.

use super::daemon::{ensure_daemon, resolve_home};
use super::packages::{
    RuntimeProfile, export_run_outputs, install_package_from_path, install_package_from_run,
    installed_packages, resolve_package_ref,
};
use crate::core::protocol::entities::{DesiredRunState, WorkloadKind};
use crate::core::protocol::{Error, Result};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "agentgenome";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub async fn run_mcp_stdio(explicit_data_dir: Option<&Path>) -> Result<()> {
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
        if let Some(resp) = handle_rpc_message(&msg, explicit_data_dir).await {
            let mut encoded = serde_json::to_string(&resp)
                .map_err(|e| Error::internal(format!("encode mcp response: {e}")))?;
            encoded.push('\n');
            stdout.write_all(encoded.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

pub async fn handle_rpc_message(msg: &Value, explicit_data_dir: Option<&Path>) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str)?;
    let id = msg.get("id")?.clone();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION
            },
            "instructions": "AgentGenome MCP server (`Package` · `Run` · `Artifact`). Call `ag_connect` first to discover installed SOP packages, active Runs, and online Daemon services, `ag_channel` to message or approve nodes/services, and `ag_get_run_trace` for compact `ControlBrief` status."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match dispatch_tool(name, &args, explicit_data_dir).await {
                Ok(payload) => {
                    let text = if matches!(name, "ag_connect" | "ag_get_run_trace" | "ag_channel") {
                        serde_json::to_string(&payload).unwrap_or_default()
                    } else {
                        serde_json::to_string_pretty(&payload).unwrap_or_default()
                    };
                    Ok(
                        json!({"content":[{"type":"text","text":text}],"structuredContent":payload,"isError":false}),
                    )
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

fn tool_definitions() -> Value {
    json!([
        {
            "name": "ag_connect",
            "description": "Connect to the local AgentGenome server (auto-starting ~/.agentgenome if not running). Returns endpoint, /trace/live URL, host runtime profile, installed SOP packages, and recent Runs.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "ag_compile_package",
            "description": "Statically validate an SOP package (by installed name in ~/.agentgenome/packages/<name> or local directory path) across all 6 zero-token compiler gates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "package": { "type": "string", "description": "Installed package name (e.g. `release-guard`) or path to SOP directory" },
                    "pkg_dir": { "type": "string", "description": "Alias of `package` for directory path" },
                    "backend": { "type": "string", "description": "Optional backend override (qoder, claude, codex, pi)" },
                    "model": { "type": "string", "description": "Optional model override" },
                    "reasoning_effort": { "type": "string", "description": "Optional reasoning effort level (e.g. low, medium, high, xhigh, ultra)" }
                }
            }
        },
        {
            "name": "ag_install_package",
            "description": "Validate and register an SOP package into ~/.agentgenome/packages/<name> so it can be invoked by name across future sessions. Accepts either `source_path` (directory or .tar.gz) or `from_run_id` (e.g. a completed `create-sop` Run).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_path": { "type": "string", "description": "Local SOP directory or .tar.gz archive path" },
                    "from_run_id": { "type": "string", "description": "Completed Run ID producing a package archive output" },
                    "output_key": { "type": "string", "description": "Run output key containing the .tar.gz archive (default: `package_archive`)" }
                }
            }
        },
        {
            "name": "ag_draft_package",
            "description": "Instantiate a Package (by installed name or local directory path; defaults to `create-sop`) as a zero-token `not_applied` Draft Run and return its /trace/live SVG preview URL.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "package": { "type": "string", "description": "Installed package name or local SOP directory (defaults to `create-sop`)" },
                    "pkg_dir": { "type": "string", "description": "Alias of `package`" },
                    "backend": { "type": "string" },
                    "model": { "type": "string" },
                    "reasoning_effort": { "type": "string" }
                }
            }
        },
        {
            "name": "ag_apply_run",
            "description": "Bind concrete input files as SHA256 artifacts and transition a Draft Run to `running` via optimistic CAS.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "inputs": {
                        "type": "object",
                        "description": "Map of declared input key -> local file path",
                        "additionalProperties": { "type": "string" }
                    }
                },
                "required": ["run_id"]
            }
        },
        {
            "name": "ag_get_run_trace",
            "description": "Read compact progress, native usage, target IDs and pending gates. Use full_trace only for detailed debugging.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "full_trace": { "type": "boolean", "default": false }
                },
                "required": ["run_id"], "additionalProperties": false
            }
        },
        {
            "name": "ag_channel",
            "description": "Send to one resumable node/agent or registered service. Use a stable msg_id per operation. Approve only after explicit confirmation with node_id and its expected_revision.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "msg_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["send","approve"] },
                    "node_id": { "type": "string" },
                    "agent_id": { "type": "string" },
                    "expected_revision": { "type": "integer" },
                    "payload": {},
                    "kind": { "type": "string" },
                    "mode": { "type": "string" }
                },
                "required": ["run_id","action","msg_id"], "additionalProperties": false
            }
        },
        {
            "name": "ag_approve_gate",
            "description": "Approve a paused human `startGate` on a stage Node ONLY after explicit user confirmation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "node_id": { "type": "string" }
                },
                "required": ["run_id", "node_id"]
            }
        },
        {
            "name": "ag_export_outputs",
            "description": "Download and materialize verified `Run.status.outputs` artifacts from the server into `out_dir`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "run_id": { "type": "string" },
                    "out_dir": { "type": "string", "description": "Target directory where verified output files will be written" }
                },
                "required": ["run_id", "out_dir"]
            }
        }
    ])
}

fn package_arg(args: &Value) -> Option<&str> {
    args.get("package")
        .and_then(Value::as_str)
        .or_else(|| args.get("pkg_dir").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

async fn dispatch_tool(
    name: &str,
    args: &Value,
    explicit_data_dir: Option<&Path>,
) -> Result<Value> {
    let home = resolve_home(explicit_data_dir)?;
    let profile = RuntimeProfile::load(&home);

    if name == "ag_compile_package" {
        let pkg_ref = package_arg(args).ok_or_else(|| Error::invalid("missing `package`"))?;
        let pkg_path = resolve_package_ref(&home, Some(pkg_ref))?;
        let backend = args.get("backend").and_then(Value::as_str);
        let model = args.get("model").and_then(Value::as_str);
        let effort = args
            .get("reasoning_effort")
            .or_else(|| args.get("reasoningEffort"))
            .and_then(Value::as_str);
        let pkg = super::packages::compile_with_profile_and_effort(
            &pkg_path, backend, model, effort, &profile,
        )?;
        return Ok(json!({
            "ok": true,
            "name": pkg.name,
            "version": pkg.version,
            "backend": pkg.backend,
            "model": pkg.model,
            "reasoning_effort": pkg.reasoning_effort,
            "has_pinned_runtime": pkg.has_pinned_runtime,
            "declared_inputs": pkg.declared_inputs,
            "nodes": pkg.graph.nodes.len(),
            "mounts": pkg.blobs.len()
        }));
    }

    if name == "ag_install_package"
        && let Some(src) = args
            .get("source_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let installed = install_package_from_path(&home, Path::new(src), &profile)?;
        return Ok(json!({
            "ok": true,
            "package": installed
        }));
    }

    let daemon = ensure_daemon(explicit_data_dir).await?;
    let ep = daemon.record.endpoint.as_str();

    match name {
        "ag_connect" => {
            let mut installed = installed_packages(&home, &profile)?;
            installed.sort_by_key(|p| p.namespace != "system");
            let mut packages = Vec::new();
            if !installed.iter().any(|p| p.name == "create-sop") {
                let builtin = crate::core::protocol::yaml_lite::parse_yaml_doc(include_str!(
                    "../../../examples/create-sop/genome.yaml"
                ))?;
                let ns = builtin["metadata"]["namespace"]
                    .as_str()
                    .unwrap_or("system");
                packages.push(json!({"name":"create-sop","namespace":ns,"version":builtin["metadata"]["version"],"has_pinned_runtime":builtin["spec"]["runtime"]["requireExactModel"]}));
            }
            for p in installed.into_iter().take(12 - packages.len()) {
                packages.push(json!({"name":p.name,"namespace":p.namespace,"version":p.version,"has_pinned_runtime":p.has_pinned_runtime}));
            }
            let mut runs = daemon.client.list_runs().await?;
            runs.sort_by_key(|r| {
                r.status.phase.is_terminal() || r.spec.desired != DesiredRunState::Running
            });
            let services: Vec<Value> = runs
                .iter()
                .filter(|r| {
                    r.spec.workload_kind == WorkloadKind::Daemon
                        && r.spec.desired == DesiredRunState::Running
                        && !r.status.phase.is_terminal()
                })
                .map(|r| {
                    json!({
                        "run_id": r.meta.id,
                        "name": r.spec.graph_name,
                        "phase": r.status.phase,
                        "endpoint": r.spec.policy.endpoint,
                        "view_url": format!("{ep}/trace/live?run={}", r.meta.id)
                    })
                })
                .collect();
            let recent: Vec<Value> = runs
                .iter()
                .take(6)
                .map(|r| {
                    json!({
                        "run_id": r.meta.id,
                        "name": r.spec.graph_name,
                        "workload_kind":r.spec.workload_kind,
                        "phase": r.status.phase,
                        "desired": r.spec.desired,
                        "view_url": format!("{ep}/trace/live?run={}", r.meta.id)
                    })
                })
                .collect();
            Ok(json!({
                "ok": true,
                "endpoint": ep,
                "trace_live_url": format!("{ep}/trace/live"),
                "auto_started": daemon.auto_started,
                "daemon_pid": daemon.record.pid,
                "runtime": profile,
                "packages": packages,
                "services": services,
                "recent_runs": recent
            }))
        }
        "ag_install_package" => {
            let from_run = args
                .get("from_run_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::invalid("provide either `source_path` or `from_run_id`"))?;
            let out_key = args.get("output_key").and_then(Value::as_str);
            let installed =
                install_package_from_run(&home, &daemon.client, from_run, out_key, &profile)
                    .await?;
            Ok(json!({
                "ok": true,
                "package": installed
            }))
        }
        "ag_draft_package" => {
            let pkg_path = resolve_package_ref(&home, package_arg(args))?;
            let backend = args.get("backend").and_then(Value::as_str);
            let model = args.get("model").and_then(Value::as_str);
            let effort = args
                .get("reasoning_effort")
                .or_else(|| args.get("reasoningEffort"))
                .and_then(Value::as_str);
            let pkg = super::packages::compile_with_profile_and_effort(
                &pkg_path, backend, model, effort, &profile,
            )?;
            for (_, bytes) in &pkg.blobs {
                daemon
                    .client
                    .put_artifact(bytes, "application/octet-stream")
                    .await?;
            }
            let mut seed_inputs = BTreeMap::new();
            for inp_key in &pkg.declared_inputs {
                let placeholder = format!("draft_placeholder:{inp_key}");
                let art = daemon
                    .client
                    .put_artifact(placeholder.as_bytes(), "text/plain")
                    .await?;
                seed_inputs.insert(inp_key.clone(), art);
            }
            let req_id = format!("mcp-draft-{}-{}", pkg.name, uuid::Uuid::new_v4().simple());
            let run = daemon
                .client
                .submit_workload(
                    crate::core::server::CreateRunRequest {
                        graph: pkg.graph,
                        inputs: seed_inputs,
                        draft: true,
                        request_id: req_id,
                    },
                    crate::core::protocol::entities::WorkloadKind::Run,
                    super::packages::policy(&pkg_path)?,
                )
                .await?;
            Ok(json!({
                "ok": true,
                "package": pkg.name,
                "run_id": run.meta.id,
                "status": "not_applied",
                "backend": pkg.backend,
                "model": pkg.model,
                "declared_inputs": pkg.declared_inputs,
                "view_url": format!("{ep}/trace/live?run={}", run.meta.id)
            }))
        }
        "ag_apply_run" => {
            let run_id = args
                .get("run_id")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `run_id`"))?;
            let mut uploaded = BTreeMap::new();
            if let Some(inp_obj) = args.get("inputs").and_then(Value::as_object) {
                for (k, v) in inp_obj {
                    let file_path = v.as_str().ok_or_else(|| {
                        Error::invalid(format!("input `{k}` must be a file path"))
                    })?;
                    let bytes = std::fs::read(file_path)?;
                    let art = daemon
                        .client
                        .put_artifact(&bytes, "application/octet-stream")
                        .await?;
                    uploaded.insert(k.clone(), art);
                }
            }
            let cur = daemon.client.get_run(run_id).await?;
            super::prepare_apply(&daemon.client, &cur, &mut uploaded).await?;
            let opt_inputs = if uploaded.is_empty() {
                None
            } else {
                Some(uploaded)
            };
            let updated = daemon
                .client
                .set_run_desired_with_inputs(
                    run_id,
                    DesiredRunState::Running,
                    opt_inputs,
                    cur.meta.revision,
                )
                .await?;
            Ok(json!({
                "ok": true,
                "run_id": updated.meta.id,
                "revision": updated.meta.revision,
                "desired": "running",
                "view_url": format!("{ep}/trace/live?run={}", updated.meta.id)
            }))
        }
        "ag_channel" => {
            let mut msg = args.clone();
            let id = msg
                .as_object_mut()
                .and_then(|m| m.remove("run_id"))
                .ok_or_else(|| Error::invalid("missing run_id"))?;
            daemon
                .client
                .teacher(
                    id.as_str()
                        .ok_or_else(|| Error::invalid("invalid run_id"))?,
                    Some(&msg),
                )
                .await
        }
        "ag_get_run_trace" => {
            let run_id = args
                .get("run_id")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `run_id`"))?;
            if args["full_trace"] != true {
                return daemon.client.teacher(run_id, None).await;
            }
            let trace_json = daemon.client.get_run_trace(run_id).await?;
            Ok(json!({
                "ok": true,
                "run_id": run_id,
                "view_url": format!("{ep}/trace/live?run={run_id}"),
                "trace": trace_json
            }))
        }
        "ag_approve_gate" => {
            let run_id = args
                .get("run_id")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `run_id`"))?;
            let node_id = args
                .get("node_id")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `node_id`"))?;
            // Legacy approval must remain usable beyond the compact gate window.
            let brief = daemon.client.get_run_trace(run_id).await?;
            let expected = brief["pending_gates"]
                .as_array()
                .and_then(|g| g.iter().find(|n| n["node_id"] == node_id))
                .and_then(|n| n["revision"].as_u64())
                .ok_or_else(|| Error::invalid("gate not pending"))?;
            daemon.client.teacher(run_id,Some(&json!({"action":"approve","msg_id":uuid::Uuid::new_v4().to_string(),"node_id":node_id,"expected_revision":expected}))).await
        }
        "ag_export_outputs" => {
            let run_id = args
                .get("run_id")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `run_id`"))?;
            let out_dir = args
                .get("out_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::invalid("missing `out_dir`"))?;
            let exported = export_run_outputs(&daemon.client, run_id, Path::new(out_dir)).await?;
            Ok(json!({
                "ok": true,
                "run_id": run_id,
                "outputs": exported
            }))
        }
        other => Err(Error::invalid(format!("unknown tool `{other}`"))),
    }
}
