use agentgenome::adapter::agentd::AgentdClient;
use agentgenome::core::protocol::{
    cri::*,
    entities::{BriefKind, BriefStatus, ControlBrief},
    image::*,
    ports::ArtifactStore,
};
use agentgenome::database::FsArtifactStore;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

type Test = Result<(), Box<dyn std::error::Error>>;
struct Service {
    proc: Child,
    root: tempfile::TempDir,
    client: AgentdClient,
}
fn spawn(root: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_agentgenome"))
        .args(["agentd", "serve", "--data-dir"])
        .arg(root)
        .env("HOME", root)
        .spawn()
        .unwrap()
}
impl Service {
    fn new() -> Self {
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let client = AgentdClient::new(root.path(), "parent");
        let mut s = Self {
            proc: spawn(root.path()),
            root,
            client,
        };
        s.ready();
        s
    }
    fn ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(6);
        while self.client.ps(&Default::default()).is_err() {
            assert!(self.proc.try_wait().unwrap().is_none() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
    }
    fn data(&self, id: &str) -> PathBuf {
        self.root.path().join("agentd/containers").join(id)
    }
    fn request(&self, code: &str, mode: LifecycleMode) -> ContainerStart {
        let mut image = AgentImage {
            digest: String::new(),
            name: "sample".into(),
            version: "1".into(),
            index: Some("tools/clean".into()),
            tags: vec!["test".into()],
            summary: "demo".into(),
            layers: vec![],
            inputs: vec![],
            outputs: vec![IoEntry {
                path: "$stdout".into(),
                key: "out".into(),
                format: "json".into(),
                schema: None,
                required: true,
            }],
            entry: EntrySpec::Script {
                command: vec!["python3".into(), "-c".into(), code.into()],
            },
        };
        image.digest = image.content_digest().unwrap();
        let image = self.client.put_image(image).unwrap();
        let work = self.root.path().join("work");
        fs::create_dir_all(&work).unwrap();
        ContainerStart {
            image,
            input: input(1),
            workspace: WorkspaceMount {
                workdir: work.display().to_string(),
                volumes: Default::default(),
            },
            relation: RelationSpec {
                parent: "parent".into(),
                upstream: vec![],
                downstream: vec![],
                allowed_targets: vec![],
            },
            control: RunControl {
                lifecycle: mode,
                timeout_secs: Some(6),
                env: Default::default(),
            },
        }
    }
    fn wait(&self, id: &str, state: ContainerState) -> AgentContainer {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let v = self.client.inspect(id).unwrap();
            if v.sync.state == state {
                return v;
            }
            assert!(Instant::now() < deadline, "expected {state:?}, got {v:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }
}
fn input(seq: u64) -> ActivationInput {
    ActivationInput {
        seq,
        brief: ControlBrief {
            status: BriefStatus::Ready,
            kind: BriefKind::Dispatch,
            summary: "start".into(),
            checkpoints: vec![],
            refs: vec![],
            action_hint: None,
        },
        artifacts: Default::default(),
    }
}
fn stop() -> ContainerStop {
    ContainerStop {
        reason: StopReason::Cancelled,
        grace_secs: 0,
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        if let Ok(all) = self.client.ps(&Default::default()) {
            for item in all {
                let _ = self.client.stop(&item.container_id, stop());
            }
        }
        let _ = self.proc.kill();
        let _ = self.proc.wait();
    }
}

#[test]
fn task005_read_probes_have_short_deadlines() -> Test {
    use std::os::unix::net::UnixListener;
    let root = tempfile::tempdir()?;
    let socket = UnixListener::bind(root.path().join("agentd.sock"))?;
    let mut probes = vec![];
    for kind in 0..3 {
        let client = AgentdClient::new(root.path(), "probe");
        probes.push(thread::spawn(move || {
            let start = Instant::now();
            let err = match kind {
                0 => client.ps(&Default::default()).is_err(),
                1 => client.query_images(&Default::default()).is_err(),
                _ => client.inspect("probe").is_err(),
            };
            (err, start.elapsed())
        }));
    }
    let held = [socket.accept()?, socket.accept()?, socket.accept()?];
    // A mutation waiting for a slow supervisor retains the long deadline.
    let writer = AgentdClient::new(root.path(), "writer");
    let mutation = thread::spawn(move || writer.rm("finished"));
    let (mut stream, _) = socket.accept()?;
    use std::io::{Read, Write};
    let mut incoming = Vec::new();
    stream.read_to_end(&mut incoming)?;
    thread::sleep(Duration::from_millis(3400));
    stream.write_all(br#"{"Ok":null}"#)?;
    drop(stream);
    mutation.join().unwrap()?;
    drop(held);
    for handle in probes {
        let (err, elapsed) = handle.join().unwrap();
        assert!(
            err && elapsed >= Duration::from_secs(1) && elapsed < Duration::from_secs(3),
            "{elapsed:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn task005_slow_heartbeat_does_not_delay_shutdown() -> Test {
    use agentgenome::{
        core::{
            api::CoreApi,
            controller::{GitNamespaceManager, LocalControlPlaneClient, PodController},
        },
        database::{SqlitePool, SqliteRepository},
    };
    use std::sync::Arc;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let listener = std::os::unix::net::UnixListener::bind(dir.join("agentd.sock"))?;
    let api = Arc::new(CoreApi::new(
        Arc::new(SqliteRepository::new(Arc::new(SqlitePool::open(
            dir.join("db"),
        )?))),
        Arc::new(FsArtifactStore::new(dir.join("artifacts"))?),
        Arc::new(GitNamespaceManager::new(dir.join("pods"))?),
    ));
    let ctl = Arc::new(PodController::connected(
        "slow",
        Arc::new(LocalControlPlaneClient(api.clone())),
        Arc::new(AgentdClient::new(dir, "slow")),
        String::new(),
        agentgenome::cli::bootstrap::runtime_services(),
    ));
    let stop = Arc::new(tokio::sync::Notify::new());
    let signal = stop.clone();
    let peer = thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(60));
        signal.notify_one();
        thread::sleep(Duration::from_millis(1250));
    });
    let start = Instant::now();
    ctl.run_watch_loop(stop).await;
    let elapsed = start.elapsed();
    peer.join().unwrap();
    assert!(
        elapsed < Duration::from_secs(1),
        "watch loop blocked {elapsed:?}"
    );
    assert!(api.list_healthy_controllers(15000)?.is_empty());
    Ok(())
}

#[test]
fn script_io_store_and_exit() -> Test {
    let s = Service::new();
    let script = r#"import json,os,sys
data=json.load(sys.stdin)
io=json.load(open(os.environ["AG_IO_CONTRACT_PATH"]))
assert data["seq"]==1 and io["outputs"][0]["key"]=="out"
print(json.dumps({"ok":True}))"#;
    let req = s.request(script, LifecycleMode::OneShot);
    let images = s.client.query_images(&AgentdQuery {
        index_prefix: Some("tools/".into()),
        tags: vec!["test".into()],
        ..Default::default()
    })?;
    assert_eq!(images.len(), 1);
    let started = s.client.start(req.clone())?;
    let id = &started.container_id;
    let end = s.wait(id, ContainerState::Exited);
    let exit = end.sync.last_exit.unwrap();
    assert_eq!(exit.code, 0);
    assert_eq!(exit.metrics.usage.tokens, Some(0));
    assert_eq!(exit.metrics.usage.provider_calls, Some(0));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &FsArtifactStore::new(s.root.path().join("artifacts"))?
                .get(&exit.output.artifacts["out"])?
        )?,
        json!({"ok":true})
    );
    assert!(fs::read_to_string(s.data(id).join("events.jsonl"))?.contains("turn_completed"));
    assert!(s.data(id).join("raw.log").is_file());
    let mut image = images[0].clone();
    image.outputs[0].path = "missing.json".into();
    image.digest = image.content_digest()?;
    let mut bad = req.clone();
    bad.image = s.client.put_image(image.clone())?;
    let failed = s.client.start(bad)?;
    assert_ne!(
        s.wait(&failed.container_id, ContainerState::Failed)
            .sync
            .last_exit
            .unwrap()
            .code,
        0
    );
    let malformed = s
        .client
        .start(s.request("print('not json')", LifecycleMode::OneShot))?;
    assert_ne!(
        s.wait(&malformed.container_id, ContainerState::Failed)
            .sync
            .last_exit
            .unwrap()
            .code,
        0
    );
    image.inputs.push(IoEntry {
        key: "in".into(),
        path: "missing".into(),
        format: "json".into(),
        schema: None,
        required: true,
    });
    image.digest = image.content_digest()?;
    let mut req = req;
    req.image = s.client.put_image(image)?;
    assert!(s.client.start(req).is_err());
    assert!(s.client.inspect("../work").is_err());
    Ok(())
}

#[test]
fn idle_reconnect_dedup_and_parent_stop() -> Test {
    let mut s = Service::new();
    let req = s.request(
        "import os,json;print(json.dumps(os.environ['AG_SESSION_ID']))",
        LifecycleMode::LongRunning {
            auto_restart: false,
            restart_backoff_secs: 1,
        },
    );
    let v = s.client.start_named("stable", req.clone(), None)?;
    let id = &v.container_id;
    let first = s.wait(id, ContainerState::Idle);
    assert_eq!(
        s.client
            .start_named("stable", req.clone(), None)?
            .sync
            .input_seq,
        1
    );
    assert!(
        AgentdClient::new(s.root.path(), "other")
            .stop(id, stop())
            .is_err()
    );
    s.proc.kill()?;
    s.proc.wait()?;
    use std::io::Write;
    let log = s.data(id).join("events.jsonl");
    let committed = fs::read(&log)?;
    assert!(!committed.is_empty());
    fs::OpenOptions::new()
        .append(true)
        .open(&log)?
        .write_all(b"{\"partial\":true}\n")?;
    s.proc = spawn(s.root.path());
    s.ready();
    assert_eq!(fs::read(log)?, committed);
    assert_eq!(s.client.send(id, input(2))?, 2);
    let next = s.wait(id, ContainerState::Idle);
    assert_eq!(next.sync.session_id, first.sync.session_id);
    assert_eq!(s.client.start_named("stable", req, None)?.sync.input_seq, 2);
    let raw = fs::read_to_string(s.data(id).join("raw.log"))?;
    assert_eq!(
        raw.matches(first.sync.session_id.as_deref().unwrap())
            .count(),
        2
    );
    assert_eq!(s.client.send(id, input(2))?, 2);
    let history = fs::read(s.data(id).join("events.jsonl"))?;
    let stopped = s.client.stop(id, stop())?;
    assert_eq!(stopped.state, ContainerState::Stopped);
    assert_eq!(s.client.inspect(id)?.sync.last_exit, next.sync.last_exit);
    assert_eq!(s.client.stop(id, stop())?, stopped);
    assert_eq!(fs::read(s.data(id).join("events.jsonl"))?, history);
    assert!(s.client.send(id, input(3)).is_err());
    s.client.rm(id)?;
    assert!(s.client.inspect(id).is_err());
    Ok(())
}

fn wait_until(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(Instant::now() < deadline, "condition timeout");
        thread::sleep(Duration::from_millis(25));
    }
}
#[cfg(target_os = "linux")]
fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .is_some_and(|s| !s.contains(") Z "))
}
#[cfg(not(target_os = "linux"))]
fn alive(pid: u32) -> bool {
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "state="])
        .output()
        .unwrap();
    assert!(
        output.status.success() || (output.status.code() == Some(1) && output.stderr.is_empty()),
        "{output:?}"
    );
    let state = String::from_utf8(output.stdout).unwrap();
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

