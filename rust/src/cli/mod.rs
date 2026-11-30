//! Thin CLI shell: daemon bootstrap, package compiler, draft preview, apply, and `Teacher` launcher.

pub mod bootstrap;

use crate::core::client::CoreClient;
use crate::core::protocol::compiler::compile_package;
use crate::core::protocol::entities::DesiredRunState;
use crate::teacher::TeacherDaemon;
use bootstrap::{BootstrapConfig, launch_system};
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
        "serve" => run_serve(&argv[1..]),
        "health" => run_health(&argv[1..]),
        "compile" => run_compile(&argv[1..]),
        "draft" => run_draft(&argv[1..]),
        "apply" => run_apply(&argv[1..]),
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
           agentgenome serve [--data-dir DIR] [--bind ADDR] [--token TOKEN]\n  \
           agentgenome health [--endpoint URL]\n  \
           agentgenome compile <PKG_DIR> [--backend B] [--model M]\n  \
           agentgenome draft <PKG_DIR> [--endpoint URL] [--token TOKEN] [--backend B] [--model M]\n  \
           agentgenome apply <RUN_ID> [--endpoint URL] [--token TOKEN] [--input KEY=FILE ...]\n  \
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

fn run_compile(args: &[String]) -> i32 {
    let Some(dir) = positional_first(args) else {
        eprintln!("usage: agentgenome compile <PKG_DIR> [--backend B] [--model M]");
        return 2;
    };
    let backend = flag_value(args, "--backend");
    let model = flag_value(args, "--model");
    match compile_package(Path::new(dir), backend, model) {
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

fn run_draft(args: &[String]) -> i32 {
    let Some(dir) = positional_first(args) else {
        eprintln!("usage: agentgenome draft <PKG_DIR> [--endpoint URL] [--token TOKEN]");
        return 2;
    };
    let ep = flag_value(args, "--endpoint").unwrap_or("http://127.0.0.1:18731");
    let tok = flag_value(args, "--token").unwrap_or("dev-token");
    let backend = flag_value(args, "--backend");
    let model = flag_value(args, "--model");
    let pkg = match compile_package(Path::new(dir), backend, model) {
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
        let Ok(client) = CoreClient::new(ep, tok, Duration::from_secs(10)) else {
            return 1;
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
    let ep = flag_value(args, "--endpoint").unwrap_or("http://127.0.0.1:18731");
    let tok = flag_value(args, "--token").unwrap_or("dev-token");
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
        let Ok(client) = CoreClient::new(ep, tok, Duration::from_secs(10)) else {
            return 1;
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
