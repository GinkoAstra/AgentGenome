//! Thin CLI shell: `/agentgenome` installer, auto-start daemon, MCP stdio bridge,
//! package compiler, draft preview, apply, and `Teacher` launcher.

pub mod agent_mcp;
pub mod bootstrap;
mod build;
pub mod daemon;
pub mod install;
pub mod mcp;
pub mod packages;

use crate::core::client::CoreClient;
use crate::core::protocol::entities::{DesiredRunState, WorkloadKind};
use crate::core::server::CreateRunRequest;
use crate::teacher::TeacherDaemon;
use bootstrap::BootstrapConfig;
use packages::{
    RuntimeProfile, compile_with_profile_and_effort, export_run_outputs, install_package_from_path,
    install_package_from_run, list_packages, resolve_package_ref,
};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn run(argv: &[String]) -> i32 {
    let cmd = argv.first().map(String::as_str).unwrap_or("--help");
    match cmd {
        "--version" | "-V" | "version" => {
            println!("agentgenome {VERSION}");
            0
        }
        "--help" | "-h" | "help" => {
            print_usage();
            0
        }
        "install" => run_install(&argv[1..]),
        "uninstall" => run_uninstall(&argv[1..]),
        "up" | "start" => run_up(&argv[1..]),
        "stop" => run_stop(&argv[1..]),
        "mcp" => run_mcp(&argv[1..]),
        "agent-mcp" => run_agent_mcp(),
        "agent-tool" => run_agent_tool(&argv[1..]),
        "serve" => run_serve(&argv[1..]),
        "agentd" | "volume" | "daemon" | "gates" => match run_local(cmd, &argv[1..]) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{cmd}: {e}");
                1
            }
        },
        "health" => run_health(&argv[1..]),
        "packages" => run_packages(&argv[1..]),
        "package-install" => run_package_install(&argv[1..]),
        "build" => match build::run(&argv[1..]) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("build: {e}");
                1
            }
        },
        "compile" => run_compile(&argv[1..]),
        "draft" => run_draft(&argv[1..]),
        "apply" => run_apply(&argv[1..]),
        "export" => run_export(&argv[1..]),
        "teacher-prepare" => run_teacher_prepare(&argv[1..]),
        other => {
            eprintln!("agentgenome: unknown command `{other}` (try `agentgenome --help`)");
            2
        }
    }
}

fn print_usage() {
    println!(
        "agentgenome {VERSION}\n\
         usage:\n  \
           agentgenome install|uninstall --client agy|gemini|codex|qoder|claude --mcp-only\n  \
           agentgenome install [--client qoder|claude|codex|pi|all] [--config-root DIR] [--data-dir DIR]\n  \
           agentgenome uninstall [--client qoder|claude|codex|pi|all] [--config-root DIR]\n  \
           agentgenome up [--data-dir DIR]\n  \
           agentgenome stop [--data-dir DIR]\n  \
           agentgenome mcp [--data-dir DIR]\n  \
           agentgenome agentd serve|ps|images [--data-dir DIR] [--index-prefix INDEX] [--tag TAG]\n  \
           agentgenome daemon apply PKG [--volume NAME] [--service-endpoint URL] | daemon ls | daemon stop ID\n  \
           agentgenome gates RUN_ID [--approve NODE_ID]\n  \
           agentgenome volume bind NAME DIR [--mode ro|rw] | volume ls\n  \
           agentgenome serve [--data-dir DIR] [--bind ADDR] [--token TOKEN]\n  \
           agentgenome health [--endpoint URL]\n  \
           agentgenome packages [--data-dir DIR]\n  \
           agentgenome package-install [<DIR_OR_TAR> | --from-run RUN_ID] [--output-key KEY] [--data-dir DIR]\n  \
           agentgenome build <PKG_DIR> [-o|--out <ARCHIVE.tar.gz>] [--data-dir DIR]\n  \
           agentgenome compile [<PKG_NAME_OR_DIR>] [--json] [--backend B] [--model M] [--reasoning-effort E] [--data-dir DIR]\n  \
           agentgenome draft [<PKG_NAME_OR_DIR>] [--endpoint URL] [--token TOKEN] [--backend B] [--model M] [--reasoning-effort E]\n  \
           agentgenome apply <RUN_ID> [--endpoint URL] [--token TOKEN] [--input KEY=FILE ...]\n  \
           agentgenome export <RUN_ID> --out <DIR> [--endpoint URL] [--token TOKEN]\n  \
           agentgenome teacher-prepare --endpoint URL --token TOKEN [--workspace DIR]"
    );
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

fn positional_first(args: &[String]) -> Option<&str> {
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a.starts_with("--") || a == "-o" {
            skip = a != "--json";
            continue;
        }
        return Some(a.as_str());
    }
    None
}