#[test]
fn recover_running_and_stop_entire_group() -> Test {
    let mut s = Service::new();
    let req = s.request(
        r#"import os,signal,time
signal.signal(signal.SIGTERM,signal.SIG_IGN)
print('before-recovery',flush=True)
pid=os.fork()
if pid:
    open('pids','w').write(str(pid))
time.sleep(5)"#,
        LifecycleMode::OneShot,
    );
    let pidfile = s.root.path().join("work/pids");
    let started = s.client.start(req)?;
    let id = started.container_id;
    wait_until(|| fs::read_to_string(&pidfile).is_ok_and(|t| !t.is_empty()));
    let child: u32 = fs::read_to_string(pidfile)?.parse()?;
    let leader = started.pid.unwrap();
    assert_eq!(started.pgid, Some(leader));
    assert!(alive(child) && alive(leader));
    wait_until(|| {
        fs::read_to_string(s.data(&id).join("raw.log")).is_ok_and(|s| s.contains("before-recovery"))
    });
    s.proc.kill()?;
    s.proc.wait()?;
    s.proc = spawn(s.root.path());
    s.ready();
    let resumed = s.client.inspect(&id)?;
    assert_eq!(resumed.pid, Some(leader));
    thread::sleep(Duration::from_millis(120));
    for path in ["raw.log", "events.jsonl"] {
        assert_eq!(
            fs::read_to_string(s.data(&id).join(path))?
                .matches("before-recovery")
                .count(),
            1
        );
    }
    assert_eq!(resumed.sync.state, ContainerState::Running);
    let cancellation = s.client.stop(
        &id,
        ContainerStop {
            reason: StopReason::Cancelled,
            grace_secs: 1,
        },
    )?;
    assert_ne!(cancellation.code, 0);
    assert_ne!(cancellation.output.brief.status, BriefStatus::Ok);
    wait_until(|| !alive(child) && !alive(leader));
    assert_eq!(s.client.inspect(&id)?.sync.state, ContainerState::Stopped);
    Ok(())
}

