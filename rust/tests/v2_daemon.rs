//! Isolated production CLI. Never use the caller's daemon, registry, or service ports.
use agentgenome::cli::daemon::{DaemonRecord, read_record};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

struct Home(tempfile::TempDir);
impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_agentgenome"));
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
        if let Some(pid) = pid
            && fs::read_to_string(format!("/proc/{pid}/cmdline")).is_ok_and(|s| {
                let mut args = s.split('\0');
                args.next() == Some(env!("CARGO_BIN_EXE_agentgenome"))
                    && args.next() == Some("agentd")
                    && args.next() == Some("serve")
                    && args.next() == Some("--data-dir")
                    && args.next() == self.path().to_str()
            })
        {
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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
        json!({"host_dir":path,"mode":"ro"})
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
 "agents":[{"name":"main","entry":{"kind":"script","command":["python3","-u","-c",body]}}]}]}]}})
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

async fn through_sidecar(home: &Home) {
    use agentgenome::core::protocol::entities::RunPhase;
    let rec = home.up();
    let client =
        agentgenome::core::client::CoreClient::new(rec.endpoint, rec.token, Duration::from_secs(3))
            .unwrap();
    let draft = home.run(&["draft", "reader"]);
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
        let run = client.get_run(id).await.unwrap();
        if run.status.phase.is_terminal() || start.elapsed() > Duration::from_secs(7) {
            assert_eq!(
                run.status.phase,
                RunPhase::Succeeded,
                "{}",
                client.get_run_trace(id).await.unwrap()
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(75)).await;
    }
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
        r#"import time, os
assert open('volumes/cache/seed').read() == 'hub'
from http.server import BaseHTTPRequestHandler,HTTPServer
class Hub(BaseHTTPRequestHandler):
 def do_GET(self):
  self.send_response(200)
  self.end_headers()
  self.wfile.write(b'hub-ready')
 def do_POST(self):
  self.do_GET()
server=HTTPServer((os.environ['AG_SERVICE_HOST'],int(os.environ['AG_SERVICE_PORT'])), Hub)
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
    grant(&mut doc, "invoke_sop:child");
    assert!(compile(&doc).status.success());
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
    agent["entry"] = json!({"kind":"llm"});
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
      "name":name,"entry":{"kind":"script","command":["python3","-c",format!(r#"import time,os,json
if os.environ['AG_INPUT_SEQ']=='2': time.sleep(3)
time.sleep({delay})
print(json.dumps(dict(kind='Verdict',status=300,summary='review',refs=['report']),indent={}))"#,if name=="alpha"{2}else{4})]},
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
        .push(json!({"name":"peer","entry":{"kind":"script","command":["python3","-c","pass"]}}));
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
        r#"import os,json
from http.server import BaseHTTPRequestHandler,HTTPServer
class H(BaseHTTPRequestHandler):
 def do_POST(self):
  d=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
  assert d['from']['caller_type']=='teacher'
  self.server.n+=1
  self.send_response(200)
  self.end_headers()
  self.wfile.write(b'x'*2049 if d['payload']=='big' else json.dumps(dict(kind="Report",status=200,summary=str(self.server.n))).encode())
s=HTTPServer((os.environ['AG_SERVICE_HOST'],int(os.environ['AG_SERVICE_PORT'])),H)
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