fn build_runtime() -> Option<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .ok()
}

fn run_packages(args: &[String]) -> i32 {
    let explicit_data_dir = flag_value(args, "--data-dir").map(Path::new);
    let Ok(home) = daemon::resolve_home(explicit_data_dir) else {
        return 1;
    };
    let profile = RuntimeProfile::load(&home);
    match list_packages(&home, &profile) {
        Ok(items) => {
            for p in items {
                println!(
                    "{}\tv{}\tinputs={:?}\toutputs={:?}\t{}",
                    p.name, p.version, p.declared_inputs, p.declared_outputs, p.pkg_dir
                );
            }
            0
        }
        Err(e) => {
            eprintln!("list packages failed: {e}");
            1
        }
    }
}

fn run_package_install(args: &[String]) -> i32 {
    let explicit_data_dir = flag_value(args, "--data-dir").map(PathBuf::from);
    let explicit_ep = flag_value(args, "--endpoint");
    let explicit_tok = flag_value(args, "--token");
    let from_run = flag_value(args, "--from-run");
    let out_key = flag_value(args, "--output-key");
    let Ok(home) = daemon::resolve_home(explicit_data_dir.as_deref()) else {
        return 1;
    };
    let profile = RuntimeProfile::load(&home);

    if let Some(src) = positional_first(args) {
        return match install_package_from_path(&home, Path::new(src), &profile) {
            Ok(p) => {
                println!(
                    "installed package `{}` v{} -> {}",
                    p.name, p.version, p.pkg_dir
                );
                0
            }
            Err(e) => {
                eprintln!("package-install failed: {e}");
                1
            }
        };
    }

    let Some(run_id) = from_run else {
        eprintln!(
            "usage: agentgenome package-install [<DIR_OR_TAR> | --from-run RUN_ID] [--output-key KEY]"
        );
        return 2;
    };
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        let client =
            match resolve_cli_client(explicit_ep, explicit_tok, explicit_data_dir.as_deref()).await
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("connect failed: {e}");
                    return 1;
                }
            };
        match install_package_from_run(&home, &client, run_id, out_key, &profile).await {
            Ok(p) => {
                println!(
                    "installed package `{}` v{} -> {}",
                    p.name, p.version, p.pkg_dir
                );
                0
            }
            Err(e) => {
                eprintln!("package-install failed: {e}");
                1
            }
        }
    })
}