#[test]
fn restart_backoff_timeout_and_layer_mounts() -> Test {
    let s = Service::new();
    let mut req = s.request("import time;time.sleep(4)", LifecycleMode::OneShot);
    req.control.timeout_secs = Some(1);
    let c = s.client.start(req)?;
    assert_ne!(
        s.wait(&c.container_id, ContainerState::Timeout)
            .sync
            .last_exit
            .unwrap()
            .code,
        0
    );
    let period = Instant::now();
    let req = s.request(
        "import sys;open('log','a').write('x');sys.exit(4)",
        LifecycleMode::LongRunning {
            auto_restart: true,
            restart_backoff_secs: 1,
        },
    );
    let c = s.client.start(req)?;
    let file = s.root.path().join("work/log");
    wait_until(|| fs::read_to_string(&file).is_ok_and(|v| v == "xx"));
    assert!(period.elapsed() >= Duration::from_secs(1));
    s.client.stop(&c.container_id, stop())?;
    thread::sleep(Duration::from_millis(1200));
    assert_eq!(fs::read_to_string(file)?, "xx");

    let mut req = s.request(
        r#"from pathlib import Path
p=Path(".genome/layers/base/data.json")
assert p.stat().st_mode & 0o222 == 0
print(p.read_text())"#,
        LifecycleMode::OneShot,
    );
    let artifact =
        FsArtifactStore::new(s.root.path().join("artifacts"))?.put(b"{}", "application/json")?;
    let layer = Layer {
        digest: artifact.sha256.clone(),
        name: "base".into(),
        version: "1".into(),
        tags: vec![],
        description: "read only".into(),
        entry: artifact.clone(),
        resources: [("data.json".into(), artifact)].into(),
        requires_shell: false,
        required_tools: Default::default(),
    };
    let digest = s.client.put_layer(layer)?;
    let mut image = s
        .client
        .query_images(&Default::default())?
        .into_iter()
        .find(|im| im.digest == req.image)
        .unwrap();
    image.layers.push(digest);
    image.digest = image.content_digest()?;
    req.image = s.client.put_image(image)?;
    let c = s.client.start(req.clone())?;
    s.wait(&c.container_id, ContainerState::Exited);
    let path = s.root.path().join("work/.genome/layers/base/data.json");
    fs::remove_file(&path)?;
    std::os::unix::fs::symlink(s.data(&c.container_id).join("state.json"), path)?;
    assert!(s.client.start(req).is_err());
    Ok(())
}

