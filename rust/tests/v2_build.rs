use std::{fs, path::Path, process::Command};

const BIN: &str = env!("CARGO_BIN_EXE_agentgenome");

fn put(root: &Path, name: &str, text: &str) {
    let p = root.join(name);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}
fn fixture(root: &Path) {
    put(
        root,
        "genome.yaml",
        r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata: {name: echo-demo, version: 1.0.0}
spec:
  io:
    inputs: [source]
    outputs: {result: {fromNode: echo, key: result}}
  nodes:
    - id: echo
      inputs: {msg: {fromRunInput: source}}
      contract: {requiredOutputs: [result], verifier: spec/verify_echo.sh}
      workers:
        - id: worker
          goal: Copy text
          quota: {maxDepth: 2}
          agents:
            - name: runner
              entrypoint: [sh, -c, "mkdir -p out && cp inputs/msg out/result"]
              inputs: [{key: msg, path: inputs/msg, format: markdown}]
              outputs: [{key: result, path: out/result, format: markdown}]
"#,
    );
    put(
        root,
        "USAGE.md",
        "echo-demo 用于将输入转化为副本。\n## 1. 直接使用\n> 复制文本\n## 2. 输入内容\n| 输入 | 用途 |\n|---|---|\n| source | 原文 |\n## 3. 执行流程\n┌────┐\n│echo│ → 副本\n└────┘\n## 4. 最终产物\nresult 副本\n",
    );
    put(
        root,
        "spec/verify_echo.sh",
        "#!/bin/sh\ntest -s \"$1/out/result\" && cmp \"$1/inputs/msg\" \"$1/out/result\"\n",
    );
    for (case, answer) in [("pass", "abc"), ("fail", "wrong")] {
        put(root, &format!("tests/smoke/{case}/inputs/msg"), "abc");
        put(root, &format!("tests/smoke/{case}/out/result"), answer);
    }
}
fn build(pkg: &Path, out: &Path, err: &str) {
    let res = Command::new(BIN)
        .arg("build")
        .arg(pkg)
        .arg("--out")
        .arg(out)
        .output()
        .unwrap();
    let msg = String::from_utf8_lossy(&res.stderr);
    assert!(
        res.status.success() == err.is_empty() && msg.contains(err),
        "{msg}, expected {err}"
    );
}
#[test]
fn actual_script_and_reproducible_archive() {
    let t = tempfile::tempdir().unwrap();
    let pkg = t.path().join("pkg");
    fixture(&pkg);
    let a = t.path().join("a.tar.gz");
    let b = t.path().join("b.tar.gz");
    build(&pkg, &a, "");
    build(&pkg, &b, "");
    assert_eq!(fs::read(a).unwrap(), fs::read(b).unwrap());
    let manifest = fs::read_to_string(pkg.join("genome.yaml")).unwrap();
    put(
        &pkg,
        "genome.yaml",
        &manifest.replace("cp inputs/msg out/result", "echo wrong >out/result"),
    );
    build(&pkg, &t.path().join("bad"), "G3");
    assert!(!t.path().join("bad").exists());
}
#[test]
fn missing_usage_sections_and_false_positive_verifier() {
    let t = tempfile::tempdir().unwrap();
    let pkg = t.path().join("pkg");
    fixture(&pkg);
    let out = t.path().join("bad");
    let usage = fs::read_to_string(pkg.join("USAGE.md")).unwrap();
    for key in ["source", "result", "## 3. 执行流程", "┌"] {
        put(&pkg, "USAGE.md", &usage.replace(key, "x"));
        build(&pkg, &out, "G1");
    }
    put(&pkg, "USAGE.md", &format!("{usage}\n```mermaid\n```"));
    build(&pkg, &out, "G1");
    put(&pkg, "USAGE.md", &usage);
    put(&pkg, "spec/verify_echo.sh", "#!/bin/sh\nexit 0\n");
    build(&pkg, &out, "G2");
}