fn run_compile(args: &[String]) -> i32 {
    let explicit_data_dir = flag_value(args, "--data-dir").map(Path::new);
    let Ok(home) = daemon::resolve_home(explicit_data_dir) else {
        return 1;
    };
    let pkg_path = match resolve_package_ref(&home, positional_first(args)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("resolve package failed: {e}");
            return 1;
        }
    };
    let profile = RuntimeProfile::load(&home);
    let backend = flag_value(args, "--backend");
    let model = flag_value(args, "--model");
    let effort = flag_value(args, "--reasoning-effort");
    match compile_with_profile_and_effort(&pkg_path, backend, model, effort, &profile) {
        Ok(pkg) if args.iter().any(|a| a == "--json") => {
            use crate::core::protocol::image::EntrySpec;
            use serde_json::json;

            // Expose resolved bindings without serializing prompts, argv or blob contents.
            let nodes: Vec<_> = pkg
                .graph
                .nodes
                .iter()
                .map(|node| {
                    json!({
                        "id": node.name,
                        "gate": node.start_gate.is_some(),
                        "verifier": node.contract.verifier,
                        "required_outputs": node.contract.required_outputs,
                    })
                })
                .collect();
            let agents: Vec<_> = pkg.graph.images.iter().map(|bound| {
                let image = &bound.image;
                let mounts = pkg.graph.nodes.iter().filter(|n| n.name == bound.node)
                    .flat_map(|n| &n.workers).filter(|w| w.local_id == bound.worker)
                    .flat_map(|w| &w.mounts).collect::<Vec<_>>();
                let templates: Vec<_> = mounts.iter()
                    .filter(|(path, _)| path.starts_with(".genome/templates/"))
                    .map(|(_, a)| &a.sha256).collect();
                let kind = match &image.entry {
                    EntrySpec::Llm { .. } => "llm",
                    EntrySpec::Script { .. } => "script",
                };
                let mut scripts: Vec<_> = mounts.into_iter()
                    .filter(|(path, _)| !path.starts_with(".genome/templates/"))
                    .map(|(path, artifact)| json!({"path": path, "sha256": artifact.sha256, "layer": null}))
                    .collect();
                for digest in &image.layers {
                    let layer = &pkg.graph.layers[digest];
                    for (rel, artifact) in &layer.resources {
                        let path = format!(".genome/layers/{}/{rel}", layer.name);
                        scripts.push(json!({"path": path, "sha256": artifact.sha256, "layer": layer.name}));
                    }
                }
                json!({
                    "node": bound.node, "worker": bound.worker,
                    "name": image.name, "index": image.index, "kind": kind,
                    "scripts": scripts,"templates":templates, "inputs": image.inputs, "outputs": image.outputs,
                })
            }).collect();
            println!(
                "{}",
                json!({
                    "name": pkg.name, "version": pkg.version, "nodes": nodes, "agents": agents,
                    "output_bindings": pkg.graph.output_bindings,
                })
            );
            0
        }
        Ok(pkg) => {
            println!(
                "compiled `{}` v{} (backend={}, model={}, effort={}, nodes={}, mounts={})",
                pkg.name,
                pkg.version,
                pkg.backend,
                pkg.model,
                pkg.reasoning_effort.as_deref().unwrap_or("-"),
                pkg.graph.nodes.len(),
                pkg.blobs.len()
            );
            0
        }
        Err(e) => {
            eprintln!("compile failed: {e}");
            1
        }
    }
}

fn run_install(args: &[String]) -> i32 {
    let client = flag_value(args, "--client");
    let cfg_root = flag_value(args, "--config-root").map(Path::new);
    let data_dir = flag_value(args, "--data-dir").map(Path::new);
    match if args.iter().any(|x| x == "--mcp-only") {
        if args.iter().filter(|x| x.as_str() == "--client").count() != 1 {
            eprintln!("--mcp-only requires exactly one --client");
            return 1;
        }
        install::mcp_only(client, cfg_root, data_dir, false)
    } else {
        install::run_install_cmd(client, cfg_root, data_dir)
    } {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("install failed: {e}");
            1
        }
    }
}

fn run_uninstall(args: &[String]) -> i32 {
    let client = flag_value(args, "--client");
    let cfg_root = flag_value(args, "--config-root").map(Path::new);
    match if args.iter().any(|x| x == "--mcp-only") {
        if args.iter().filter(|x| x.as_str() == "--client").count() != 1 {
            eprintln!("--mcp-only requires exactly one --client");
            return 1;
        }
        install::mcp_only(client, cfg_root, None, true)
    } else {
        install::run_uninstall_cmd(client, cfg_root)
    } {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("uninstall failed: {e}");
            1
        }
    }
}

fn run_up(args: &[String]) -> i32 {
    let data_dir = flag_value(args, "--data-dir").map(PathBuf::from);
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        match daemon::ensure_daemon(data_dir.as_deref()).await {
            Ok(d) => {
                let mode = if d.auto_started {
                    "started"
                } else {
                    "connected"
                };
                println!(
                    "daemon {mode}: pid={} endpoint={} trace={}/trace/live",
                    d.record.pid, d.record.endpoint, d.record.endpoint
                );
                0
            }
            Err(e) => {
                eprintln!("daemon startup failed: {e}");
                1
            }
        }
    })
}