fn context(id: &str, req: &ContainerStart, endpoint: String) -> ContainerStartSpec {
    let work = req.workspace.workdir.clone();
    let b = agentgenome::core::protocol::primitives::AgentBootstrapBundle {
        run_id: "r".into(),
        node_id: "n".into(),
        worker_id: "w".into(),
        agent_id: id.into(),
        worker_goal: "demo".into(),
        mount_branch: "main".into(),
        worktree_path: work.clone(),
        pod_peers: vec![],
        io_inputs: vec![],
        io_outputs: vec![],
        write_paths: vec![],
        is_merger: false,
        node_required_outputs: vec![],
        memory_map: vec![],
    };
    ContainerStartSpec {
        run_id: "r".into(),
        node_id: "n".into(),
        worker_id: "w".into(),
        agent_id: id.into(),
        agent_ref: "demo".into(),
        model: None,
        reasoning_effort: None,
        session_mode: Default::default(),
        instructions: "".into(),
        worktree_path: work,
        allow_shell: false,
        host_tools: vec![],
        granted_tools: vec![],
        bootstrap: b,
        tool_endpoint: Some(endpoint),
        tool_token: Some("private-upstream".into()),
    }
}

#[test]
fn sidecar_routes_control_and_data_with_deny_audit() -> Test {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    fn endpoint() -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0; 4096];
            let n = s.read(&mut buf).unwrap();
            let hdr = String::from_utf8_lossy(&buf[..n]).to_string();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
            hdr
        });
        (url, handle)
    }
    let (api, control) = endpoint();
    let (hub, data) = endpoint();
    let s = Service::new();
    let mut req=s.request(r#"import os,json,urllib.request,urllib.error
base=os.environ['AGENTGENOME_ENDPOINT']
token=os.environ['AGENTGENOME_TOKEN']
assert token!='private-upstream'
def call(path,tool):
    request=urllib.request.Request(base+path,json.dumps({'tool':tool}).encode(),{'Authorization':'Bearer '+token})
    try: return urllib.request.urlopen(request,timeout=2).status
    except urllib.error.HTTPError as e: return e.code
assert call('/v1/agent/tool','expand')==403
assert call('/v1/data/unknown','x')==403
assert call('/v1/data/hub','invoke_sop')==200
assert call('/v1/agent/tool','query_memory')==200
print('{}')"#,LifecycleMode::OneShot);
    req.relation.allowed_targets = vec!["query_memory".into(), format!("hub={hub}/live")];
    let ctx = context("proxy", &req, api);
    s.client.start_named("proxy", req, Some(ctx))?;
    s.wait("proxy", ContainerState::Exited);
    let data = data.join().unwrap();
    assert!(data.starts_with("POST /live ") && !data.to_lowercase().contains("authorization:"));
    let control = control.join().unwrap();
    assert!(control.starts_with("POST /v1/agent/tool ") && control.contains("private-upstream"));
    let audit = fs::read_to_string(s.root.path().join("agentd/audit.jsonl"))?;
    assert_eq!(audit.matches("\"allowed\":false").count(), 2);
    assert_eq!(audit.matches("\"allowed\":true").count(), 2);
    assert!(!audit.contains("private-upstream"));
    let stored = fs::read_to_string(s.data("proxy").join("state.json"))?;
    assert!(!stored.contains("private-upstream") && !stored.contains("scope-"));
    Ok(())
}