#[test]
fn drafts_block_missing_real_inputs_in_both_clients() {
    use serde_json::{Value, json};
    use std::{io::Write, process::Stdio};
    let home = tempfile::tempdir().unwrap();
    let pkg = home.path().join("pkg");
    fixture(&pkg);
    let cmd = || {
        let mut c = Command::new(BIN);
        c.env("HOME", home.path())
            .env("AGENTGENOME_HOME", home.path())
            .current_dir(home.path());
        c
    };
    let rpc = |name: &str, args: Value| {
        let mut p = cmd()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(p.stdin.take().unwrap(),"{}",json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        let output = p.wait_with_output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["result"].clone()
    };
    let results = std::panic::catch_unwind(|| {
        let draft = rpc("ag_draft_package", json!({"package":pkg}));
        let id = draft["structuredContent"]["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{draft}"));
        let no = rpc("ag_apply_run", json!({"run_id":id}));
        assert!(
            no["isError"] == true && no.to_string().contains("missing required inputs: source"),
            "{no}"
        );
        let cli = cmd().args(["apply", id]).output().unwrap();
        assert!(
            !cli.status.success()
                && String::from_utf8_lossy(&cli.stderr).contains("missing required inputs: source")
        );
        let file = home.path().join("value");
        put(home.path(), "value", "draft_placeholder:source");
        assert_eq!(
            rpc(
                "ag_apply_run",
                json!({"run_id":id,"inputs":{"source":file}})
            )["isError"],
            true
        );
        put(home.path(), "value", "abc");
        let ok = rpc(
            "ag_apply_run",
            json!({"run_id":id,"inputs":{"source":file}}),
        );
        assert_eq!(ok["isError"], false, "{ok}");
        let m = fs::read_to_string(pkg.join("genome.yaml")).unwrap();
        let optional = m
            .replace(
                "key: msg, path: inputs/msg, format: markdown",
                "key: msg, path: inputs/msg, format: json, required: false",
            )
            .replace(
                "cp inputs/msg out/result",
                "grep -qx '{}' inputs/msg && cp inputs/msg out/result",
            );
        let second = m.split_once("            - name: runner").unwrap().1;
        let reversed = format!(
            "{}            - name: a_required{}",
            optional.replace("name: runner", "name: z_optional"),
            second
        );
        put(&pkg, "genome.yaml", &reversed);
        let multi = rpc("ag_draft_package", json!({"package":pkg}));
        let denied = rpc(
            "ag_apply_run",
            json!({"run_id":multi["structuredContent"]["run_id"]}),
        );
        assert!(
            denied
                .to_string()
                .contains("missing required inputs: source"),
            "{denied}"
        );
        let mixed = optional
            .replace("inputs: [source]", "inputs: [source, records]")
            .replace(
                "inputs: {msg:",
                "inputs: {csv: {fromRunInput: records}, msg:",
            )
            .replace(
                "inputs: [{key: msg,",
                "inputs: [{key: csv, path: inputs/csv, format: csv, required: false}, {key: msg,",
            )
            .replace("format: json, required: false", "format: json");
        put(&pkg, "genome.yaml", &mixed);
        let two = rpc("ag_draft_package", json!({"package":pkg}));
        let denied = rpc(
            "ag_apply_run",
            json!({"run_id":two["structuredContent"]["run_id"]}),
        );
        assert!(
            denied
                .to_string()
                .contains("missing required inputs: source"),
            "{denied}"
        );
        let peers = home.path().join("preview");
        put(
            &peers,
            "genome.yaml",
            r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata: {name: preview, version: 1.0.0}
spec:
  io:
    inputs: [options]
    outputs: {plan: {fromNode: preview, key: plan}}
  nodes:
    - id: preview
      inputs: {policy: {fromRunInput: options}}
      contract: {requiredOutputs: [plan], verifier: spec/verify_plan.sh}
      workers:
        - id: scan
          goal: 预演前检查策略，默认不执行写操作
          quota: {maxDepth: 2}
          permissions: {allowedTools: [mention]}
          routing: {entryAgents: [probe], allowedMentions: {probe: [adapter]}}
          agents:
            - name: probe
              primitives: [mention]
              entrypoint: [sh, -c, "mkdir -p out && grep -qx '{}' inputs/policy && echo dry-run >out/plan"]
              inputs: [{key: policy, path: inputs/policy, format: markdown, required: false}]
              outputs: [{key: plan, path: out/plan, format: markdown}]
            - name: adapter
              entrypoint: [sh, -c, "exit 1"]
              inputs: [{key: policy, path: inputs/policy, format: json}]
"#,
        );
        put(
            &peers,
            "spec/verify_plan.sh",
            "#!/bin/sh\ngrep -qx dry-run \"$1/out/plan\"\n",
        );
        for (case, plan) in [("pass", "dry-run"), ("fail", "delete")] {
            put(&peers, &format!("tests/smoke/{case}/inputs/policy"), "{}");
            put(&peers, &format!("tests/smoke/{case}/out/plan"), plan);
        }
        put(&pkg, "genome.yaml", &optional);
        for (package, cli) in [(&pkg, false), (&pkg, true), (&peers, false)] {
            if cli {
                let slug = optional
                    .replace("inputs: {msg:", "inputs: {msg.json:")
                    .replace("inputs/msg", "inputs/msg_json");
                put(&pkg, "genome.yaml", &slug);
                put(
                    &pkg,
                    "spec/verify_echo.sh",
                    "#!/bin/sh\ncmp \"$1/inputs/msg_json\" \"$1/out/result\"\n",
                );
            }
            let draft = rpc("ag_draft_package", json!({"package":package}));
            let id = draft["structuredContent"]["run_id"]
                .as_str()
                .unwrap_or_else(|| panic!("{draft}"));
            if cli {
                let applied = cmd().args(["apply", id]).output().unwrap();
                assert!(applied.status.success(), "{applied:?}");
            } else {
                let ok = rpc("ag_apply_run", json!({"run_id":id}));
                assert_eq!(ok["isError"], false, "{ok}");
            }
            let mut phase = Value::Null;
            for _ in 0..100 {
                let trace = rpc("ag_get_run_trace", json!({"run_id":id, "full_trace":true}));
                phase = trace["structuredContent"]["trace"]["run"]["status"]["phase"].clone();
                assert!(!phase.is_null(), "invalid trace: {trace}");
                if phase == "succeeded" || phase == "failed" {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
            assert_eq!(phase, "succeeded", "optional JSON, {package:?}, cli={cli}");
        }
        put(
            &pkg,
            "genome.yaml",
            &optional.replace("format: json", "format: csv"),
        );
        let csv = rpc("ag_draft_package", json!({"package":pkg}));
        let err = rpc(
            "ag_apply_run",
            json!({"run_id":csv["structuredContent"]["run_id"]}),
        );
        assert!(
            err["isError"] == true && err.to_string().contains("CSV"),
            "{err}"
        );
    });
    assert!(cmd().arg("stop").status().unwrap().success());
    results.unwrap();
}
#[test]
fn stdout_and_endpoint_do_not_bypass_checks() {
    let t = tempfile::tempdir().unwrap();
    let pkg = t.path().join("pkg");
    fixture(&pkg);
    let m = fs::read_to_string(pkg.join("genome.yaml"))
        .unwrap()
        .replace("name: runner", "name: runner\n              tags: [server]")
        .replace(
            "spec:\n",
            "spec:\n  policy: {endpoint: \"http://127.0.0.1:18789/channel\"}\n",
        );
    put(&pkg, "genome.yaml", &m);
    build(&pkg, &t.path().join("valid"), "");
    build(&pkg, &pkg.join("output"), "G4");
    let stream = m
        .replace("cp inputs/msg out/result", "cat inputs/msg")
        .replace("path: out/result", "path: $stdout");
    put(&pkg, "genome.yaml", &stream);
    build(&pkg, &t.path().join("bad"), "G3");
    put(
        &pkg,
        "genome.yaml",
        &stream.replace("cat inputs/msg", "echo wrong"),
    );
    build(&pkg, &t.path().join("bad"), "stdout differs");
}

#[test]
fn installed_create_sop_builds_with_short_output_flag() {
    let home = tempfile::tempdir().unwrap();
    let old = "packages/create-sop/mounts/scripts/smoke_package.py";
    put(home.path(), old, "obsolete");
    let pkg = agentgenome::cli::install::materialize_builtin_packages(home.path()).unwrap();
    assert!(pkg.join("USAGE.md").is_file());
    assert!(!home.path().join(old).exists());
    let out = home.path().join("create-sop.tar.gz");
    let result = Command::new(BIN)
        .env("AGENTGENOME_HOME", home.path())
        .arg("build")
        .arg(pkg)
        .arg("-o")
        .arg(&out)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(out.is_file());
}

#[test]
fn invalid_output_never_creates_package_directories() {
    let t = tempfile::tempdir().unwrap();
    let pkg = t.path().join("pkg");
    fixture(&pkg);
    let alias = t.path().join("alias");
    std::os::unix::fs::symlink(&pkg, &alias).unwrap();
    for bad in [pkg.join("new/sub/out"), alias.join("new/out"), pkg.clone()] {
        build(&pkg, &bad, "G4");
        assert!(!pkg.join("new").exists());
    }
}

#[test]
fn output_flag_before_package_writes_archive() {
    let t = tempfile::tempdir().unwrap();
    let pkg = t.path().join("pkg");
    fixture(&pkg);
    let out = t.path().join("out.tar.gz");
    let result = Command::new(BIN)
        .args(["build", "-o"])
        .arg(&out)
        .arg(&pkg)
        .output()
        .unwrap();
    assert!(result.status.success() && out.is_file(), "{result:?}");
}