fn run_stop(args: &[String]) -> i32 {
    let data_dir = flag_value(args, "--data-dir").map(PathBuf::from);
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        match daemon::stop_daemon(data_dir.as_deref()).await {
            Ok(true) => {
                println!("daemon stopped");
                0
            }
            Ok(false) => {
                println!("daemon not running");
                0
            }
            Err(e) => {
                eprintln!("stop failed: {e}");
                1
            }
        }
    })
}

fn run_mcp(args: &[String]) -> i32 {
    let data_dir = flag_value(args, "--data-dir").map(PathBuf::from);
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        match mcp::run_mcp_stdio(data_dir.as_deref()).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("mcp server error: {e}");
                1
            }
        }
    })
}

fn run_agent_mcp() -> i32 {
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        match agent_mcp::run_agent_mcp_stdio().await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("agent-mcp error: {e}");
                1
            }
        }
    })
}

fn run_agent_tool(args: &[String]) -> i32 {
    let Some(tool_name) = args.first().map(String::as_str) else {
        eprintln!("usage: agentgenome agent-tool <TOOL_NAME> [JSON_ARGS]");
        return 2;
    };
    let parsed_args: serde_json::Value = match args.get(1) {
        Some(raw) => match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("invalid JSON_ARGS: {e}");
                return 2;
            }
        },
        None => serde_json::json!({}),
    };
    let env = match agent_mcp::AgentPodEnv::from_process_env() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("agent-tool env error: {e}");
            return 1;
        }
    };
    let Some(rt) = build_runtime() else {
        return 1;
    };
    let mat = crate::core::controller::LocalWorktreeMaterializer;
    rt.block_on(async move {
        match agent_mcp::execute_container_tool(&env, &mat, tool_name, &parsed_args).await {
            Ok(out) => {
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                0
            }
            Err(e) => {
                eprintln!("agent-tool failed: {e}");
                1
            }
        }
    })
}

async fn resolve_cli_client(
    explicit_ep: Option<&str>,
    explicit_tok: Option<&str>,
    explicit_data_dir: Option<&Path>,
) -> std::result::Result<CoreClient, String> {
    if let Some(ep) = explicit_ep {
        let tok = explicit_tok.unwrap_or("dev-token");
        return CoreClient::new(ep, tok, Duration::from_secs(15)).map_err(|e| e.to_string());
    }
    daemon::ensure_daemon(explicit_data_dir)
        .await
        .map(|d| d.client)
        .map_err(|e| e.to_string())
}

fn run_draft(args: &[String]) -> i32 {
    let explicit_ep = flag_value(args, "--endpoint");
    let explicit_tok = flag_value(args, "--token");
    let explicit_data_dir = flag_value(args, "--data-dir").map(PathBuf::from);
    let backend = flag_value(args, "--backend");
    let model = flag_value(args, "--model");
    let effort = flag_value(args, "--reasoning-effort");
    let Ok(home) = daemon::resolve_home(explicit_data_dir.as_deref()) else {
        return 1;
    };
    let profile = RuntimeProfile::load(&home);
    let pkg_path = match resolve_package_ref(&home, positional_first(args)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("resolve package failed: {e}");
            return 1;
        }
    };
    let pkg = match compile_with_profile_and_effort(&pkg_path, backend, model, effort, &profile) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("compile failed: {e}");
            return 1;
        }
    };
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        let client =
            match resolve_cli_client(explicit_ep, explicit_tok, explicit_data_dir.as_deref()).await
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("connect failed: {e}");
                    return 1;
                }
            };
        for (_, bytes) in &pkg.blobs {
            if let Err(e) = client.put_artifact(bytes, "application/octet-stream").await {
                eprintln!("upload mount blob failed: {e}");
                return 1;
            }
        }
        let mut seed_inputs = BTreeMap::new();
        for inp_key in &pkg.declared_inputs {
            let placeholder = format!("draft_placeholder:{inp_key}");
            match client
                .put_artifact(placeholder.as_bytes(), "text/plain")
                .await
            {
                Ok(art) => {
                    seed_inputs.insert(inp_key.as_str().to_owned(), art);
                }
                Err(e) => {
                    eprintln!("upload draft placeholder failed: {e}");
                    return 1;
                }
            }
        }
        let req_id = format!("draft-{}-{}", pkg.name, uuid::Uuid::new_v4().simple());
        let policy = match packages::policy(&pkg_path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        match client
            .submit_workload(
                CreateRunRequest {
                    graph: pkg.graph,
                    inputs: seed_inputs,
                    draft: true,
                    request_id: req_id,
                },
                WorkloadKind::Run,
                policy,
            )
            .await
        {
            Ok(run) => {
                println!(
                    "draft registered: run_id={} status=not_applied view={}/trace/live?run={}",
                    run.meta.id,
                    client.endpoint(),
                    run.meta.id
                );
                0
            }
            Err(e) => {
                eprintln!("register draft failed: {e}");
                1
            }
        }
    })
}