fn compile_skill(
    meta: serde_json::Value,
) -> agentgenome::Result<agentgenome::core::protocol::compiler::CompiledPackage> {
    use agentgenome::cli::packages::compile_with_profile;
    let pkg = tempfile::tempdir()?;
    let dir = pkg.path();
    let skill = dir.join("layers/skill");
    fs::create_dir_all(skill.join("references"))?;
    fs::write(skill.join("layer.json"), meta.to_string())?;
    fs::write(skill.join("references/a&b.md"), "full rubric")?;
    fs::write(skill.join("INDEX.md"), "Read <a & b> on demand.\n")?;
    fs::create_dir_all(dir.join("layers/A/scripts"))?;
    for (name, extra) in [("A", "scripts/a.py"), ("B", "references/b.md")] {
        let root = dir.join("layers").join(name);
        fs::create_dir_all(root.join("references"))?;
        fs::write(
            root.join("layer.json"),
            json!({"entry":"INDEX.md","description":format!("Review {name}")}).to_string(),
        )?;
        fs::write(
            root.join("INDEX.md"),
            format!("INDEX_{name}\nRead references/rules.md"),
        )?;
        fs::write(root.join("references/rules.md"), format!("RULE_{name}"))?;
        fs::write(root.join(extra), format!("# {name}"))?;
    }
    fs::create_dir(dir.join("tests"))?;
    fs::write(dir.join("tests/smoke"), "review")?;
    fs::write(
        dir.join("review.md"),
        "---\nname: sample\nrole: reviewer\n---\na < b",
    )?;
    fs::write(
        dir.join("genome.yaml"),
        r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata: {name: review}
spec:
  runtime: {backend: claude, model: test}
  layers: [{name: skill, version: "1"}, {name: A, version: "1"}, {name: B, version: "1"}]
  nodes:
    - id: review
      workers:
        - id: inspect
          goal: Review changes
          quota: {maxDepth: 1}
          permissions: {allowedTools: [mention]}
          agents:
            - {name: sample, ref: review.md, index: tools/clean, tags: [test]}
"#,
    )?;
    compile_with_profile(dir, None, None, &Default::default())
}

