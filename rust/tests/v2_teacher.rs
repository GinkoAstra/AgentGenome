use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn mcp_only_single_host_roundtrip() {
    let home = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let run = |op: &str, client: &str| {
        Command::new(env!("CARGO_BIN_EXE_agentgenome"))
            .env("HOME", home.path())
            .env_remove("QODER_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("AGENTGENOME_HOME", home.path().join("none"))
            .args([op, "--client", client, "--mcp-only"])
            .output()
            .unwrap()
            .status
            .success()
    };
    for c in ["all", "auto", "pi"] {
        assert!(!run("install", c));
        assert!(!run("uninstall", c));
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    for (c, path) in [
        ("agy", ".gemini/config/mcp_config.json"),
        ("gemini", ".gemini/settings.json"),
        ("claude", ".claude.json"),
        ("qoder", ".qoder/settings.json"),
        ("codex", ".codex/config.toml"),
    ] {
        let f = home.path().join(path);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        let original = json!({"other":true,"mcpServers":{"keep":{"args":[]}}});
        fs::write(
            &f,
            if c == "codex" {
                "[other]\nkeep = true\n".into()
            } else {
                original.to_string()
            },
        )
        .unwrap();
        assert!(run("install", c));
        let first = fs::read_to_string(&f).unwrap();
        assert!(first.contains("agentgenome") && first.contains("keep"));
        assert!(run("install", c));
        assert_eq!(first, fs::read_to_string(&f).unwrap());
        assert!(run("uninstall", c));
        let clean = fs::read_to_string(&f).unwrap();
        if c == "codex" {
            assert!(!clean.contains("agentgenome") && clean.contains("keep"));
        } else {
            assert_eq!(serde_json::from_str::<Value>(&clean).unwrap(), original);
        }
        assert!(!f.parent().unwrap().join("skills").exists());
    }
    assert!(!home.path().join("none").exists());
    let toml = home.path().join(".codex/config.toml");
    for text in [
        r#"[mcp_servers."\u0061gentgenome"]"#,
        "mcp_servers.agentgenome = { command = 'mine' }",
        "[mcp_servers]\nagentgenome={command='mine'}",
    ] {
        fs::write(&toml, text).unwrap();
        assert!(!run("install", "codex"));
        assert_eq!(fs::read_to_string(&toml).unwrap(), text);
    }
}

#[tokio::test]
async fn pure_executable_verifier_and_ag_connect_services_discovery() {
    let home = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let ag_home = home.path().join(".agentgenome");
    let bin = env!("CARGO_BIN_EXE_agentgenome");
    let cli = |args: &[&str]| -> String {
        let out = Command::new(bin)
            .env("HOME", home.path())
            .env("AGENTGENOME_HOME", &ag_home)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    // 1. Package with a pure POSIX #!/bin/sh verifier (no python3) + bundled layer
    let pkg = home.path().join("sh-verified");
    fs::create_dir_all(pkg.join("spec")).unwrap();
    fs::create_dir_all(pkg.join("tests")).unwrap();
    fs::write(pkg.join("tests/smoke.txt"), "ok\n").unwrap();
    fs::create_dir_all(pkg.join("layers/common")).unwrap();
    fs::write(pkg.join("layers/common/banner.txt"), "pure-layer\n").unwrap();
    fs::write(
        pkg.join("spec/verify_out"),
        "#!/bin/sh\ntest \"$(cat \"$1/out.txt\")\" = \"pure-layer\"\n",
    )
    .unwrap();
    fs::write(
        pkg.join("genome.yaml"),
        r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata:
  name: sh-verified
  version: 0.1.0
spec:
  runtime: {backend: script}
  layers: [{name: common, version: "1"}]
  nodes:
    - id: build
      contract:
        requiredOutputs: [out]
        verifier: spec/verify_out
      workers:
        - id: w
          goal: Write verified output from generic layer
          quota: {maxDepth: 1}
          agents:
            - name: writer
              outputs:
                - {key: out, path: out.txt, format: markdown, required: true}
              entrypoint: [cp, .genome/layers/common/banner.txt, out.txt]
              mountBranch: main
"#,
    )
    .unwrap();
    cli(&["package-install", pkg.to_str().unwrap()]);
    cli(&["up"]);

    let draft = cli(&["draft", "sh-verified"]);
    let run_id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    cli(&["apply", &run_id]);

    for _ in 0..120 {
        let trace = agentgenome::cli::mcp::handle_rpc_message(
            &json!({"id":1,"method":"tools/call","params":{"name":"ag_get_run_trace","arguments":{"run_id":run_id}}}),
            Some(&ag_home),
        )
        .await
        .unwrap();
        if trace["result"]["structuredContent"]["phase"] == "succeeded" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let final_trace = agentgenome::cli::mcp::handle_rpc_message(
        &json!({"id":2,"method":"tools/call","params":{"name":"ag_get_run_trace","arguments":{"run_id":run_id}}}),
        Some(&ag_home),
    )
    .await
    .unwrap();
    assert_eq!(
        final_trace["result"]["structuredContent"]["phase"],
        "succeeded"
    );

    // 2. Active Daemon remains discoverable in `ag_connect.services` even with >= 8 regular runs
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let ep = format!("http://127.0.0.1:{port}/health");

    let svc = home.path().join("mini-svc");
    fs::create_dir_all(svc.join("tests")).unwrap();
    fs::write(svc.join("tests/smoke.txt"), "ok\n").unwrap();
    fs::write(
        svc.join("genome.yaml"),
        format!(
            r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata:
  name: mini-svc
  namespace: system
  version: 0.1.0
spec:
  runtime: {{backend: script}}
  policy: {{endpoint: "{ep}", soft_quota: true}}
  nodes:
    - id: serve
      workers:
        - id: w
          goal: Keep loopback service online
          quota: {{maxDepth: 1}}
          agents:
            - name: srv
              tags: [server]
              entrypoint: [python3, -c, "import os,socketserver;from http.server import BaseHTTPRequestHandler,HTTPServer\nclass S(HTTPServer):\n def server_bind(self):\n  socketserver.TCPServer.server_bind(self)\n  self.server_name,self.server_port=self.server_address[:2]\nS((os.environ['AG_SERVICE_HOST'],int(os.environ['AG_SERVICE_PORT'])),BaseHTTPRequestHandler).serve_forever()"]
              mountBranch: main
"#
        ),
    )
    .unwrap();
    cli(&["package-install", svc.to_str().unwrap()]);
    let svc_out: Value = serde_json::from_str(&cli(&["daemon", "apply", "mini-svc"])).unwrap();
    let svc_id = svc_out["run_id"].as_str().unwrap().to_owned();

    for _ in 0..8 {
        cli(&["draft", "sh-verified"]);
    }

    let connect = agentgenome::cli::mcp::handle_rpc_message(
        &json!({"id":3,"method":"tools/call","params":{"name":"ag_connect","arguments":{}}}),
        Some(&ag_home),
    )
    .await
    .unwrap();
    let sc = &connect["result"]["structuredContent"];
    assert_eq!(sc["recent_runs"].as_array().unwrap().len(), 6);
    assert!(
        sc["services"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["run_id"] == svc_id && s["name"] == "mini-svc" && s["endpoint"] == ep)
    );
    assert!(
        sc["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "mini-svc" && p["namespace"] == "system")
    );

    cli(&["daemon", "stop", &svc_id]);
    cli(&["stop"]);

    // 3. Intermediate `layers` directory symlink escape is rejected at compile time
    #[cfg(unix)]
    {
        let bad = home.path().join("bad-layer-link");
        fs::create_dir_all(bad.join("tests")).unwrap();
        fs::write(bad.join("tests/smoke.txt"), "ok\n").unwrap();
        let ext = home.path().join("outside-layers");
        fs::create_dir_all(ext.join("common")).unwrap();
        fs::write(ext.join("common/secret.txt"), "nope").unwrap();
        std::os::unix::fs::symlink(&ext, bad.join("layers")).unwrap();
        fs::write(
            bad.join("genome.yaml"),
            fs::read_to_string(pkg.join("genome.yaml"))
                .unwrap()
                .replace("verifier: spec/verify_out", ""),
        )
        .unwrap();
        let out = Command::new(bin)
            .env("HOME", home.path())
            .env("AGENTGENOME_HOME", &ag_home)
            .args(["compile", bad.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("cannot be a symlink"),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