fn run_apply(args: &[String]) -> i32 {
    let Some(run_id) = positional_first(args) else {
        eprintln!(
            "usage: agentgenome apply <RUN_ID> [--endpoint URL] [--token TOKEN] [--input KEY=FILE ...]"
        );
        return 2;
    };
    let explicit_ep = flag_value(args, "--endpoint");
    let explicit_tok = flag_value(args, "--token");
    let explicit_data_dir = flag_value(args, "--data-dir").map(PathBuf::from);
    let mut input_files: Vec<(String, PathBuf)> = Vec::new();
    for pair in args.windows(2).filter(|w| w[0] == "--input") {
        let Some((k, p)) = pair[1].split_once('=') else {
            eprintln!("invalid --input `{}` (expected KEY=FILE)", pair[1]);
            return 2;
        };
        input_files.push((k.to_owned(), PathBuf::from(p)));
    }
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        let client =
            match resolve_cli_client(explicit_ep, explicit_tok, explicit_data_dir.as_deref()).await
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("connect failed: {e}");
                    return 1;
                }
            };
        let mut uploaded = BTreeMap::new();
        for (k, path) in input_files {
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("read input `{}` failed: {e}", path.display());
                    return 1;
                }
            };
            match client
                .put_artifact(&bytes, "application/octet-stream")
                .await
            {
                Ok(art) => {
                    uploaded.insert(k, art);
                }
                Err(e) => {
                    eprintln!("upload input failed: {e}");
                    return 1;
                }
            }
        }
        let cur = match client.get_run(run_id).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("get run failed: {e}");
                return 1;
            }
        };
        if let Err(e) = prepare_apply(&client, &cur, &mut uploaded).await {
            eprintln!("apply: {e}");
            return 1;
        }
        let opt_inputs = if uploaded.is_empty() {
            None
        } else {
            Some(uploaded)
        };
        match client
            .set_run_desired_with_inputs(
                run_id,
                DesiredRunState::Running,
                opt_inputs,
                cur.meta.revision,
            )
            .await
        {
            Ok(updated) => {
                println!(
                    "applied: run_id={} revision={} desired=running",
                    updated.meta.id, updated.meta.revision
                );
                0
            }
            Err(e) => {
                eprintln!("apply failed: {e}");
                1
            }
        }
    })
}

fn run_export(args: &[String]) -> i32 {
    let Some(run_id) = positional_first(args) else {
        eprintln!(
            "usage: agentgenome export <RUN_ID> --out <DIR> [--endpoint URL] [--token TOKEN]"
        );
        return 2;
    };
    let Some(out_dir) = flag_value(args, "--out") else {
        eprintln!(
            "usage: agentgenome export <RUN_ID> --out <DIR> [--endpoint URL] [--token TOKEN]"
        );
        return 2;
    };
    let explicit_ep = flag_value(args, "--endpoint");
    let explicit_tok = flag_value(args, "--token");
    let explicit_data_dir = flag_value(args, "--data-dir").map(PathBuf::from);
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        let client =
            match resolve_cli_client(explicit_ep, explicit_tok, explicit_data_dir.as_deref()).await
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("connect failed: {e}");
                    return 1;
                }
            };
        match export_run_outputs(&client, run_id, Path::new(out_dir)).await {
            Ok(exported) => {
                for (k, item) in exported {
                    println!("exported {k} -> {} ({} bytes)", item.path, item.size);
                }
                0
            }
            Err(e) => {
                eprintln!("export failed: {e}");
                1
            }
        }
    })
}