#[test]
fn layer_entry_and_required_tools() -> Test {
    let pkg = compile_skill(json!({"entry":"INDEX.md","required_tools":["mention"]}))?;
    let layer = &pkg.graph.layers[&pkg.graph.images[0].image.layers[0]];
    assert_eq!(layer.entry, layer.resources["INDEX.md"]);
    assert!(layer.required_tools.contains("mention"));
    let denied =
        compile_skill(json!({"entry":"INDEX.md","required_tools":["query_memory"]})).unwrap_err();
    assert!(
        denied
            .to_string()
            .contains("layer skill exceeds worker permissions")
    );
    for inline in ["layer prompt", "../review.md", "missing.md", ""] {
        let pkg = compile_skill(json!({"entry":inline}))?;
        let layer = &pkg.graph.layers[&pkg.graph.images[0].image.layers[0]];
        assert!(
            pkg.blobs
                .iter()
                .any(|(art, bytes)| art == &layer.entry && bytes == inline.as_bytes())
        );
    }
    Ok(())
}

#[test]
fn llm_context_and_real_resume_argument() -> Test {
    use std::os::unix::fs::PermissionsExt;
    let s = Service::new();
    let driver = s.root.path().join("claude");
    fs::write(
        &driver,
        r#"#!/usr/bin/python3
import os,sys,json,xml.etree.ElementTree as xml
from pathlib import Path
prompt=sys.stdin.read()
doc=xml.fromstring(prompt)
assert doc.tag=="agent_context"
assert doc.findtext('entry')=="a < b"
layer=doc.find('layer')
assert layer.attrib==dict(name='skill',root='.genome/layers/skill',
    description="""Review "A" & 'B' <rules>\nline\tcolumn\rend""",
    files='INDEX.md,references/a&b.md'), layer.attrib
assert 'Review &quot;A&quot; &amp; &apos;B&apos; &lt;rules&gt;' in prompt
root=Path(layer.attrib['root'])
assert layer.text==(root/'INDEX.md').read_text()=="Read <a & b> on demand.\n"
assert (root/'references/a&b.md').read_text()=="full rubric" and "full rubric" not in prompt
assert len(doc.findall('layer'))==3
for name,files in [('A','INDEX.md,references/rules.md,scripts/a.py'),
                   ('B','INDEX.md,references/b.md,references/rules.md')]:
    card=doc.find(f"layer[@name='{name}']")
    assert card.attrib==dict(name=name,root=f'.genome/layers/{name}',
        description=f'Review {name}',files=files), card.attrib
    root=Path(card.attrib['root'])
    assert card.text==(root/'INDEX.md').read_text()==f"INDEX_{name}\nRead references/rules.md"
    assert f'RULE_{name}' not in prompt
    assert (root/'references/rules.md').read_text()==f'RULE_{name}'
assert json.loads(doc.findtext('io_contract'))['outputs']==[]
if json.loads(doc.findtext('input'))['seq']==2:
    assert sys.argv[sys.argv.index('--resume')+1]=='continuous'
print(json.dumps(dict(type='init',session_id='continuous')))
"#,
    )?;
    fs::set_permissions(driver, fs::Permissions::from_mode(0o700))?;
    let store = FsArtifactStore::new(s.root.path().join("artifacts"))?;
    let pkg = compile_skill(json!({
        "entry": "INDEX.md", "description": "Review \"A\" & 'B' <rules>\nline\tcolumn\rend"
    }))?;
    for (art, bytes) in pkg.blobs {
        store.put(&bytes, &art.media_type)?;
    }
    for layer in pkg.graph.layers.into_values() {
        s.client.put_layer(layer)?;
    }
    let mut req = s.request(
        "unused",
        LifecycleMode::LongRunning {
            auto_restart: false,
            restart_backoff_secs: 1,
        },
    );
    req.image = s.client.put_image(pkg.graph.images[0].image.clone())?;
    req.control
        .env
        .insert("PATH".into(), s.root.path().display().to_string());
    let ctx = context("llm", &req, "http://127.0.0.1:0".into());
    s.client.start_named("llm", req, Some(ctx))?;
    assert_eq!(
        s.wait("llm", ContainerState::Idle)
            .sync
            .session_id
            .as_deref(),
        Some("continuous")
    );
    s.client.send("llm", input(2))?;
    let end = s.wait("llm", ContainerState::Idle);
    assert_eq!(end.sync.input_seq, 2);
    assert_eq!(end.sync.last_exit.unwrap().code, 0);
    let output = Command::new(env!("CARGO_BIN_EXE_agentgenome"))
        .args([
            "agentd",
            "images",
            "--tag",
            "test",
            "--index-prefix",
            "tools/",
            "--data-dir",
        ])
        .arg(s.root.path())
        .output()?;
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Vec<AgentImage>>(&output.stdout)?.len(),
        2
    );
    Ok(())
}

