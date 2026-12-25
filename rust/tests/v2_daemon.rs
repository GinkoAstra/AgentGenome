//! Isolated production CLI. Never use the caller's daemon, registry, or service ports.
use agentgenome::cli::daemon::{DaemonRecord, read_record};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

struct Home {
    dir: tempfile::TempDir,
    bin: PathBuf,
}
impl Home {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap(),
            bin: fs::canonicalize(env!("CARGO_BIN_EXE_agentgenome")).unwrap(),
        }
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.bin);
        c.current_dir(self.path())
            .env("HOME", self.path())
            .env("AGENTGENOME_HOME", self.path())
            .args(args)
            .arg("--data-dir")
            .arg(self.path());
        c
    }
    fn run(&self, args: &[&str]) -> String {
        let out = self.cmd(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.run(args)).unwrap()
    }
    fn up(&self) -> DaemonRecord {
        self.run(&["up"]);
        read_record(self.path()).unwrap()
    }
    fn runtime_pid(&self) -> u32 {
        fs::read_to_string(self.path().join("agentd.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
    fn runtime_argv(&self) -> [&[u8]; 5] {
        [
            self.bin.as_os_str().as_bytes(),
            b"agentd",
            b"serve",
            b"--data-dir",
            self.path().as_os_str().as_bytes(),
        ]
    }
    #[cfg(not(target_os = "macos"))]
    fn owns_runtime(&self, pid: u32) -> bool {
        fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|data| {
            data.strip_suffix(&[0])
                .is_some_and(|args| args.split(|&b| b == 0).eq(self.runtime_argv()))
        })
    }
    #[cfg(target_os = "macos")]
    fn owns_runtime(&self, pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: 只读查询参数缓冲区上限，不传递指针。
        let Ok(mut len) = usize::try_from(unsafe { libc::sysconf(libc::_SC_ARG_MAX) }) else {
            return false;
        };
        let mut data = vec![0u8; len];
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: mib 含三个整数，data 可写 len 字节，长度指针有效，空输入仅请求读取。
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                data.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        rc == 0
            && data
                .get(..len)
                .is_some_and(|d| darwin_runtime_matches(d, self.runtime_argv()))
    }
}

fn darwin_runtime_matches(data: &[u8], argv: [&[u8]; 5]) -> bool {
    let Some(body) = data.strip_prefix(&5_i32.to_ne_bytes()) else {
        return false;
    };
    let mut fields = body.split(|&b| b == 0);
    if fields.next() != Some(argv[0]) {
        return false;
    }
    // 跳过可执行路径后的填充。最后一个参数必须以 NUL 结束，后续环境不参与匹配。
    let mut args = fields.skip_while(|field| field.is_empty());
    args.by_ref().take(argv.len()).eq(argv) && args.next().is_some()
}

#[test]
fn darwin_runtime_identity_preserves_argv_boundaries() {
    let argv: [&[u8]; 5] = [
        b"/tmp/ag bin",
        b"agentd",
        b"serve",
        b"--data-dir",
        b"/tmp/a b",
    ];
    let record = |argc: i32, role: &[u8]| {
        [
            argc.to_ne_bytes().as_slice(),
            b"/tmp/ag bin\0\0/tmp/ag bin\0",
            role,
            b"\0--data-dir\0/tmp/a b\0",
        ]
        .concat()
    };
    let mut valid = record(5, b"agentd\0serve");
    assert!(!darwin_runtime_matches(&valid[..valid.len() - 1], argv));
    valid.extend_from_slice(b"ENV=x\0");
    assert!(darwin_runtime_matches(&valid, argv));
    assert!(!darwin_runtime_matches(&record(4, b"agentd serve"), argv));
    assert!(!darwin_runtime_matches(&record(5, b"agentd serve"), argv));
    assert!(!darwin_runtime_matches(&record(4, b"agentd\0serve"), argv));
    valid[4] = b'!'; // 只改内核报告的可执行路径，argv[0] 不变。
    assert!(!darwin_runtime_matches(&valid, argv));
}

impl Drop for Home {
    fn drop(&mut self) {
        let pid = fs::read_to_string(self.path().join("agentd.pid"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&p| p > 1);
        if read_record(self.path()).is_some() {
            let rt = agentgenome::cli::bootstrap::agentd_client(self.path(), "kubelet-local");
            use agentgenome::core::protocol::cri::{AgentdRuntime, ContainerStop, StopReason};
            let _ = self.cmd(&["stop"]).output();
            for c in rt.ps(&Default::default()).unwrap_or_default() {
                let _ = rt.stop(
                    &c.container_id,
                    ContainerStop {
                        reason: StopReason::Cancelled,
                        grace_secs: 1,
                    },
                );
                let _ = rt.rm(&c.container_id);
            }
        }
        // The runtime can start even when the control plane never writes its record.
        if let Some(pid) = pid.filter(|&pid| self.owns_runtime(pid)) {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    }
}

#[tokio::test]
async fn task005_run_cancellation_preserves_completed_turns_only() {
    let home = Home::new();
    let rec = home.up();
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(3))
            .unwrap();
    for (phase, body) in [
        ("idle", "print('done')"),
        ("running", "import time; time.sleep(30)"),
    ] {
        home.install(&script(phase, body));
        let run = home.json(&["daemon", "apply", phase]);
        let id = run["run_id"].as_str().unwrap();
        home.until(&["agentd", "ps"], |ps| ps[0]["state"] == phase);
        let after = home.json(&["daemon", "stop", id]);
        assert_eq!(after["phase"], "cancelled");
        let trace = client.get_run_trace(id).await.unwrap();
        let a = &trace["nodes"][0]["workers"][0]["agents"][0]["status"];
        let exit = &a["sync"]["last_exit"];
        assert_eq!(a["sync"]["state"], "stopped");
        if phase == "running" {
            assert_eq!(exit["code"], 143);
            assert_eq!(exit["reason"], "Cancelled");
        } else {
            assert_eq!(exit["code"], 0);
            assert_eq!(exit["state"], "idle");
            assert_eq!(exit["output"]["brief"]["status"], 200);
            assert!(exit["reason"].is_null() && a["last_error"].is_null());
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn task005_stop_checks_generation_and_owner_and_accepts_legacy_records() {
    let home = Home::new();
    let rec = home.up();
    let file = home.path().join("daemon.json");
    let mut valid: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert!(valid["start_ticks"].as_u64().is_some());
    let attempt = |bad: &Value| {
        fs::write(&file, serde_json::to_vec(bad).unwrap()).unwrap();
        let out = home.cmd(&["stop"]).output().unwrap();
        let retained = file.exists();
        fs::write(&file, serde_json::to_vec(&valid).unwrap()).unwrap();
        assert!(!out.status.success() && retained, "unsafe stop {out:?}");
        assert_eq!(home.up().pid, rec.pid);
    };
    let mut stale = valid.clone();
    stale["start_ticks"] = json!(0);
    attempt(&stale);
    let mut wrong = valid.clone();
    wrong["data_dir"] = json!(home.path().join("unrelated"));
    attempt(&wrong);
    let other = Home::new();
    let peer = other.up();
    let mut reused = valid.clone();
    reused.as_object_mut().unwrap().remove("start_ticks");
    reused["pid"] = json!(peer.pid);
    attempt(&reused);
    assert_eq!(other.up().pid, peer.pid);
    valid.as_object_mut().unwrap().remove("start_ticks");
    fs::write(&file, serde_json::to_vec(&valid).unwrap()).unwrap();
    assert!(home.run(&["stop"]).contains("daemon stopped"));
    assert!(!file.exists());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn task005_explicit_data_dir_can_stop_its_own_server() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let home = Home::new();
    let exe = home.path().join("agentgenome");
    let bin = env!("CARGO_BIN_EXE_agentgenome");
    if fs::hard_link(bin, &exe).is_err() {
        fs::copy(bin, &exe).unwrap();
    }
    let mut proc = Command::new(&exe)
        .args([
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--token",
            "local-test",
            "--data-dir",
        ])
        .arg(home.path())
        .env("HOME", home.path())
        .env("AGENTGENOME_HOME", home.path())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(proc.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let endpoint = line.trim().strip_prefix("listening on ").unwrap();
    // Simulate an atomic upgrade inside this temporary home only.
    let replacement = home.path().join("replacement");
    fs::write(&replacement, b"replacement").unwrap();
    fs::rename(&replacement, &exe).unwrap();
    let record =
        json!({"endpoint":endpoint,"pid":proc.id(),"token":"local-test","data_dir":home.path()});
    fs::write(home.path().join("daemon.json"), record.to_string()).unwrap();
    let out = home.cmd(&["stop"]).output().unwrap();
    let start = Instant::now();
    while proc.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(40));
    }
    let ended = proc.try_wait().unwrap().is_some();
    if !ended {
        let _ = proc.kill();
    }
    let _ = proc.wait();
    assert!(out.status.success() && ended, "{out:?}");
}

#[test]
fn reconnect_uses_independent_runtime() {
    let home = Home::new();
    let first = home.up();
    let pid = home.runtime_pid();
    assert_ne!(first.pid, pid);
    assert!(home.owns_runtime(pid));
    assert!(!home.owns_runtime(first.pid));
    assert!(!Home::new().owns_runtime(pid));
    assert_eq!(home.json(&["agentd", "ps"]), json!([]));
    assert!(
        Command::new("kill")
            .args(["-KILL", &first.pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let second = home.up();
    assert_ne!(first.pid, second.pid);
    assert_eq!(pid, home.runtime_pid());
    assert_eq!(
        home.json(&["agentd", "images", "--tag", "absent"]),
        json!([])
    );
}

#[test]
fn bindings_are_private_validated_and_stable() {
    let home = Home::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    assert_eq!(home.json(&["volume", "ls"]), json!({}));
    for args in [
        vec!["volume", "bind", "../x", path],
        vec!["volume", "bind", "x", path, "--mode", "invalid"],
    ] {
        assert!(!home.cmd(&args).output().unwrap().status.success());
    }
    home.run(&["volume", "bind", "data", path]);
    assert_eq!(
        home.json(&["volume", "ls"])["data"],
        json!({"host_dir":dir.path().canonicalize().unwrap(),"mode":"ro"})
    );
    assert!(
        !home
            .cmd(&["volume", "bind", "data", path, "--mode", "rw"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

fn script(name: &str, body: &str) -> Value {
    json!({"apiVersion":"agentgenome.io/v1","kind":"Genome","metadata":{"name":name},
 "spec":{"nodes":[{"id":"step","workers":[{"id":"work","goal":"serve","quota":{"maxDepth":2},
 "agents":[{"name":"main","entrypoint":["python3","-u","-c",body]}]}]}]}})
}
impl Home {
    fn install(&self, doc: &Value) {
        let dir = self
            .path()
            .join("packages")
            .join(doc["metadata"]["name"].as_str().unwrap());
        fs::create_dir_all(dir.join("tests")).unwrap();
        fs::write(dir.join("tests/smoke"), "example").unwrap();
        fs::write(dir.join("genome.yaml"), doc.to_string()).unwrap();
    }
    fn until(&self, args: &[&str], ok: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            let response = self.json(args);
            if ok(&response) {
                return response;
            }
            assert!(
                started.elapsed() < Duration::from_secs(14),
                "{args:?} timed out: {response}"
            );
            std::thread::sleep(Duration::from_millis(90));
        }
    }
}
fn fixed_endpoint() -> String {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", socket.local_addr().unwrap())
}

#[test]
fn fixed_service_declaration_cannot_be_overridden_or_zero() {
    use agentgenome::core::protocol::entities::WorkloadPolicy;
    for bad in [
        "http://127.0.0.1:0",
        "http://0.0.0.0:80",
        "http://[::]:99",
        "http://example.org:9000",
    ] {
        assert!(WorkloadPolicy::service_address(bad).is_err(), "{bad}");
    }
    for good in ["127.0.0.1:1234", "[::1]:1234"] {
        assert_eq!(
            WorkloadPolicy::service_address(&format!("http://{good}/path"))
                .unwrap()
                .to_string(),
            good
        );
    }
    let home = Home::new();
    let mut doc = script("fixed", "pass");
    let declared = fixed_endpoint();
    doc["spec"]["policy"] = json!({"endpoint":declared});
    home.install(&doc);
    let result = home
        .cmd(&[
            "daemon",
            "apply",
            "fixed",
            "--service-endpoint",
            "http://127.0.0.1:0",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success(), "port zero accepted");
    assert!(
        !home
            .cmd(&["daemon", "apply", "fixed", "--service-endpoint"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let other = format!(
        "http://127.0.0.1:{}",
        if declared.ends_with(":8001") {
            8002
        } else {
            8001
        }
    );
    let result = home
        .cmd(&["daemon", "apply", "fixed", "--service-endpoint", &other])
        .output()
        .unwrap();
    assert!(!result.status.success(), "package endpoint was overridden");
    assert_eq!(home.json(&["daemon", "ls"]), json!([]));
}

#[test]
fn fixed_service_rejects_wrong_listener_and_occupied_port() {
    for occupied in [false, true] {
        let home = Home::new();
        let held = occupied.then(|| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let endpoint = held.as_ref().map_or_else(fixed_endpoint, |s| {
            format!("http://{}", s.local_addr().unwrap())
        });
        let mut doc = script(
            "wrong",
            "import socket,time\ns=socket.socket()\ns.bind(('127.0.0.2',0))\ns.listen()\ntime.sleep(30)",
        );
        doc["spec"]["policy"] = json!({"endpoint":endpoint});
        home.install(&doc);
        home.run(&["daemon", "apply", "wrong"]);
        home.until(&["daemon", "ls"], |v| v[0]["status"]["phase"] == "failed");
        home.until(&["agentd", "ps"], |v| v == &json!([]));
    }
}

#[test]
fn fixed_service_rejects_bind_failure_even_after_sandbox_rollback() {
    let home = Home::new();
    let mut doc = script("broken", "open('outside.txt','w').write('oops')");
    doc["spec"]["policy"] = json!({"endpoint":fixed_endpoint()});
    home.install(&doc);
    home.run(&["daemon", "apply", "broken"]);
    home.until(&["daemon", "ls"], |v| v[0]["status"]["phase"] == "failed");
    home.until(&["agentd", "ps"], |v| v == &json!([]));
}

fn apply_reader(home: &Home) -> String {
    let draft = home.run(&["draft", "reader"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    id.to_owned()
}

async fn through_sidecar(home: &Home) -> String {
    use agentgenome::core::protocol::entities::RunPhase;
    let rec = home.up();
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(3))
            .unwrap();
    let id = apply_reader(home);
    let start = Instant::now();
    loop {
        let run = client.get_run(&id).await.unwrap();
        if run.status.phase.is_terminal() || start.elapsed() > Duration::from_secs(7) {
            assert_eq!(
                run.status.phase,
                RunPhase::Succeeded,
                "{}",
                client.get_run_trace(&id).await.unwrap()
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(75)).await;
    }
    id
}

// 只替代外部模型。读取真实的节点输入和运行时下发的 stdio 配置，工具与路由均由容器提供。
const QUERY_DRIVER: &str = r#"#!/usr/bin/env python3
import json, os, re, signal, subprocess, sys
from pathlib import Path
from xml.etree import ElementTree

entry = ElementTree.fromstring(sys.stdin.read()).findtext('entry')
if entry == 'inspect grants':
    observed = dict(managed=os.environ['AG_MANAGED_SERVICES'],
                    granted=os.environ['AGENTGENOME_GRANTED_TOOLS'], mcp='--mcp-config' in sys.argv)
    # 空授权没有 merge，回传实际进程收到的授权后等待测试撤销 Run。
    receipt = Path(__file__).parent / os.environ['AGENTGENOME_RUN_ID']
    pending = receipt.with_suffix('.tmp')
    pending.write_text(json.dumps(observed))
    pending.rename(receipt)
    signal.pause()
query = json.loads(entry)
cfg = json.loads(Path(sys.argv[sys.argv.index('--mcp-config')+1]).read_text())
pod = cfg['mcpServers']['agentgenome_pod']
assert pod['args'] == ['agent-mcp']
assert sys.argv[sys.argv.index('--disallowed-tools')+1] == 'Bash'

def rpc(method, **params):
    request = dict(jsonrpc='2.0', id=1, method=method, params=params)
    reply = subprocess.run([pod['command'], *pod['args']], env=pod['env'],
                           input=json.dumps(request)+'\n', text=True, capture_output=True,
                           check=True, timeout=5)
    return json.loads(reply.stdout)['result']

print(json.dumps(dict(type='system', session_id=pod['env']['AGENTGENOME_AGENT_ID'])))
tools = [t['name'] for t in rpc('tools/list')['tools']]
response = rpc('tools/call', name='call_service', arguments=query)
if not response['isError']:
    if tools.count('call_service') != 1:
        print(json.dumps(dict(type="error", message=f"call_service missing or duplicated: {tools}")))
        sys.exit(1)
    brief = response['structuredContent']
    assert brief['status'] == 200, brief
    kind, version = brief['summary'].split(' · ')[0].split()
    result = dict(name=query['payload']['name'], type=kind, version=version, inputs=[], outputs=[])
    for line in brief['checkpoints']:
        direction, key, fmt, required = re.fullmatch(r'(in|out): (\w+) \((\w+)(?:, (required|optional))?\)', line).groups()
        port = dict(key=key, format=fmt)
        if direction == 'in':
            port['required'] = required == 'required'
            result['inputs'].append(port)
        else:
            result['outputs'].append(port)
    result.update(ref.split('=', 1) for ref in brief['refs'])
else:
    result = dict(listed='call_service' in tools, error=response['content'][0]['text'])
Path('selection.json').write_text(json.dumps(result))
merged = rpc('tools/call', name='merge', arguments=dict(summary='query', seal_pod=True,
             output_files=dict(selection='selection.json')))
assert not merged['isError'], merged
print(json.dumps(dict(type='result', result='query')))
"#;

fn write_report_kit(dir: &Path) {
    fs::create_dir_all(dir.join("spec")).unwrap();
    fs::write(
        dir.join("genome.yaml"),
        r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata:
  name: report-kit
  version: 0.1.0
  description: Assemble a Markdown report from a feature spec and optional JSON records
spec:
  io:
    inputs: [feature_spec, acceptance_slot, work_result]
    outputs: {delivery_report: {fromNode: assemble, key: delivery_report}}
  nodes:
    - id: assemble
      inputs:
        feature_spec: {fromRunInput: feature_spec}
        acceptance_slot: {fromRunInput: acceptance_slot}
        work_result: {fromRunInput: work_result}
      contract: {verifier: spec/verify_report.py, requiredOutputs: [delivery_report]}
      workers:
        - id: writer
          goal: Append the supplied records to the feature spec
          quota: {maxDepth: 2}
          agents:
            - name: render
              entrypoint: [sh, -ec, 'cat inputs/feature_spec > report.md; for f in inputs/acceptance_slot inputs/work_result; do if test -f "$f"; then echo >> report.md; cat "$f" >> report.md; fi; done']
              inputs:
                - {key: feature_spec, path: inputs/feature_spec, format: markdown, required: true}
                - {key: acceptance_slot, path: inputs/acceptance_slot, format: json, required: false}
                - {key: work_result, path: inputs/work_result, format: json, required: false}
              outputs: [{key: delivery_report, path: report.md, format: markdown}]
"#,
    )
    .unwrap();
    fs::write(
        dir.join("USAGE.md"),
        r#"report-kit assembles a Markdown report from a feature spec and optional records.

## 1. 直接使用
> Run report-kit with the attached feature spec.

## 2. 输入内容
| Input | Content |
|---|---|
| feature_spec | Required Markdown spec |
| acceptance_slot | Optional JSON acceptance record |
| work_result | Optional JSON result |

## 3. 执行流程
┌──────────┐
│ assemble │ → report.md
└──────────┘

## 4. 最终产物
delivery_report contains the spec followed by any supplied records in input order.
"#,
    )
    .unwrap();
    fs::write(
        dir.join("spec/verify_report.py"),
        r#"#!/usr/bin/env python3
import sys
from pathlib import Path

root = Path(sys.argv[1])
spec = root / 'inputs/feature_spec'
report = root / 'report.md'
if not spec.is_file() or not report.is_file():
    sys.exit(1)
parts = [spec.read_bytes()]
for key in ('acceptance_slot', 'work_result'):
    record = root / 'inputs' / key
    if record.is_file():
        parts.append(record.read_bytes())
sys.exit(0 if parts[0].strip() and report.read_bytes() == b'\n'.join(parts) else 1)
"#,
    )
    .unwrap();
    for (case, report) in [("pass", "# Export"), ("fail", "# Import")] {
        let sample = dir.join("tests/smoke").join(case);
        fs::create_dir_all(sample.join("inputs")).unwrap();
        fs::write(sample.join("inputs/feature_spec"), "# Export").unwrap();
        fs::write(sample.join("report.md"), report).unwrap();
    }
}

async fn start_agent_hub(home: &Home) -> (String, String) {
    use agentgenome::cli::packages::install_package_dir;
    use std::os::unix::fs::PermissionsExt;

    let root = home.path();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples");
    let profile = Default::default();
    let report = root.join("report-kit");
    write_report_kit(&report);
    install_package_dir(&root.join(".agentgenome"), &report, &profile).unwrap();
    install_package_dir(root, &examples.join("agent-hub"), &profile).unwrap();
    let hub = root.join("packages/agent-hub");
    let catalog = root.join("catalog");
    assert!(
        Command::new("python3")
            .env("HOME", root)
            .arg("-IB")
            .arg(hub.join("prepare.py"))
            .arg("--home")
            .arg(root)
            .arg(&catalog)
            .status()
            .unwrap()
            .success()
    );
    let entries: Value =
        serde_json::from_slice(&fs::read(catalog.join("catalog.json")).unwrap()).unwrap();

    // 固定 endpoint 禁止 CLI 覆盖，只改临时包的端口，保留原包 /channel 与所有挂载。
    let manifest = hub.join("genome.yaml");
    let source = fs::read_to_string(&manifest).unwrap();
    let endpoint = format!("{}/channel", fixed_endpoint());
    assert!(source.contains("http://127.0.0.1:18732/channel"));
    fs::write(
        manifest,
        source.replace("http://127.0.0.1:18732/channel", &endpoint),
    )
    .unwrap();

    let driver = root.join("qodercli");
    fs::write(&driver, QUERY_DRIVER).unwrap();
    fs::set_permissions(driver, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:{}", root.display(), std::env::var("PATH").unwrap());
    let up = home
        .cmd(&["up"])
        .env("PATH", path)
        .env_remove("AG_MANAGED_SERVICES")
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "{}",
        String::from_utf8_lossy(&up.stderr)
    );
    home.run(&[
        "volume",
        "bind",
        "hub-catalog",
        catalog.to_str().unwrap(),
        "--mode",
        "ro",
    ]);
    let daemon = home.json(&["daemon", "apply", "agent-hub"]);
    let id = daemon["run_id"].as_str().unwrap();
    let rec = read_record(root).unwrap();
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(3))
            .unwrap();
    wait_teacher(&client, id, "running", 1).await;
    (
        id.to_owned(),
        entries["report-kit"]["sha256_16"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

#[tokio::test]
async fn agent_hub_contract_teacher() {
    use std::{io::Write, process::Stdio};
    let home = Home::new();
    let (id, digest) = start_agent_hub(&home).await;
    let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"ag_channel","arguments":{"run_id":id,"msg_id":"contract","action":"send",
        "kind":"query","mode":"exact","payload":{"name":"report-kit"}}}});
    let mut mcp = home
        .cmd(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(mcp.stdin.take().unwrap(), "{msg}").unwrap();
    let out = mcp.wait_with_output().unwrap();
    assert!(out.status.success());
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let brief = &reply["result"]["structuredContent"];
    assert_eq!(brief["status"], 200, "{reply}");
    let size = serde_json::to_vec(brief).unwrap().len();
    assert!(size <= 2048);
    eprintln!("{id} ag_channel {size}B {brief}");
    assert_eq!(
        brief["summary"],
        "sop 0.1.0 · Assemble a Markdown report from a feature spec and optional JSON records"
    );
    assert_eq!(
        brief["checkpoints"],
        json!([
            "in: feature_spec (markdown, required)",
            "in: acceptance_slot (json, optional)",
            "in: work_result (json, optional)",
            "out: delivery_report (markdown)"
        ])
    );
    assert_eq!(
        brief["refs"],
        json!([
            format!("sha256_16={digest}"),
            "usage=source/report-kit/USAGE.md"
        ])
    );
    home.run(&["daemon", "stop", &id]);
}

#[tokio::test]
async fn agent_hub_contract_empty_worker_cannot_self_grant() {
    let home = Home::new();
    let (id, _) = start_agent_hub(&home).await;
    let rec = read_record(home.path()).unwrap();
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(3))
            .unwrap();
    home.install(&json!({"apiVersion":"agentgenome.io/v1","kind":"Genome","metadata":{"name":"reader"},
        "spec":{"runtime":{"backend":"qoder","model":"dfmodel","requireExactModel":true},
            "policy":{"uses":["agent-hub"]},
            "nodes":[{"id":"query","workers":[{"id":"select","goal":"Inspect grants","quota":{"maxDepth":2,"maxWallSecs":30},
                "permissions":{"allowShell":false,"allowedTools":[]},
                "agents":[{"name":"reader","ref":"reader.md"}]}]}]}}));
    let mut observations = Vec::new();
    for tool in ["call_service", "call_service:agent-hub"] {
        let card = format!(
            "---\nname: reader\nrole: researcher\nprimitives: [\"{tool}\"]\n---\ninspect grants\n"
        );
        fs::write(home.path().join("packages/reader/reader.md"), card).unwrap();
        let run = apply_reader(&home);
        let receipt = home.path().join(&run);
        let start = Instant::now();
        while !receipt.is_file() {
            assert!(
                start.elapsed() < Duration::from_secs(7),
                "{run} missing grant receipt"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let observed: Value = serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
        let trace = client.get_run_trace(&run).await.unwrap();
        let agent = &trace["nodes"][0]["workers"][0]["agents"][0];
        assert_eq!(agent["spec"]["granted_tools"], json!([tool]));
        let targets = agent["spec"]["relation"]["allowed_targets"]
            .as_array()
            .unwrap();
        assert!(
            targets
                .iter()
                .any(|t| t.as_str().unwrap().starts_with("agent-hub="))
        );
        client
            .set_run_desired(
                &run,
                agentgenome::core::protocol::entities::DesiredRunState::Cancelled,
                trace["run"]["meta"]["revision"].as_u64().unwrap(),
            )
            .await
            .unwrap();
        eprintln!("{run} requested={tool} received={observed}");
        observations.push(observed);
    }
    let denied = json!({"managed":"1","granted":"","mcp":false});
    assert_eq!(observations, [denied.clone(), denied]);
    home.run(&["daemon", "stop", &id]);
}

#[tokio::test]
async fn agent_hub_contract_query_node_and_sidecar_denial() {
    let home = Home::new();
    let (id, digest) = start_agent_hub(&home).await;
    let mut reader = json!({"apiVersion":"agentgenome.io/v1","kind":"Genome","metadata":{"name":"reader"},
        "spec":{"runtime":{"backend":"qoder","model":"dfmodel","requireExactModel":true},
            "io":{"outputs":{"selection":{"fromNode":"query","key":"selection"}}},
            "nodes":[{"id":"query","contract":{"verifier":"spec/verify_selection.py","requiredOutputs":["selection"]},
              "workers":[{"id":"select","goal":"Query the contract and seal the selection","quota":{"maxDepth":2,"maxWallSecs":30},
                "permissions":{"allowShell":false,"allowMerge":true},
                "agents":[{"name":"reader","ref":"agents/reader.md","outputs":[
                    {"key":"selection","path":"selection.json","format":"json"}]}]}]}]}});
    let pkg = home.path().join("packages/reader");
    fs::create_dir_all(pkg.join("agents")).unwrap();
    fs::create_dir_all(pkg.join("spec")).unwrap();
    let card = r#"---
name: reader
role: researcher
host_tools: [Write]
primitives: ["{tool}", merge]
write_paths: [selection.json]
io:
  outputs: [selection.json]
---
{"service":"agent-hub","payload":{"kind":"query","name":"report-kit"}}
"#;
    for (allowed, tool) in [
        (false, "call_service"),
        (true, "call_service"),
        (true, "call_service:agent-hub"),
    ] {
        fs::write(pkg.join("agents/reader.md"), card.replace("{tool}", tool)).unwrap();
        reader["spec"]["nodes"][0]["workers"][0]["permissions"]["allowedTools"] =
            json!([tool, "merge"]);
        if allowed {
            reader["spec"]["policy"] = json!({"uses":["agent-hub"]});
        }
        home.install(&reader);
        let check = if allowed {
            r#"assert s['name'] == 'report-kit' and s['type'] == 'sop' and s['version'] == '0.1.0'
assert s['inputs'] == [dict(key='feature_spec', format='markdown', required=True),
                       dict(key='acceptance_slot', format='json', required=False),
                       dict(key='work_result', format='json', required=False)]
assert s['outputs'] == [dict(key='delivery_report', format='markdown')]
assert s['usage'] == 'source/report-kit/USAGE.md'
"#
        } else {
            "assert not s['listed'] and 'HTTP 403' in s['error']"
        };
        let verifier = format!(
            r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
s = json.loads((Path(sys.argv[1]) / 'selection.json').read_text())
{check}
"#
        );
        fs::write(pkg.join("spec/verify_selection.py"), verifier).unwrap();
        let run = through_sidecar(&home).await;
        home.run(&["export", &run, "--out", &run]);
        let selection: Value =
            serde_json::from_slice(&fs::read(home.path().join(&run).join("selection")).unwrap())
                .unwrap();
        if allowed {
            assert_eq!(selection["sha256_16"], digest);
        } else {
            assert_eq!(selection["listed"], false);
            assert!(
                selection["error"].as_str().unwrap().contains("HTTP 403"),
                "{selection}"
            );
        }
        let audit = fs::read_to_string(home.path().join("agentd/audit.jsonl")).unwrap();
        let decisions: Vec<_> = audit
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .filter(|v| {
                v["container"] == format!("{run}:query:select:reader") && v["target"] == "agent-hub"
            })
            .map(|v| v["allowed"].clone())
            .collect();
        assert_eq!(decisions, [allowed], "{audit}");
        eprintln!(
            "{run} Succeeded, agent-hub tool={tool} allowed={allowed}, selection={selection}"
        );
    }
    home.run(&["daemon", "stop", &id]);
}

#[tokio::test]
async fn hub_restart_volume_and_stop() {
    let home = Home::new();
    let data = tempfile::tempdir().unwrap();
    fs::write(data.path().join("seed"), "hub").unwrap();
    home.run(&[
        "volume",
        "bind",
        "cache",
        data.path().to_str().unwrap(),
        "--mode",
        "rw",
    ]);
    let endpoint = fixed_endpoint();
    let mut hub = script(
        "hub",
        r#"import time, os, socketserver
assert open('volumes/cache/seed').read() == 'hub'
from http.server import BaseHTTPRequestHandler,HTTPServer
class LocalHTTP(HTTPServer):
 def server_bind(self):
  socketserver.TCPServer.server_bind(self)
  self.server_name,self.server_port=self.server_address[:2]
class Hub(BaseHTTPRequestHandler):
 def address_string(self):
  return self.client_address[0]
 def do_GET(self):
  self.send_response(200)
  self.end_headers()
  self.wfile.write(b'hub-ready')
 def do_POST(self):
  self.do_GET()
server=LocalHTTP((os.environ['AG_SERVICE_HOST'],int(os.environ['AG_SERVICE_PORT'])), Hub)
assert os.environ['AG_SERVICE_ENDPOINT'].endswith(':'+str(server.server_port))
server.serve_forever()"#,
    );
    hub["spec"]["policy"] = json!({"soft_quota":true});
    hub["spec"]["nodes"][0]["workers"][0]["agents"][0]["tags"] = json!(["server"]);
    home.install(&hub);
    let mut reader = script(
        "reader",
        r#"import os,urllib.request
req=urllib.request.Request(os.environ['AGENTGENOME_ENDPOINT']+'/v1/data/hub',data=b'{}',headers={'Authorization':'Bearer '+os.environ['AGENTGENOME_TOKEN']})
assert urllib.request.urlopen(req,timeout=3).read()==b'hub-ready'"#,
    );
    reader["spec"]["policy"] = json!({"uses":["hub"]});
    home.install(&reader);
    let id = home.json(&[
        "daemon",
        "apply",
        "hub",
        "--volume",
        "cache",
        "--service-endpoint",
        &endpoint,
    ])["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let list = home.json(&["daemon", "ls"]);
    assert_eq!(list[0]["meta"]["id"], id);
    assert_eq!(list[0]["spec"]["policy"]["soft_quota"], true);
    assert_eq!(list[0]["spec"]["policy"]["volumes"], json!(["cache"]));
    let ps = ["agentd", "ps", "--tag", "server"];
    let first = home.until(&ps, |v| {
        v[0]["state"] == "running" && v[0]["pid"].is_number()
    });
    let duplicate = home
        .cmd(&[
            "daemon",
            "apply",
            "hub",
            "--volume",
            "cache",
            "--service-endpoint",
            &fixed_endpoint(),
        ])
        .output()
        .unwrap();
    assert!(!duplicate.status.success(), "second live service admitted");
    assert!(
        String::from_utf8_lossy(&duplicate.stderr).contains("service already deployed"),
        "{duplicate:?}"
    );
    let pid = first[0]["pid"].as_u64().unwrap();
    let check_hub = |c: &Value| {
        use std::io::{Read, Write};
        let addr = endpoint.strip_prefix("http://").unwrap();
        let started = Instant::now();
        let mut sock = loop {
            if let Ok(sock) = std::net::TcpStream::connect(addr) {
                break sock;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "no listener at {addr} for {c}"
            );
            std::thread::sleep(Duration::from_millis(30));
        };
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        sock.write_all(b"GET /health HTTP/1.0\r\n\r\n").unwrap();
        let mut reply = String::new();
        sock.read_to_string(&mut reply).unwrap();
        assert!(reply.ends_with("hub-ready"));
    };
    check_hub(&first[0]);
    through_sidecar(&home).await;
    let control = home.up();
    assert!(
        Command::new("kill")
            .args(["-KILL", &control.pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    home.up();
    assert_eq!(home.json(&ps)[0]["pid"], pid);
    through_sidecar(&home).await;
    let now = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let next = home.until(&ps, |v| {
        v.as_array()
            .unwrap()
            .iter()
            .any(|c| c["pid"].is_number() && c["pid"] != pid)
    });
    assert!(now.elapsed() >= Duration::from_millis(900), "{next}");
    check_hub(
        next.as_array()
            .unwrap()
            .iter()
            .find(|c| c["pid"].is_number())
            .unwrap(),
    );
    through_sidecar(&home).await;
    let control_endpoint = home.up().endpoint;
    let view = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("{control_endpoint}/trace/view/runs/{id}/trace"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(view["result"]["metrics"]["phases"][0]["brief"], Value::Null);
    home.run(&["daemon", "stop", &id]);
    home.until(&ps, |v| v == &json!([]));
    assert_eq!(
        home.json(&["daemon", "ls"])[0]["status"]["phase"],
        "cancelled"
    );
    let new_address = loop {
        let next = fixed_endpoint();
        if next != endpoint {
            break next.replace("127.0.0.1", "localhost");
        }
    };
    hub["spec"]["policy"]["endpoint"] = json!(new_address);
    home.install(&hub);
    let new_id = home.json(&["daemon", "apply", "hub", "--volume", "cache"])["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_id, id);
    home.until(&ps, |v| v[0]["state"] == "running");
    through_sidecar(&home).await;
    home.run(&["daemon", "stop", &new_id]);
    home.until(&ps, |v| v == &json!([]));
}

fn grant(doc: &mut Value, key: &str) {
    let worker = &mut doc["spec"]["nodes"][0]["workers"][0];
    worker["permissions"] = json!({"allowedTools":[key]});
    worker["agents"][0]["primitives"] = json!([key]);
}
#[test]
fn compiler_requires_explicit_script_target_and_permission() {
    let home = Home::new();
    let compile = |doc: &Value| {
        home.install(doc);
        home.cmd(&["compile", "parent"]).output().unwrap()
    };
    let mut doc = script("parent", "print(1)");
    for ok_key in ["invoke_sop:child", "mention", "query_memory", "put_memory"] {
        grant(&mut doc, ok_key);
        assert!(compile(&doc).status.success(), "{ok_key}");
    }
    for key in [
        "*",
        "invoke_sop:*",
        "invoke_sop:",
        "invoke_sop:../child",
        "invoke_sop:bad name",
        "merge",
    ] {
        let mut invalid = doc.clone();
        grant(&mut invalid, key);
        assert!(!compile(&invalid).status.success(), "{key}");
    }
    doc["spec"]["nodes"][0]["workers"][0]["permissions"]["allowedTools"] = json!(["*"]);
    assert!(!compile(&doc).status.success());
    let agent = &mut doc["spec"]["nodes"][0]["workers"][0]["agents"][0];
    agent.as_object_mut().unwrap().remove("entrypoint");
    agent["ref"] = json!("agent.md");
    fs::write(
        home.path().join("packages/parent/agent.md"),
        "---\nname: main\nrole: writer\n---\nSolve",
    )
    .unwrap();
    let out = compile(&doc);
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("primitives"),
        "{out:?}"
    );
}

#[tokio::test]
async fn gated_child_wakes_idle_session_after_restart() {
    check_gated_child(false).await;
}
#[tokio::test]
async fn teacher_approves_gated_child_after_restart() {
    check_gated_child(true).await;
}
async fn check_gated_child(teacher: bool) {
    let home = Home::new();
    let mut child = script("child", "print('child ok')");
    child["spec"]["nodes"][0]["startGate"] = json!("Check inputs");
    child["spec"]["policy"] = json!({"uses":["forbidden"],"volumes":["unbound"]});
    child["spec"]["io"] = json!({"inputs":["question"]});
    home.install(&child);
    let mut parent = script(
        "parent",
        r#"import json,os,sys,urllib.request,urllib.error
def call(key,wait):
 body=json.dumps(dict(tool='invoke_sop',package=key,inputs={'question':'text'},wait=wait)).encode()
 req=urllib.request.Request(os.environ['AGENTGENOME_ENDPOINT']+'/v1/agent/tool',data=body,headers={'Content-Type':'application/json','Authorization':'Bearer '+os.environ['AGENTGENOME_TOKEN']})
 return json.load(urllib.request.urlopen(req,timeout=4))
if os.environ['AG_INPUT_SEQ']=='1':
 try:
  call('forbidden',False)
  raise RuntimeError('unexpected access')
 except urllib.error.HTTPError as e:
  assert e.code==403
 print(call('child',True)['run_id'])
 try:
  call('child',True)
  raise RuntimeError('second wait should be rejected')
 except urllib.error.HTTPError as e:
  assert e.code==409
else:
 incoming=json.load(sys.stdin)
 assert incoming['brief']['status']==200, incoming
 assert call('child',False)['run_id']
 open('final.md','w').write('complete')
 print(json.dumps(dict(kind="Report",status=200,summary=os.environ['AG_SESSION_ID'])))"#,
    );
    grant(&mut parent, "invoke_sop:child");
    parent["spec"]["nodes"][0]["workers"][0]["agents"][0]["outputs"] =
        json!([{"key":"final","path":"final.md","format":"markdown","required":true}]);
    home.install(&parent);
    let record = home.up();
    let draft = home.run(&["draft", "parent"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    let gates = home.until(&["gates", id], |v| v[0]["prompt"] == "Check inputs");
    let child_id = gates[0]["run_id"].as_str().unwrap();
    let node = gates[0]["node_id"].as_str().unwrap();
    let idle = home.until(&["agentd", "ps"], |v| v[0]["state"] == "idle");
    let aid = idle[0]["container_id"].as_str().unwrap();
    let session = idle[0]["session_id"].as_str().unwrap();
    let wid = aid.rsplit_once(':').unwrap().0;
    let plain = format!("agent|{id}|{wid}|{aid}");
    let old = agentgenome::core::api::invocation_token(id, wid, aid);
    // Establish that this is a genuine credential on its issuing control plane.
    let issuer = tempfile::tempdir().unwrap();
    let local =
        agentgenome::cli::bootstrap::launch_system(agentgenome::cli::bootstrap::BootstrapConfig {
            data_dir: issuer.path().into(),
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            publisher_token: "test-publisher".into(),
            extra_runtimes: Default::default(),
        })
        .await
        .unwrap();
    let signed = agentgenome::core::client::CoreClient::new(
        local.server.endpoint.clone(),
        old.clone(),
        Duration::from_secs(3),
    )
    .unwrap();
    assert_eq!(
        signed.get_run(id).await.unwrap_err().code,
        agentgenome::ErrorCode::NotFound
    );
    let mut tampered = old.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == '0' { '1' } else { '0' });
    let rejected = |endpoint: String, token: String| async move {
        let resp=reqwest::Client::builder().no_proxy().build().unwrap().post(format!("{endpoint}/v1/agent/tool")).bearer_auth(token)
     .json(&json!({"tool":"invoke_sop","package":"child","inputs":{"question":"x"},"wait":true})).send().await.unwrap();
        assert_eq!(resp.status(), 401);
    };
    let downgraded = agentgenome::core::client::CoreClient::new(
        record.endpoint.clone(),
        plain.clone(),
        Duration::from_secs(3),
    )
    .unwrap();
    assert_eq!(
        downgraded.get_run(id).await.unwrap_err().code,
        agentgenome::ErrorCode::Unauthorized
    );
    rejected(record.endpoint.clone(), plain).await;
    rejected(local.server.endpoint.clone(), tampered).await;
    local.server.shutdown();
    // Restart the actual issuing service with its existing database under a new process key.
    let mut replacement = Command::new(env!("CARGO_BIN_EXE_agentgenome"))
        .args([
            "serve",
            "--bind",
            local.server.endpoint.trim_start_matches("http://"),
            "--data-dir",
        ])
        .arg(issuer.path())
        .env("HOME", issuer.path())
        .env("AGENTGENOME_HOME", issuer.path())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !signed.health().await.unwrap_or(false) && start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    let status = signed.get_run(id).await;
    let _ = replacement.kill();
    let _ = replacement.wait();
    if let Ok(pid) = fs::read_to_string(issuer.path().join("agentd.pid")) {
        let _ = Command::new("kill").arg(pid).status();
    }
    assert_eq!(
        status.unwrap_err().code,
        agentgenome::ErrorCode::Unauthorized
    );
    assert!(
        Command::new("kill")
            .args(["-KILL", &record.pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let new = home.up();
    rejected(new.endpoint.clone(), old).await;
    assert_eq!(home.json(&["agentd", "ps"])[0]["session_id"], session);
    let client =
        agentgenome::core::client::CoreClient::new(new.endpoint, new.token, Duration::from_secs(3))
            .unwrap();
    let run = client.get_run(child_id).await.unwrap();
    assert_eq!(run.spec.parent_run_id.as_deref(), Some(id));
    assert!(
        client
            .set_run_desired(
                child_id,
                agentgenome::core::protocol::entities::DesiredRunState::Running,
                run.meta.revision
            )
            .await
            .is_err()
    );
    assert_eq!(run.spec.waiting_agent_id.as_deref(), Some(aid));
    assert_eq!(run.spec.invocation.as_ref().unwrap().turn_seq, 1);
    assert!(run.spec.policy.volumes.is_empty() && run.spec.policy.uses.is_empty());
    assert_eq!(
        client
            .get_artifact(&run.spec.inputs["question"])
            .await
            .unwrap(),
        b"text"
    );
    assert!(
        !home
            .cmd(&["gates", id, "--approve", "other"])
            .output()
            .unwrap()
            .status
            .success()
    );
    if teacher {
        let scoped = &client;
        let pending = scoped.teacher(id, None).await.unwrap();
        let approve = json!({"action":"approve","msg_id":"child","node_id":node,"expected_revision":pending["pending_gates"][0]["revision"]});
        assert!(scoped.teacher("wrong", Some(&approve)).await.is_err());
        assert_eq!(
            scoped.teacher(id, Some(&approve)).await.unwrap()["run_id"],
            child_id
        );
    } else {
        home.run(&["gates", id, "--approve", node]);
    }

    let start = Instant::now();
    loop {
        let trace = client.get_run_trace(id).await.unwrap();
        if trace["run"]["status"]["phase"] == "succeeded" {
            let sync = &trace["nodes"][0]["workers"][0]["agents"][0]["status"]["sync"];
            assert_eq!(sync["input_seq"], 2);
            assert_eq!(sync["session_id"], session);
            assert_eq!(sync["last_exit"]["code"], 0);
            assert_eq!(sync["last_exit"]["output"]["artifacts"]["final"]["size"], 8);
            assert_eq!(sync["last_exit"]["output"]["brief"]["status"], 200);
            assert_eq!(sync["last_exit"]["output"]["brief"]["summary"], session);
            assert_eq!(trace["children"].as_array().unwrap().len(), 2);
            assert_eq!(trace["pending_gates"].as_array().unwrap().len(), 1);
            assert_ne!(trace["pending_gates"][0]["run_id"], child_id);
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(12)
                && trace["run"]["status"]["phase"] != "failed",
            "{trace}"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

#[test]
fn failed_daemon_initialization_is_not_retried_forever() {
    let home = Home::new();
    let data = tempfile::tempdir().unwrap();
    home.run(&[
        "volume",
        "bind",
        "unavailable",
        data.path().to_str().unwrap(),
    ]);
    drop(data);
    home.install(&script("noinit", "print(1)"));
    home.run(&["daemon", "apply", "noinit", "--volume", "unavailable"]);
    home.until(&["daemon", "ls"], |v| v[0]["status"]["phase"] == "failed");
    assert_eq!(home.json(&["agentd", "ps"]), json!([]));
}

#[tokio::test]
async fn trace_restricts_body_and_reads_live_then_archived_events() {
    let home = Home::new();
    let mut doc = script(
        "trace",
        r#"import json,time
open('report.txt','w').write('清单'*2000)
print(json.dumps(dict(kind='Report',status=200,summary='ready',checkpoints=['ok'],refs=['report','report.txt'])))
time.sleep(1)"#,
    );
    doc["spec"]["nodes"][0]["workers"][0]["agents"][0]["outputs"] =
        json!([{"key":"report","path":"report.txt","format":"markdown"}]);
    home.install(&doc);
    let rec = home.up();
    let draft = home.run(&["draft", "trace"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    let ps = home.until(&["agentd", "ps"], |v| v[0]["state"] == "running");
    let aid = ps[0]["container_id"].as_str().unwrap();
    let events = format!("{}/trace/view/agents/{aid}/events", rec.endpoint);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let start = Instant::now();
    let page = loop {
        let resp = client.get(&events).send().await.unwrap();
        assert!(resp.status().is_success(), "{}", resp.status());
        let page = resp.json::<Value>().await.unwrap();
        if page["result"]["text"].as_str().unwrap().contains("ready") {
            break page;
        }
        assert!(start.elapsed() < Duration::from_secs(4));
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    assert_eq!(page["result"]["source"], "live");
    let pos = page["result"]["next"].as_u64().unwrap();
    assert!(pos > 0);
    home.until(&["agentd", "ps"], |v| v == &json!([]));
    let more = client
        .get(&events)
        .query(&[("cursor", pos)])
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(more["result"]["source"], "archive");
    assert!(more["result"]["next"].as_u64().unwrap() > pos);
    let body = format!("{}/trace/view/nodes/{id}:step/body", rec.endpoint);
    let content = client
        .get(&body)
        .query(&[("key", "report")])
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(content["result"]["text"], "清单".repeat(2000));
    let by_path = client
        .get(&body)
        .query(&[("key", "report.txt")])
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(by_path, content);
    for bad in ["../daemon.json", "http://127.0.0.1/", "unbound"] {
        assert!(
            !client
                .get(&body)
                .query(&[("key", bad)])
                .send()
                .await
                .unwrap()
                .status()
                .is_success()
        );
    }
    let metrics = client
        .get(format!("{}/trace/view/runs/{id}/trace", rec.endpoint))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        metrics["result"]["metrics"]["phases"][0]["brief"]["status"],
        200
    );
    assert!(!metrics.to_string().contains("清单"));
}

#[test]
fn manual_agentd_is_adopted_without_another_runtime() {
    let home = Home::new();
    let mut manual = home.cmd(&["agentd", "serve"]).spawn().unwrap();
    struct Guard<'a>(&'a mut std::process::Child);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let guard = Guard(&mut manual);
    let start = Instant::now();
    while !home.path().join("agentd.sock").exists() {
        assert!(start.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(20));
    }
    home.up();
    assert!(!home.path().join("data/agentd.sock").exists());
    assert!(!home.path().join("agentd.pid").exists());
    assert_eq!(home.json(&["agentd", "ps"]), json!([]));
    home.run(&["stop"]);
    assert!(guard.0.try_wait().unwrap().is_none());
    let control = home.up();
    drop(guard);
    assert_eq!(home.up().pid, control.pid);
    assert!(home.runtime_pid() > 1);
    assert_eq!(home.json(&["agentd", "ps"]), json!([]));
}
#[tokio::test]
async fn missing_volume_fails_ordinary_run_in_clean_home() {
    let home = Home::new();
    let mut doc = script("missing", "print(1)");
    doc["spec"]["policy"] = json!({"volumes":["missing"]});
    home.install(&doc);
    let rec = home.up();
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(3))
            .unwrap();
    let draft = home.run(&["draft", "missing"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    let start = Instant::now();
    while !client.get_run(id).await.unwrap().status.phase.is_terminal() {
        assert!(start.elapsed() < Duration::from_secs(6));
        tokio::time::sleep(Duration::from_millis(90)).await;
    }
    let trace = client.get_run_trace(id).await.unwrap();
    assert_eq!(
        trace["nodes"][0]["workers"][0]["worker"]["status"]["failure_reason"],
        "unbound volume"
    );
}

#[tokio::test]
async fn invocation_obeys_sender_boundary_and_final_file_contract() {
    for (step, expected) in [
        ("raise SystemExit(1)", "cancelled"),
        (
            "print(json.dumps(dict(kind='Report',status=500,summary='reject')))",
            "cancelled",
        ),
        ("open('bad','w').write('x')", "cancelled"),
        ("pass", "succeeded"),
    ] {
        let home = Home::new();
        home.install(&script("child", "print('ok')"));
        let mut caller = script(
            "caller",
            &format!(
                r#"import os,json,urllib.request
if os.environ['AG_INPUT_SEQ']=='1':
 body=json.dumps(dict(tool='invoke_sop',package='child',wait=True)).encode()
 req=urllib.request.Request(os.environ['AGENTGENOME_ENDPOINT']+'/v1/agent/tool',data=body,headers={{'Content-Type':'application/json','X-Agent-Input-Seq':'999','Authorization':'Bearer '+os.environ['AGENTGENOME_TOKEN']}})
 assert json.load(urllib.request.urlopen(req,timeout=5))['run_id']
 {step}"#
            ),
        );
        grant(&mut caller, "invoke_sop:child");
        caller["spec"]["nodes"][0]["workers"][0]["agents"][0]["outputs"] =
            json!([{"key":"final","path":"final.md","format":"markdown","required":true}]);
        home.install(&caller);
        let rec = home.up();
        let client = agentgenome::core::client::CoreClient::new(
            rec.endpoint,
            rec.token,
            Duration::from_secs(3),
        )
        .unwrap();
        let draft = home.run(&["draft", "caller"]);
        let id = draft
            .split("run_id=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        home.run(&["apply", id]);
        let start = Instant::now();
        loop {
            let trace = client.get_run_trace(id).await.unwrap();
            if trace["run"]["status"]["phase"] == "failed"
                && trace["children"][0]["status"].is_string()
            {
                let cid = trace["children"][0]["run_id"].as_str().unwrap();
                let child = client.get_run_trace(cid).await.unwrap();
                if child["run"]["status"]["phase"] == expected {
                    assert_eq!(child["run"]["spec"]["invocation"]["turn_seq"], 1);
                    if expected == "cancelled" {
                        assert_eq!(child["nodes"][0]["workers"], json!([]));
                        assert!(child["run"]["spec"]["waiting_agent_id"].is_null());
                        assert_eq!(
                            trace["nodes"][0]["workers"][0]["agents"][0]["status"]["sync"]["input_seq"],
                            1
                        );
                    } else {
                        let sync = &trace["nodes"][0]["workers"][0]["agents"][0]["status"]["sync"];
                        assert_eq!(sync["input_seq"], 2);
                        assert!(
                            sync["last_exit"]["reason"]
                                .as_str()
                                .unwrap()
                                .contains("missing IO final")
                        );
                    }
                    break;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(9),
                "timeout {step}: {}",
                trace["children"]
            );
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    }
}
#[tokio::test]
async fn downstream_gate_is_not_approvable_before_its_inputs() {
    let home = Home::new();
    let mut doc = script("guarded", "print(1)");
    let mut downstream = doc["spec"]["nodes"][0].clone();
    downstream["id"] = json!("second");
    downstream["startGate"] = json!("second");
    doc["spec"]["nodes"][0]["startGate"] = json!("first");
    doc["spec"]["nodes"]
        .as_array_mut()
        .unwrap()
        .push(downstream);
    doc["spec"]["edges"] = json!([{"from":["step"],"to":["second"],"when":200}]);
    home.install(&doc);
    let rec = home.up();
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(3))
            .unwrap();
    let draft = home.run(&["draft", "guarded"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    let trace = client.get_run_trace(id).await.unwrap();
    let second = &trace["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node"]["spec"]["name"] == "second")
        .unwrap()["node"];
    assert!(
        client
            .approve_gate(
                second["meta"]["id"].as_str().unwrap(),
                second["meta"]["revision"].as_u64().unwrap()
            )
            .await
            .is_err()
    );
    assert_eq!(home.json(&["gates", id]).as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn revision_reads_checker_artifact_not_the_workers_previous_file() {
    let home = Home::new();
    let mut doc = script(
        "cycle",
        r#"import json,time,os
if os.environ['AG_INPUT_SEQ']!='1': time.sleep(3)
open('report.md','w').write('old')
print(json.dumps(dict(kind='Report',status=200,summary='worker',refs=['report'])))"#,
    );
    let mut judge = script(
        "judge",
        r#"import json
open('report.md','w').write('new')
print(json.dumps(dict(kind='Verdict',status=300,summary='judge',refs=['report'])))"#,
    )["spec"]["nodes"][0]
        .clone();
    judge["id"] = json!("judge");
    doc["spec"]["nodes"].as_array_mut().unwrap().push(judge);
    for node in doc["spec"]["nodes"].as_array_mut().unwrap() {
        node["workers"][0]["agents"][0]["outputs"] =
            json!([{"key":"report","format":"markdown","path":"report.md"}]);
    }
    doc["spec"]["edges"] = json!([{"from":["step"],"to":["judge"],"when":200},{"from":["judge"],"to":["step"],"when":300,"max_rounds":1}]);
    home.install(&doc);
    let rec = home.up();
    let draft = home.run(&["draft", "cycle"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let start = Instant::now();
    loop {
        let metrics = client
            .get(format!("{}/trace/view/runs/{id}/trace", rec.endpoint))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let step = metrics["result"]["metrics"]["phases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["title"] == "step")
            .unwrap();
        if step["brief"]["status"] == 300 {
            let body = format!("{}/trace/view/nodes/{id}:step/body", rec.endpoint);
            let resp = client
                .get(&body)
                .query(&[("key", "report")])
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            assert_eq!(resp["result"]["text"], "new");
            assert!(step["ref_versions"]["report"].is_string());
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(8), "{step}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn self_revision_pins_the_first_judges_exact_receipt_after_both_agents_resume() {
    let home = Home::new();
    let mut doc = script("selfcheck", "pass");
    let judge = |name: &str, delay: &str| {
        json!({
      "name":name,"entrypoint":["python3","-c",format!(r#"import time,os,json
if os.environ['AG_INPUT_SEQ']=='2': time.sleep(3)
time.sleep({delay})
print(json.dumps(dict(kind='Verdict',status=300,summary='review',refs=['report']),indent={}))"#,if name=="alpha"{2}else{4})],
      "outputs":[{"key":"report","path":"$stdout","format":"json"}]})
    };
    let worker = &mut doc["spec"]["nodes"][0]["workers"][0];
    worker["agents"] = json!([judge("alpha", "0"), judge("beta", "0.3")]);
    worker["routing"] = json!({"entryAgents":["alpha","beta"]});
    doc["spec"]["edges"] = json!([{"from":["step"],"to":["step"],"when":300,"max_rounds":2}]);
    home.install(&doc);
    let rec = home.up();
    let draft = home.run(&["draft", "selfcheck"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    let client = agentgenome::core::client::CoreClient::new(
        rec.endpoint.clone(),
        rec.token,
        Duration::from_secs(4),
    )
    .unwrap();
    let start = Instant::now();
    loop {
        let trace = client.get_run_trace(id).await.unwrap();
        let agents = &trace["nodes"][0]["workers"][0]["agents"];
        if agents.as_array().is_some_and(|xs| {
            xs.len() == 2
                && xs.iter().all(|a| {
                    a["status"]["sync"]["input_seq"] == 2
                        && a["status"]["sync"]["last_exit"].is_null()
                })
        }) {
            let response = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!(
                    "{}/trace/view/nodes/{id}:step/body?key=report",
                    rec.endpoint
                ))
                .send()
                .await
                .unwrap();
            let value = response.json::<Value>().await.unwrap();
            let text = value["result"]["text"].as_str().unwrap_or_default();
            assert!(
                text.starts_with("{\n  \"kind\""),
                "expected alpha's two-space JSON, got {value}"
            );
            assert_eq!(
                trace["nodes"][0]["node"]["status"]["brief_refs"]["report"]["size"],
                text.len()
            );
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(7), "{agents}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn mention_waits_for_child_and_never_masks_a_failed_receipt() {
    use agentgenome::core::{
        protocol::{entities::*, primitives::*},
        scheduler::*,
    };
    let home = Home::new();
    let mut child = script("child", "pass");
    child["spec"]["nodes"][0]["startGate"] = json!("hold");
    home.install(&child);
    let mut parent = script(
        "parent",
        r#"import json,os,urllib.request
body=json.dumps(dict(tool='invoke_sop',package='child',wait=True)).encode()
req=urllib.request.Request(os.environ['AGENTGENOME_ENDPOINT']+'/v1/agent/tool',data=body,headers={'Content-Type':'application/json','Authorization':'Bearer '+os.environ['AGENTGENOME_TOKEN']})
print(json.load(urllib.request.urlopen(req,timeout=4))['run_id'])"#,
    );
    grant(&mut parent, "invoke_sop:child");
    let worker = &mut parent["spec"]["nodes"][0]["workers"][0];
    worker["agents"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"peer","entrypoint":["python3","-c","pass"]}));
    worker["routing"] = json!({"entryAgents":["main","peer"]});
    home.install(&parent);
    let rec = home.up();
    let draft = home.run(&["draft", "parent"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    let gate = home.until(&["gates", id], |v| v[0]["prompt"] == "hold");
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(3))
            .unwrap();
    let child = client
        .get_run(gate[0]["run_id"].as_str().unwrap())
        .await
        .unwrap();
    // Replay the actual gated Pod in the pure plugin. Scripts cannot grant themselves mention.
    let start = Instant::now();
    let (run, node, mut pod) = loop {
        let mut trace: agentgenome::trace::RunTraceProjection =
            serde_json::from_value(client.get_run_trace(id).await.unwrap()).unwrap();
        let mut node = trace.nodes.pop().unwrap();
        let pod = node.workers.pop().unwrap();
        if pod.agents.len() == 2
            && pod
                .agents
                .iter()
                .all(|a| a.status.delivered_seq == 1 && a.status.phase.is_quiescent())
        {
            break (trace.run, node.node, pod);
        }
        assert!(start.elapsed() < Duration::from_secs(6));
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    pod.agents.sort_by_key(|a| a.spec.name.clone());
    assert_eq!(
        child.spec.waiting_agent_id.as_ref(),
        Some(&pod.agents[0].meta.id)
    );
    let wid = pod.worker.meta.id.clone();
    let mention = IntentRecord {
        intent_id: "ping".into(),
        run_id: id.into(),
        node_id: node.meta.id.clone(),
        worker_id: wid.clone(),
        created_at: run.meta.created_at.clone(),
        applied: false,
        rejected_reason: None,
        intent: PrimitiveIntent::Mention {
            worker_id: wid,
            from_agent_id: pod.agents[1].meta.id.clone(),
            target: MentionTarget::AgentName("main".into()),
            summary: "ping".into(),
            detail: None,
            branch_ref: None,
            impact: SignalImpact::AltersNextDecision,
        },
    };
    let mut s = RunSnapshot {
        run,
        nodes: vec![node],
        workers: vec![pod.worker],
        agents: pod.agents,
        intents: vec![mention],
        children: vec![child],
    };
    let step = |s: &RunSnapshot| {
        DefaultScheduler
            .reconcile(s, &ClusterView::default())
            .unwrap()
    };
    let active_turn = |a: &mut Agent| {
        a.status.phase = AgentPhase::Active;
        let sync = a.status.sync.as_mut().unwrap();
        sync.state = agentgenome::core::protocol::cri::ContainerState::Running;
        sync.last_exit = None;
    };
    // The target is an already dispatched peer. Its routes belong to this deployment.
    let mut interrupted = s.clone();
    interrupted.run.spec.desired = DesiredRunState::Cancelled;
    let a = &mut interrupted.agents[0];
    let input = a.spec.pending_input.as_mut().unwrap();
    input.seq = 2;
    input.brief.action_hint = Some("teacher".into());
    input.brief.refs = vec!["not-synced".into()];
    let mut mail = a.spec.inbox.last().unwrap().clone();
    mail.seq = 2;
    mail.from = "teacher".into();
    a.spec.inbox.push(mail);
    assert!(step(&interrupted).iter().any(|p|matches!(p,SpecPatch::StopContainer(a) if a.spec.teacher_unconfirmed==[(2,String::from("not-synced"))] && a.spec.pending_input.is_none() && a.spec.teacher_undelivered.is_empty())));
    interrupted.agents[0]
        .status
        .sync
        .as_mut()
        .unwrap()
        .input_seq = 2;
    assert!(step(&interrupted).iter().all(|p|!matches!(p,SpecPatch::StopContainer(a) if !a.spec.teacher_unconfirmed.is_empty() || !a.spec.teacher_undelivered.is_empty())));
    let mut routed = s.clone();
    routed.children.clear();
    routed.run.spec.policy.uses = vec!["hub".into()];
    let a = &mut routed.agents[0];
    a.spec
        .relation
        .as_mut()
        .unwrap()
        .allowed_targets
        .push("hub=http://127.0.0.1:8101".into());
    let original = a.spec.relation.clone();
    let different = ClusterView {
        services: std::collections::BTreeMap::from([(
            "hub".into(),
            "http://127.0.0.1:8102".into(),
        )]),
        ..Default::default()
    };
    let patches = DefaultScheduler.reconcile(&routed, &different).unwrap();
    assert!(patches.iter().any(|p|matches!(p,SpecPatch::Agent(a,"route_mention") if a.spec.relation==original && a.spec.keep_alive)));
    let mut stopping = routed.clone();
    stopping.agents[0].spec.desired = DesiredState::Stopped;
    assert!(matches!(
        &step(&stopping)[..],
        [SpecPatch::Resolve(_, Some(_))]
    ));
    let a = &mut routed.agents[0];
    a.status.phase = AgentPhase::Stopped;
    a.status.sync.as_mut().unwrap().state =
        agentgenome::core::protocol::cri::ContainerState::Exited;
    a.spec.keep_alive = false;
    let patches = step(&routed);
    assert!(
        matches!(&patches[..], [SpecPatch::Resolve(_, Some(_))]),
        "{patches:?}"
    );
    assert!(step(&s).is_empty(), "child held at gate");
    let other_signal = |signal| {
        let mut other = s.clone();
        let PrimitiveIntent::Mention { impact, .. } = &mut other.intents[0].intent else {
            unreachable!()
        };
        *impact = signal;
        step(&other)
    };
    assert!(
        other_signal(SignalImpact::InvalidatesPremise)
            .iter()
            .any(|p| matches!(p, SpecPatch::StopContainer(_)))
    );
    assert!(matches!(
        &other_signal(SignalImpact::InformationalOnly)[..],
        [SpecPatch::Memory(_), SpecPatch::Resolve(_, None)]
    ));
    let mut failed = s.clone();
    failed.children[0].spec.desired = DesiredRunState::Draft;
    failed.children[0].status.phase = RunPhase::Pending;
    active_turn(&mut failed.agents[0]);
    assert!(step(&failed).is_empty(), "invoking turn not finished");
    failed.children[0].spec.waiting_agent_id = None;
    failed.children[0].spec.desired = DesiredRunState::Cancelled;
    failed.agents[0].status = s.agents[0].status.clone();
    for (status, reason) in [
        (BriefStatus::Blocked, "gate_blocked"),
        (BriefStatus::Revise, "revise"),
        (BriefStatus::Rollback, "new_epoch"),
        (BriefStatus::Failed, "node_failed"),
    ] {
        let mut replay = failed.clone();
        let sync = replay.agents[0].status.sync.as_mut().unwrap();
        let brief = &mut sync.last_exit.as_mut().unwrap().output.brief;
        brief.kind = BriefKind::Verdict;
        brief.status = status;
        if matches!(status, BriefStatus::Revise | BriefStatus::Rollback) {
            replay
                .run
                .spec
                .edges
                .push(agentgenome::core::protocol::graph::RouteEdge {
                    from: vec!["step".into()],
                    to: vec!["step".into()],
                    when: Some(status),
                    max_rounds: Some(2),
                    key_map: Default::default(),
                });
        }
        let patches = step(&replay);
        assert!(
            patches
                .iter()
                .any(|p| matches!(p, SpecPatch::Node(_, why) if *why == reason)),
            "{status:?} requires {reason}"
        );
        if status == BriefStatus::Failed {
            assert!(
                patches.iter().any(
                    |p| matches!(p, SpecPatch::Run(r, _) if r.status.phase == RunPhase::Failed)
                )
            );
        }
    }
    s.children[0].status.phase = RunPhase::Succeeded;
    let patches = step(&s);
    let SpecPatch::Agent(resumed, "child_run_completed") = &patches[0] else {
        panic!("expected child report before mention")
    };
    assert_eq!(resumed.spec.pending_input.as_ref().unwrap().seq, 2);
    s.agents[0] = resumed.clone();
    assert!(step(&s).is_empty(), "child report still pending");
    s.agents[0].status.delivered_seq = 2;
    s.agents[0].status.sync.as_mut().unwrap().input_seq = 2;
    let finished = s.agents[0].status.clone();
    active_turn(&mut s.agents[0]);
    assert!(step(&s).is_empty(), "child report in progress");
    s.agents[0].status = finished;
    let patches = step(&s);
    assert!(patches.iter().any(|p| matches!(
        p, SpecPatch::Agent(a, "route_mention") if a.spec.pending_input.as_ref().unwrap().seq == 3
    )));
}

async fn wait_teacher(
    client: &agentgenome::core::client::CoreClient,
    id: &str,
    state: &str,
    seq: u64,
) {
    let start = Instant::now();
    loop {
        let b = client.teacher(id, None).await.unwrap();
        if b["agents"][0]["state"] == state && b["agents"][0]["input_seq"] == seq {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "status not synced: {b}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
#[tokio::test]
async fn teacher_channel_queue_gate_and_compact_projection() {
    let home = Home::new();
    let mut doc = script(
        "mail",
        r#"import os,time,json,sys
i=int(os.environ['AG_INPUT_SEQ'])
if i==1:time.sleep(1.8)
else:
 b=json.load(sys.stdin)['brief']
 assert b['action_hint']=='teacher' and b['summary']=='hello'+str(i) and b['refs']==['m'+str(i)],b
print(json.dumps(dict(kind='Report',status=100 if i<3 else 200,summary='turn'+str(i))))"#,
    );
    grant(&mut doc, "invoke_sop:child");
    doc["spec"]["nodes"][0]["startGate"] = json!("ready?");
    home.install(&doc);
    let rec = home.up();
    let client = agentgenome::core::client::CoreClient::new(
        &rec.endpoint,
        &rec.token,
        Duration::from_secs(6),
    )
    .unwrap();
    let draft = home.run(&["draft", "mail"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    let b = client.teacher(id, None).await.unwrap();
    let gate = &b["pending_gates"][0];
    assert_eq!(gate["prompt"], "ready?");
    let node = &gate["node_id"];
    let mut msg =
        json!({"action":"approve","node_id":node,"expected_revision":0,"msg_id":"approve"});
    assert!(client.teacher(id, Some(&msg)).await.is_err());
    msg["expected_revision"] = gate["revision"].clone();
    let approve = client.teacher(id, Some(&msg)).await.unwrap();
    assert_eq!(approve["gate_approved"], true);
    assert_eq!(client.teacher(id, Some(&msg)).await.unwrap(), approve);
    let ps = ["agentd", "ps"];
    wait_teacher(&client, id, "running", 1).await;
    let send = |n| json!({"action":"send","msg_id":format!("m{n}"),"payload":format!("hello{n}"),"node_id":node});
    let mut m = send(2);
    let ok = client.teacher(id, Some(&m)).await.unwrap();
    assert_eq!(ok["queued"], true);
    assert_eq!(client.teacher(id, Some(&m)).await.unwrap(), ok);
    m["payload"] = json!("other");
    assert!(client.teacher(id, Some(&m)).await.is_err());
    let idle = home.until(&ps, |v| v[0]["state"] == "idle" && v[0]["input_seq"] == 2);
    assert!(idle[0]["session_id"].is_string());
    wait_teacher(&client, id, "idle", 2).await;
    let response=agentgenome::cli::mcp::handle_rpc_message(&json!({"id":1,"method":"tools/call","params":{"name":"ag_get_run_trace","arguments":{"run_id":id}}}),Some(home.path())).await.unwrap();
    assert!(
        response
            .pointer("/result/structuredContent/trace")
            .is_none()
    );
    assert_eq!(
        response
            .pointer("/result/structuredContent/brief/summary")
            .unwrap(),
        "turn2"
    );
    let line = response["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(line.lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(line).unwrap(),
        response["result"]["structuredContent"]
    );
    client.teacher(id, Some(&send(3))).await.unwrap();
    for _ in 0..100 {
        let r = client.teacher(id, None).await.unwrap();
        if r["phase"] == "succeeded" {
            assert!(client.teacher(id, Some(&send(4))).await.is_err());
            return;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    panic!(
        "mail run did not finish: {}",
        client.teacher(id, None).await.unwrap()
    );
}

#[tokio::test]
async fn teacher_registered_service_replay_and_bounded_response() {
    let home = Home::new();
    let mut hub = script(
        "channelhub",
        r#"import os,json,socketserver
from http.server import BaseHTTPRequestHandler,HTTPServer
class LocalHTTP(HTTPServer):
 def server_bind(self):
  socketserver.TCPServer.server_bind(self)
  self.server_name,self.server_port=self.server_address[:2]
class H(BaseHTTPRequestHandler):
 def address_string(self):
  return self.client_address[0]
 def do_POST(self):
  d=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
  assert d['from']['caller_type']=='teacher'
  self.server.n+=1
  self.send_response(200)
  self.end_headers()
  self.wfile.write(b'x'*2049 if d['payload']=='big' else json.dumps(dict(kind="Report",status=200,summary=str(self.server.n))).encode())
s=LocalHTTP((os.environ['AG_SERVICE_HOST'],int(os.environ['AG_SERVICE_PORT'])),H)
s.n=0
s.serve_forever()"#,
    );
    hub["spec"]["policy"] = json!({"endpoint":fixed_endpoint(),"soft_quota":true});
    home.install(&hub);
    let rec = home.up();
    let r = home.json(&["daemon", "apply", "channelhub"]);
    let id = r["run_id"].as_str().unwrap();
    let client = agentgenome::core::client::CoreClient::new(
        &rec.endpoint,
        &rec.token,
        Duration::from_secs(6),
    )
    .unwrap();
    wait_teacher(&client, id, "running", 1).await;
    let mut msg = json!({"msg_id":"1","action":"send","payload":{}});
    for _ in 0..2 {
        assert_eq!(
            client.teacher(id, Some(&msg)).await.unwrap()["summary"],
            "1"
        );
    }
    msg["msg_id"] = json!("2");
    msg["payload"] = json!("big");
    assert!(client.teacher(id, Some(&msg)).await.is_err());
    msg["endpoint"] = json!("http://127.0.0.1:1");
    msg["msg_id"] = json!("3");
    assert!(client.teacher(id, Some(&msg)).await.is_err());
    let other = agentgenome::core::client::CoreClient::new(
        rec.endpoint,
        "agent|x|y|z",
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(other.teacher(id, None).await.is_err());
    home.run(&["daemon", "stop", id]);
}

#[tokio::test]
async fn teacher_running_to_blocked_reports_undelivered_without_approval() {
    let home = Home::new();
    let mut doc = script(
        "gate-mail",
        r#"import time,json
time.sleep(1.5)
print(json.dumps(dict(kind="Report",status=400,summary="hold")))"#,
    );
    grant(&mut doc, "invoke_sop:child");
    home.install(&doc);
    let rec = home.up();
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(6))
            .unwrap();
    let draft = home.run(&["draft", "gate-mail"]);
    let id = draft
        .split("run_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    home.run(&["apply", id]);
    wait_teacher(&client, id, "running", 1).await;
    let mut m =
        json!({"action":"send","node_id":format!("{id}:step"),"msg_id":"before","payload":"hello"});
    assert_eq!(client.teacher(id, Some(&m)).await.unwrap()["queued"], true);
    home.until(&["gates", id], |v| v[0]["prompt"] == "hold");
    let b = client.teacher(id, None).await.unwrap();
    assert_eq!(b["undelivered"], json!(["before"]));
    m["msg_id"] = json!("after");
    assert!(client.teacher(id, Some(&m)).await.is_err());
    assert_eq!(b["pending_gates"][0]["prompt"], "hold");
}

#[tokio::test]
async fn daemon_service_wakes_idle_sibling_via_mention_without_pod_reset() {
    let home = Home::new();
    let ep = fixed_endpoint();
    let srv_py = r#"import json, os, socketserver, urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

class LocalHTTP(HTTPServer):
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]

def sidecar(payload):
    req = urllib.request.Request(
        os.environ['AGENTGENOME_ENDPOINT'] + '/v1/agent/tool',
        data=json.dumps(payload).encode(),
        headers={'Content-Type': 'application/json', 'Authorization': 'Bearer ' + os.environ['AGENTGENOME_TOKEN']},
    )
    return json.load(urllib.request.urlopen(req, timeout=4))

class H(BaseHTTPRequestHandler):
    def address_string(self):
        return self.client_address[0]
    def do_POST(self):
        msg = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        p = msg['payload']
        if msg.get('mode') == 'nl':
            qid = p['qid']
            sidecar({'tool': 'mention', 'target': {'agent_name': 'nl'}, 'summary': qid, 'detail': p['text'], 'branch_ref': None, 'impact': 'alters_next_decision'})
            out = {'kind': 'Report', 'status': 100, 'summary': 'queued', 'checkpoints': [], 'refs': [qid], 'action_hint': None}
        else:
            items = sidecar({'tool': 'query_memory', 'tag': 'nl:' + p['nl_id'], 'limit': 1}).get('items', [])
            out = {'kind': 'Report', 'status': 200 if items else 100, 'summary': items[0]['summary'] if items else 'pending', 'checkpoints': [], 'refs': [], 'action_hint': None}
        raw = json.dumps(out).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)
    def log_message(self, *a): pass

LocalHTTP((os.environ['AG_SERVICE_HOST'], int(os.environ['AG_SERVICE_PORT'])), H).serve_forever()"#;

    let nl_py = r#"import json, os, sys, urllib.request
qid = json.load(sys.stdin)['brief']['summary']
req = urllib.request.Request(
    os.environ['AGENTGENOME_ENDPOINT'] + '/v1/agent/tool',
    data=json.dumps({'tool': 'put_memory', 'tag': 'nl:' + qid, 'summary': 'matched:' + qid, 'branch': None, 'content_ref': None}).encode(),
    headers={'Content-Type': 'application/json', 'Authorization': 'Bearer ' + os.environ['AGENTGENOME_TOKEN']},
)
urllib.request.urlopen(req, timeout=4).read()"#;

    let doc = json!({
        "apiVersion": "agentgenome.io/v1",
        "kind": "Genome",
        "metadata": {"name": "dual-hub", "namespace": "system"},
        "spec": {
            "policy": {"endpoint": ep, "soft_quota": true},
            "nodes": [{
                "id": "serve",
                "workers": [{
                    "id": "hub",
                    "goal": "Serve exact and wake nl on demand",
                    "quota": {"maxDepth": 1},
                    "permissions": {"allowedTools": ["mention", "put_memory", "query_memory"]},
                    "routing": {"entryAgents": ["directory"], "allowedMentions": {"directory": ["nl"]}},
                    "agents": [
                        {"name": "directory", "tags": ["server"], "primitives": ["mention", "query_memory"], "entrypoint": ["python3", "-u", "-c", srv_py], "mountBranch": "main"},
                        {"name": "nl", "primitives": ["put_memory"], "entrypoint": ["python3", "-u", "-c", nl_py], "mountBranch": "nl"}
                    ]
                }]
            }]
        }
    });
    home.install(&doc);
    let rec = home.up();
    let id = home.json(&["daemon", "apply", "dual-hub"])["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Initially ONLY `directory` is running (`nl` has 0 processes!)
    let initial_ps = home.until(&["agentd", "ps"], |v| {
        v.as_array().is_some_and(|xs| {
            xs.len() == 1
                && xs[0]["container_id"]
                    .as_str()
                    .is_some_and(|c| c.ends_with(":directory"))
                && xs[0]["state"] == "running"
        })
    });
    let orig_pid = initial_ps[0]["pid"].as_u64().unwrap();

    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(6))
            .unwrap();
    wait_teacher(&client, &id, "running", 1).await;
    for (idx, qid) in ["q1", "q2"].into_iter().enumerate() {
        let enq = client
            .teacher(
                &id,
                Some(&json!({"action":"send","msg_id":format!("enq-{idx}"),"kind":"query","mode":"nl","payload":{"qid":qid,"text":"find report tool"}})),
            )
            .await
            .unwrap();
        assert_eq!(enq["status"], 100);
        let start = Instant::now();
        loop {
            let poll = client
                .teacher(
                    &id,
                    Some(&json!({"action":"send","msg_id":format!("poll-{idx}-{}", start.elapsed().as_millis()),"kind":"query","mode":"exact","payload":{"nl_id":qid}})),
                )
                .await
                .unwrap();
            if poll["status"] == 200 {
                assert_eq!(poll["summary"], format!("matched:{qid}"));
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(6), "{poll}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }
    // Wait > 1.2s (past Daemon 1000ms crash backoff) and prove Pod was NOT reset (`orig_pid` unchanged, `nl` resting `idle`)!
    tokio::time::sleep(Duration::from_millis(1250)).await;
    let after_ps = home.json(&["agentd", "ps"]);
    let arr = after_ps.as_array().unwrap();
    assert_eq!(arr.len(), 2, "{after_ps}");
    let dir_c = arr
        .iter()
        .find(|c| c["container_id"].as_str().unwrap().ends_with(":directory"))
        .unwrap();
    let nl_c = arr
        .iter()
        .find(|c| c["container_id"].as_str().unwrap().ends_with(":nl"))
        .unwrap();
    assert_eq!(dir_c["pid"].as_u64(), Some(orig_pid));
    assert_eq!(dir_c["state"], "running");
    assert_eq!(nl_c["state"], "idle");

    home.run(&["daemon", "stop", &id]);
}

#[tokio::test]
async fn probe_runs_or_mentions_or_blocks_before_a_single_result_check() {
    for mode in ["match", "adapt", "denied"] {
        let home = Home::new();
        let mut doc = script(
            "probe",
            r#"import os,json,urllib.request,pathlib
from pathlib import Path
mode=Path('.genome/probe-mode').read_text()
Path('probe.json').write_text(json.dumps({'environment':mode}))
if mode=='match':
    exec(Path('.genome/original').read_text())
elif mode=='adapt':
    body=dict(tool='mention',target=dict(agent_name='adapter'),summary='adapt',detail='probe.json',branch_ref=None,impact='alters_next_decision')
    req=urllib.request.Request(os.environ['AGENTGENOME_ENDPOINT']+'/v1/agent/tool',data=json.dumps(body).encode(),headers={'Content-Type':'application/json','Authorization':'Bearer '+os.environ['AGENTGENOME_TOKEN']})
    urllib.request.urlopen(req,timeout=3).read()
print(json.dumps(dict(kind='Report',status=400 if mode=='denied' else 200,summary=mode)))
"#,
        );
        grant(&mut doc, "mention");
        let n = &mut doc["spec"]["nodes"][0];
        n["contract"] = json!({"verifier":"spec/verify_result.sh","requiredOutputs":["result"]});
        let w = &mut n["workers"][0];
        w["mounts"] = json!([{"from":"mounts/mode","to":".genome/probe-mode"},{"from":"mounts/original","to":".genome/original"}]);
        w["routing"] = json!({"entryAgents":["main"],"allowedMentions":{"main":["adapter"]}});
        w["agents"][0]["outputs"] = json!([{"key":"result","path":"result.txt","format":"markdown","required":false},{"key":"probe","path":"probe.json","format":"json","required":false}]);
        // 用可重复的 Script 替身验证真实 Sidecar 唤醒，无需供应商凭据。
        w["agents"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"adapter","mountBranch":"main",
            "entrypoint":["sh","-c","grep -q adapt probe.json && printf 42 >result.txt"],
            "outputs":[{"key":"probe","path":"probe.json","format":"json"},{"key":"result","path":"result.txt","format":"markdown"}]}));
        home.install(&doc);
        let root = home.path().join("packages/probe");
        fs::create_dir(root.join("spec")).unwrap();
        fs::create_dir(root.join("mounts")).unwrap();
        fs::write(root.join("mounts/mode"), mode).unwrap();
        fs::write(
            root.join("mounts/original"),
            "Path('result.txt').write_text(str(6*7))",
        )
        .unwrap();
        fs::write(
            root.join("spec/verify_result.sh"),
            "#!/bin/sh\ntest \"$(cat \"$1/result.txt\")\" = 42\n",
        )
        .unwrap();
        let rec = home.up();
        let client = agentgenome::core::client::CoreClient::new(
            rec.endpoint,
            rec.token,
            Duration::from_secs(3),
        )
        .unwrap();
        let draft = home.run(&["draft", "probe"]);
        let id = draft
            .split("run_id=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        home.run(&["apply", id]);
        let start = Instant::now();
        loop {
            let t = client.get_run_trace(id).await.unwrap();
            let node = &t["nodes"][0];
            let phase = &t["run"]["status"]["phase"];
            let blocked = node["node"]["status"]["brief"]["status"] == 400;

            if phase == "succeeded" || blocked {
                assert_eq!(blocked, mode == "denied");
                let agents = node["workers"][0]["agents"].as_array().unwrap();
                let adapter = agents
                    .iter()
                    .find(|a| a["spec"]["name"] == "adapter")
                    .unwrap();
                assert_eq!(
                    adapter["status"]["delivered_seq"].as_u64().unwrap_or(0) > 0,
                    mode == "adapt",
                    "{adapter}"
                );
                if blocked {
                    assert_eq!(node["node"]["status"]["gate_approved"], false);
                    assert!(
                        node["node"]["status"]["outputs"]
                            .as_object()
                            .unwrap()
                            .is_empty()
                    );
                } else {
                    assert!(node["node"]["status"]["outputs"]["result"]["id"].is_string());
                }
                break;
            }
            assert!(
                phase != "failed" && start.elapsed() < Duration::from_secs(6),
                "{mode} {phase} {} {}",
                node["node"]["status"],
                node["workers"][0]["agents"]
            );
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }
}