fn run_agentd(args: &[String]) -> crate::Result<()> {
    if args.first().is_some_and(|arg| arg == "__exec") {
        return bootstrap::exec_turn(&args[1..]);
    }
    if args.first().is_some_and(|arg| arg == "__supervise") {
        return bootstrap::supervise_turn(&args[1..]);
    }
    use crate::core::protocol::cri::{AgentdQuery, AgentdRuntime};
    let home = daemon::resolve_home(flag_value(args, "--data-dir").map(Path::new))?;
    let client = bootstrap::agentd_client(&home, "observer");
    let query = AgentdQuery {
        index_prefix: flag_value(args, "--index-prefix").map(str::to_owned),
        tags: args
            .windows(2)
            .filter(|pair| pair[0] == "--tag")
            .map(|pair| pair[1].clone())
            .collect(),
        ..Default::default()
    };
    let json = match args.first().map(String::as_str) {
        Some("serve") => return bootstrap::serve_agentd(&home),
        Some("ps") => serde_json::to_string(&client.ps(&query)?),
        Some("images") => serde_json::to_string(&client.query_images(&query)?),
        _ => return Err(crate::Error::invalid("expected agentd serve, ps or images")),
    };
    println!(
        "{}",
        json.map_err(|e| crate::Error::internal(e.to_string()))?
    );
    Ok(())
}

fn run_serve(args: &[String]) -> i32 {
    let data_dir = flag_value(args, "--data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".agentgenome-data"));
    let bind_raw = flag_value(args, "--bind").unwrap_or("127.0.0.1:18731");
    let Ok(bind_addr) = bind_raw.parse::<SocketAddr>() else {
        eprintln!("invalid --bind address `{bind_raw}`");
        return 2;
    };
    let token = flag_value(args, "--token")
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let Some(rt) = build_runtime() else {
        eprintln!("failed to initialize tokio runtime");
        return 1;
    };
    rt.block_on(async move {
        let root = if args.iter().any(|s| s == "--managed") && data_dir.ends_with("data") {
            data_dir.parent().unwrap_or(&data_dir).to_owned()
        } else {
            data_dir.clone()
        };
        if let Err(e) = daemon::ensure_agentd(&root).await {
            eprintln!("runtime startup failed: {e}");
            return 1;
        }
        let sys = match bootstrap::launch_with_runtime(
            BootstrapConfig {
                data_dir,
                bind_addr,
                publisher_token: token,
                extra_runtimes: BTreeMap::new(),
            },
            &root,
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("startup failed: {e}");
                return 1;
            }
        };
        println!("listening on {}", sys.server.endpoint);
        let _ = tokio::signal::ctrl_c().await;
        sys.server.shutdown();
        0
    })
}

fn run_health(args: &[String]) -> i32 {
    let ep = flag_value(args, "--endpoint").unwrap_or("http://127.0.0.1:18731");
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        let Ok(client) = CoreClient::new(ep, "none", Duration::from_secs(5)) else {
            return 1;
        };
        match client.health().await {
            Ok(true) => {
                println!("ok");
                0
            }
            _ => {
                eprintln!("unhealthy");
                1
            }
        }
    })
}

fn run_teacher_prepare(args: &[String]) -> i32 {
    let ep = flag_value(args, "--endpoint").unwrap_or("http://127.0.0.1:18731");
    let tok = flag_value(args, "--token").unwrap_or("dev-token");
    let ws = flag_value(args, "--workspace")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let Some(rt) = build_runtime() else {
        return 1;
    };
    rt.block_on(async move {
        let Ok(daemon) = TeacherDaemon::new(ep, tok, ws) else {
            return 1;
        };
        match daemon.prepare_workspace().await {
            Ok(desc) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&desc).unwrap_or_default()
                );
                0
            }
            Err(e) => {
                eprintln!("teacher prepare failed: {e}");
                1
            }
        }
    })
}