#[test]
fn normal_exit_and_auto_restart_while_agentd_offline() -> Test {
    let mut s = Service::new();
    let req = s.request(
        r#"import os,sys,time
pid=os.fork()
if not pid:
    # Linux 还会收割脱组后代，其他平台由 supervisor 清理原进程组。
    if sys.platform == 'linux':
        os.setpgid(0,0)
    time.sleep(6)
    os._exit(0)
open("descendant","w").write(str(pid))
time.sleep(0.5)
print('{}')"#,
        LifecycleMode::OneShot,
    );
    let c = s.client.start(req)?;
    let req = s.request(
        "import time;open('attempts','a').write('x');time.sleep(.3);exit(1)",
        LifecycleMode::LongRunning {
            auto_restart: true,
            restart_backoff_secs: 1,
        },
    );
    let daemon = s.client.start(req)?;
    let work = s.root.path().join("work");
    wait_until(|| work.join("descendant").exists() && work.join("attempts").exists());
    s.proc.kill()?;
    s.proc.wait()?;
    let pid: u32 = fs::read_to_string(work.join("descendant"))?.parse()?;
    thread::sleep(Duration::from_millis(750));
    s.proc = spawn(s.root.path());
    s.ready();
    let state = s.wait(&c.container_id, ContainerState::Exited);
    assert_eq!(state.sync.last_exit.unwrap().code, 0);
    assert!(!alive(pid));
    wait_until(|| fs::read_to_string(work.join("attempts")).is_ok_and(|v| v.len() >= 2));
    s.client.stop(&daemon.container_id, stop())?;
    Ok(())
}

#[test]
fn stop_grace_does_not_block_another_container_timeout() -> Test {
    let s = Service::new();
    let slow=s.client.start(s.request("import signal,time; signal.signal(signal.SIGTERM,signal.SIG_IGN);open('ready','w').close();time.sleep(6)",LifecycleMode::OneShot))?;
    wait_until(|| s.root.path().join("work/ready").exists());
    let mut req = s.request("import time;time.sleep(8)", LifecycleMode::OneShot);
    req.control.timeout_secs = Some(1);
    let timed = s.client.start(req)?;
    let client = s.client.clone();
    let waiter = thread::spawn(move || {
        client.stop(
            &slow.container_id,
            ContainerStop {
                reason: StopReason::Cancelled,
                grace_secs: 3,
            },
        )
    });
    let begin = Instant::now();
    s.wait(&timed.container_id, ContainerState::Timeout);
    assert!(begin.elapsed() < Duration::from_millis(2300));
    waiter.join().unwrap()?;
    Ok(())
}

#[test]
fn retry_reappearing_program_after_failed_relaunch() -> Test {
    use std::os::unix::fs::PermissionsExt;
    let s = Service::new();
    let mut req = s.request(
        "unused",
        LifecycleMode::LongRunning {
            auto_restart: true,
            restart_backoff_secs: 1,
        },
    );
    let work = s.root.path().join("work");
    let executable = work.join("reappears");
    fs::write(&executable, "#!/bin/sh\nmv reappears saved\nexit 1\n")?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    let mut im = s.client.query_images(&Default::default())?.remove(0);
    im.entry = EntrySpec::Script {
        command: vec![executable.display().to_string()],
    };
    im.digest = im.content_digest()?;
    req.image = s.client.put_image(im)?;
    let c = s.client.start(req)?;
    wait_until(|| work.join("saved").exists());
    thread::sleep(Duration::from_millis(1450));
    fs::write(&executable, "#!/bin/sh\necho yes > again\nsleep 4\n")?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    wait_until(|| work.join("again").exists());
    s.client.stop(&c.container_id, stop())?;
    Ok(())
}
