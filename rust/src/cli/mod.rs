//! Thin CLI shell: `/agentgenome` installer, auto-start daemon, MCP stdio bridge,
//! package compiler, draft preview, apply, and `Teacher` launcher.

pub mod agent_mcp;
pub mod bootstrap;
pub mod daemon;
pub mod install;
pub mod mcp;
pub mod packages;

use crate::core::client::CoreClient;
use crate::core::protocol::entities::DesiredRunState;
use crate::teacher::TeacherDaemon;
use bootstrap::{BootstrapConfig, launch_system};
use packages::{
    RuntimeProfile, compile_with_profile, export_run_outputs, install_package_from_path,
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
        "health" => run_health(&argv[1..]),
        "packages" => run_packages(&argv[1..]),
        "package-install" => run_package_install(&argv[1..]),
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
           agentgenome install [--client qoder|claude|codex|pi|all] [--config-root DIR] [--data-dir DIR]\n  \
           agentgenome uninstall [--client qoder|claude|codex|pi|all] [--config-root DIR]\n  \
           agentgenome up [--data-dir DIR]\n  \
           agentgenome stop [--data-dir DIR]\n  \
           agentgenome mcp [--data-dir DIR]\n  \
           agentgenome serve [--data-dir DIR] [--bind ADDR] [--token TOKEN]\n  \
           agentgenome health [--endpoint URL]\n  \
           agentgenome packages [--data-dir DIR]\n  \
           agentgenome package-install [<DIR_OR_TAR> | --from-run RUN_ID] [--output-key KEY] [--data-dir DIR]\n  \
           agentgenome compile [<PKG_NAME_OR_DIR>] [--backend B] [--model M] [--data-dir DIR]\n  \
           agentgenome draft [<PKG_NAME_OR_DIR>] [--endpoint URL] [--token TOKEN] [--backend B] [--model M]\n  \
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
        if a.starts_with("--") {
            skip = true;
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
    match compile_with_profile(&pkg_path, backend, model, &profile) {
        Ok(pkg) => {
            println!(
                "compiled `{}` v{} (backend={}, model={}, nodes={}, mounts={})",
                pkg.name,
                pkg.version,
                pkg.backend,
                pkg.model,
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
    match install::run_install_cmd(client, cfg_root, data_dir) {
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
    match install::run_uninstall_cmd(client, cfg_root) {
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
    let pkg = match compile_with_profile(&pkg_path, backend, model, &profile) {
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
        match client
            .create_draft_run(pkg.graph, seed_inputs, &req_id)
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
        let sys = match launch_system(BootstrapConfig {
            data_dir,
            bind_addr,
            publisher_token: token,
            extra_runtimes: BTreeMap::new(),
        })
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