fn run_volume(args: &[String]) -> crate::Result<()> {
    let home = daemon::resolve_home(flag_value(args, "--data-dir").map(Path::new))?;
    match args.first().map(String::as_str) {
        Some("bind") if args.len() >= 3 => daemon::bind_volume(
            &home,
            &args[1],
            Path::new(&args[2]),
            flag_value(args, "--mode").unwrap_or("ro"),
        )?,
        Some("ls") => {}
        _ => {
            return Err(crate::Error::invalid(
                "expected volume bind NAME DIR [--mode ro|rw] or volume ls",
            ));
        }
    }
    println!("{}", serde_json::json!(daemon::bindings(&home)?));
    Ok(())
}

fn run_local(cmd: &str, args: &[String]) -> crate::Result<()> {
    use crate::Error;
    use serde_json::json;
    match cmd {
        "agentd" => return run_agentd(args),
        "volume" => return run_volume(args),
        _ => {}
    }
    let home = daemon::resolve_home(flag_value(args, "--data-dir").map(Path::new))?;
    let rt = build_runtime().ok_or_else(|| Error::internal("tokio unavailable"))?;
    let value = rt.block_on(async {
        let client = daemon::ensure_daemon(flag_value(args, "--data-dir").map(Path::new))
            .await?
            .client;
        if cmd == "gates" {
            let run =
                positional_first(args).ok_or_else(|| Error::invalid("expected gates RUN_ID"))?;
            let trace = client.get_run_trace(run).await?;
            let gates = &trace["pending_gates"];
            if let Some(id) = flag_value(args, "--approve") {
                let gate = gates
                    .as_array()
                    .and_then(|gs| gs.iter().find(|g| g["node_id"] == id))
                    .ok_or_else(|| Error::invalid("gate not pending in this run tree"))?;
                let revision = gate["revision"]
                    .as_u64()
                    .ok_or_else(|| Error::invalid("missing gate revision"))?;
                return Ok(json!(client.approve_gate(id, revision).await?));
            }
            return Ok(gates.clone());
        }
        match args.first().map(String::as_str) {
            Some("ls") => Ok(json!(client.list_daemons().await?)),
            Some("apply") if args.len() > 1 => {
                let dir = resolve_package_ref(&home, Some(&args[1]))?;
                let pkg =
                    packages::compile_with_profile(&dir, None, None, &RuntimeProfile::load(&home))?;
                let mut policy = packages::policy(&dir)?;
                for pair in args.windows(2).filter(|p| p[0] == "--volume") {
                    if !policy.volumes.contains(&pair[1]) {
                        policy.volumes.push(pair[1].clone());
                    }
                }
                if args.iter().any(|a| a=="--service-endpoint") {
                    let endpoint=flag_value(args, "--service-endpoint").ok_or_else(||Error::invalid("missing --service-endpoint URL"))?;
                    if args.iter().filter(|a| *a=="--service-endpoint").count() != 1
                        || policy.endpoint.as_deref().is_some_and(|declared| declared != endpoint) {
                        return Err(Error::invalid("conflicting --service-endpoint and spec.policy.endpoint; redeploy with one address"));
                    }
                    policy.endpoint = Some(endpoint.into());
                }
                policy.validate()?;
                let bound = daemon::bindings(&home)?;
                if policy.volumes.iter().any(|v| !bound.contains_key(v)) {
                    return Err(Error::invalid("unbound volume"));
                }
                for (_, blob) in pkg.blobs {
                    client
                        .put_artifact(&blob, "application/octet-stream")
                        .await?;
                }
                let run = client
                    .submit_workload(
                        CreateRunRequest {
                            graph: pkg.graph,
                            inputs: Default::default(),
                            draft: false,
                            request_id: uuid::Uuid::new_v4().to_string(),
                        },
                        WorkloadKind::Daemon,
                        policy,
                    )
                    .await?;
                Ok(json!({"run_id":run.meta.id,"package":pkg.name}))
            }
            Some("stop") if args.len() > 1 => {
                let id = &args[1];
                let run = client.get_run(id).await?;
                if run.spec.workload_kind != WorkloadKind::Daemon {
                    return Err(Error::invalid("not a daemon"));
                }
                if !run.status.phase.is_terminal() && run.spec.desired != DesiredRunState::Cancelled
                {
                    client
                        .set_run_desired(id, DesiredRunState::Cancelled, run.meta.revision)
                        .await?;
                }
                let deadline = std::time::Instant::now() + Duration::from_secs(15);
                loop {
                    let state = client.get_run(id).await?;
                    if state.status.phase.is_terminal() {
                        break Ok(json!({"run_id":id,"phase":state.status.phase}));
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(Error::internal("stop pending"));
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            }
            _ => Err(Error::invalid("expected daemon apply PKG, ls or stop ID")),
        }
    })?;
    println!("{value}");
    Ok(())
}

pub(super) async fn prepare_apply(
    client: &CoreClient,
    run: &crate::core::protocol::entities::Run,
    uploaded: &mut BTreeMap<String, crate::core::protocol::model::ArtifactRef>,
) -> crate::Result<()> {
    use crate::core::protocol::entities::{InputSource, Node};
    use sha2::{Digest, Sha256};

    let trace = client.get_run_trace(&run.meta.id).await?;
    let mut required = BTreeMap::new();
    let mut formats = BTreeMap::new();
    for view in trace["nodes"]
        .as_array()
        .ok_or_else(|| crate::Error::invalid("missing node bindings"))?
    {
        let node: Node = serde_json::from_value(view["node"].clone())
            .map_err(|e| crate::Error::invalid(e.to_string()))?;
        for (local, source) in &node.spec.inputs {
            let InputSource::RunInput(key) = source else {
                continue;
            };
            let name = &node.spec.name;
            let local_path = format!(
                "inputs/{}",
                crate::core::controller::GitNamespaceManager::safe_slug(local)
            );
            // 仅入口决定必填性，默认值还要满足待命容器的格式。
            let mut needed = None;
            for w in &node.spec.root_workers {
                for b in run
                    .spec
                    .images
                    .iter()
                    .filter(|b| b.node == *name && b.worker == w.local_id)
                {
                    let entry = build::entry(w, &b.image);
                    for io in b
                        .image
                        .inputs
                        .iter()
                        .filter(|i| i.key == *local || i.path == local_path)
                    {
                        if entry {
                            *needed.get_or_insert(false) |= io.required;
                        }
                        formats
                            .entry(key.clone())
                            .or_insert_with(std::collections::BTreeSet::new)
                            .insert(io.format.clone());
                    }
                }
            }
            *required.entry(key.clone()).or_insert(false) |= needed.unwrap_or(true);
        }
    }
    let mut missing = Vec::new();
    let mut defaults = Vec::new();
    for key in run.spec.inputs.keys() {
        required.entry(key.clone()).or_insert(true);
    }
    for (key, needed) in required {
        let Some(current) = uploaded.get(&key).or_else(|| run.spec.inputs.get(&key)) else {
            missing.push(key);
            continue;
        };
        let placeholder = format!("{:x}", Sha256::digest(format!("draft_placeholder:{key}")));
        if !needed && current.sha256 == placeholder {
            defaults.push(key);
        } else if current.sha256 == placeholder
            || (!uploaded.contains_key(&key) && client.get_artifact(current).await.is_err())
        {
            missing.push(key);
        }
    }
    if !missing.is_empty() {
        return Err(crate::Error::invalid(format!(
            "missing required inputs: {}",
            missing.join(", ")
        )));
    }
    // 优先列出缺失的必填项。CSV 的表头只能由调用方指定。
    if let Some(key) = defaults
        .iter()
        .find(|key| formats.get(*key).is_some_and(|f| f.contains("csv")))
    {
        return Err(crate::Error::invalid(format!(
            "input {key} needs CSV headers"
        )));
    }
    for key in defaults {
        let empty: &[u8] = if formats.get(&key).is_some_and(|f| f.contains("json")) {
            b"{}"
        } else {
            b""
        };
        uploaded.insert(
            key,
            client
                .put_artifact(empty, "application/octet-stream")
                .await?,
        );
    }
    Ok(())
}
