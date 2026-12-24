use super::store::{Store, safe_path};
use super::*;
use crate::adapter::{
    AgentEvent, CliDriver, CliVendor, PiDriver, VendorDriver, drivers::ScriptDriver, fold_events,
};
use crate::core::protocol::{
    entities::{BriefKind, BriefStatus, ControlBrief, SERVICE_BIND_FAILURE, WorkloadPolicy},
    image::{EntrySpec, IoEntry},
    model::{Usage, new_id},
};
use std::os::unix::process::CommandExt;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Record {
    #[serde(flatten)]
    pub view: AgentContainer,
    pub req: ContainerStart,
    pub context: Option<ContainerStartSpec>,
    token_hash: String,
    #[serde(default)]
    waiting_seq: Option<u64>,
    stopping: bool,
    captured: u64,
    stderr_offset: u64,
    raw_end: u64,
    events_end: u64,
    first_input: ActivationInput,
    guard_pid: u32,
    guard_ticks: Option<u64>,
    start_ticks: Option<u64>,
    restart_at: Option<i64>,
}

type Records = BTreeMap<String, Record>;

pub(super) struct Manager {
    pub store: Store,
    records: Mutex<Records>,
    endpoint: String,
    teacher_secret: String,
}

fn running(r: &Record) -> bool {
    matches!(
        r.view.sync.state,
        ContainerState::Running | ContainerState::Created
    )
}
fn denied() -> Error {
    Error::unauthorized("only relation.parent controls this container")
}
#[cfg(target_os = "linux")]
fn ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit_once(") ")?.1;
    if fields.starts_with("Z ") {
        return None;
    }
    fields.split_whitespace().nth(19)?.parse().ok()
}
#[cfg(target_os = "macos")]
pub(crate) fn ticks(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // SAFETY: PROC_PIDTBSDINFO 同步写入对齐且足长的 proc_bsdinfo 缓冲区。
    // 该结构只含整数和整数数组，已预先清零，仅在返回完整结构时读取。
    let info = unsafe {
        if libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        ) != size
        {
            return None;
        }
        info.assume_init()
    };
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    let micros = info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec;
    (micros != 0).then_some(micros)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ticks(_pid: u32) -> Option<u64> {
    None
}
fn signal_group(id: u32, sig: i32) -> bool {
    let Ok(id) = i32::try_from(id) else {
        return false;
    };
    if id <= 1 {
        return false;
    }
    // SAFETY: a positive, bounded group ID is negated to target only our session.
    unsafe { libc::kill(-id, sig) == 0 }
}
fn live(r: &Record) -> bool {
    r.view.pgid.is_some_and(|id| {
        r.view.pid == Some(id)
            && r.start_ticks.is_some()
            && ticks(id) == r.start_ticks
            && signal_group(id, 0)
    })
}
fn terminate(r: &Record, grace: u64) {
    if let Some(id) = r.view.pgid
        && live(r)
    {
        signal_group(id, libc::SIGTERM);
        let since = Instant::now();
        while since.elapsed() < Duration::from_secs(grace) && signal_group(id, 0) {
            thread::sleep(Duration::from_millis(15));
        }
        signal_group(id, libc::SIGKILL);
    }
}

/// Only this short-lived parent owns waitpid. It survives a restart of the socket
/// service, reaps descendants and atomically records the actual exit status.
pub fn supervise(args: &[String]) -> Result<()> {
    let [output, receipt, program, argv @ ..] = args else {
        return Err(Error::invalid("invalid supervisor arguments"));
    };
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["agentd", "__exec", program]);
    cmd.args(argv).stdout(fs::File::create(output)?);
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_CHILD_SUBREAPER takes an integer flag, no borrowed pointers.
    if unsafe {
        libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: after fork, only setsid and the thread-local errno are accessed.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut worker = cmd.spawn()?;
    let pid = worker.id();
    if writeln!(std::io::stdout(), "{pid}").is_err() {
        signal_group(pid, libc::SIGKILL);
    }
    let status = worker.wait()?;
    // Descendants still in the session cannot outlive a turn.
    signal_group(pid, libc::SIGKILL);
    // This supervisor is single threaded and has no other children. Reap even
    // descendants which changed group, repeating when another level is adopted.
    #[cfg(target_os = "linux")]
    loop {
        let pids = fs::read_to_string("/proc/thread-self/children")?;
        if pids.trim().is_empty() {
            break;
        }
        for child in pids
            .split_whitespace()
            .filter_map(|v| v.parse::<i32>().ok())
            .filter(|v| *v > 1)
        {
            // SAFETY: the child PID cannot be recycled until this parent reaps it.
            // No signal handler or other thread can concurrently call waitpid here.
            unsafe {
                libc::kill(child, libc::SIGKILL);
                libc::waitpid(child, std::ptr::null_mut(), 0);
            }
        }
    }
    atomic(
        Path::new(receipt),
        &encode(&(std::process::id(), status.code().unwrap_or(1), now()))?,
        false,
    )
}

/// Wait for the creation record to become durable before executing user code.
/// Read exactly one byte, leaving the remainder of stdin for the program.
pub fn exec_turn(args: &[String]) -> Result<()> {
    use std::os::fd::AsFd;
    let Some((program, argv)) = args.split_first() else {
        return Err(Error::invalid("missing program"));
    };
    let mut gate = [0];
    fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?).read_exact(&mut gate)?;
    if gate != [1] {
        return Err(Error::invalid("start not committed"));
    }
    Err(Command::new(program).args(argv).exec().into())
}

fn token_hash(t: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(t.as_bytes()))
}

fn wait_status(r: &Record, dir: &Path, child: &mut Option<Child>) -> Result<Option<(i32, i64)>> {
    let path = dir.join("exit.json");
    if let Some(guard) = child
        && guard.try_wait()?.is_none()
    {
        return Ok(None);
    }
    *child = None;
    if live(r) {
        return Ok(None);
    }
    if path.is_file() {
        let (guard_id, code, completed): (u32, i32, i64) = decode(&fs::read(path)?)?;
        if guard_id == r.guard_pid {
            return Ok(Some((code, completed)));
        }
    }
    if r.guard_ticks
        .is_some_and(|start| ticks(r.guard_pid) == Some(start))
    {
        return Ok(None);
    }
    // A forced death of both the guard and worker cannot prove success.
    Ok(Some((1, now())))
}

impl Manager {
    fn records(&self) -> MutexGuard<'_, Records> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn open(store: Store) -> Result<Arc<Self>> {
        let listener = proxy::bind(&store.root)?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let m = Arc::new(Self {
            store,
            endpoint,
            teacher_secret: new_id("service"),
            records: Mutex::new(BTreeMap::new()),
        });
        proxy::serve(listener, m.clone())?;
        for entry in fs::read_dir(m.store.root.join("containers"))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path().join("state.json");
            if !path.is_file() {
                continue;
            }
            let mut r: Record = decode(&fs::read(&path)?)?;
            r.view.needs_context = r.context.is_some();
            let id = r.view.container_id.clone();
            if m.store.container(&id)? != entry.path() {
                return Err(Error::invalid("incorrect state directory"));
            }
            // Undo an interrupted append before replaying from the last durable cursor.
            for (name, end) in [("raw.log", r.raw_end), ("events.jsonl", r.events_end)] {
                let dest = fs::OpenOptions::new()
                    .write(true)
                    .open(entry.path().join(name))?;
                if dest.metadata()?.len() > end {
                    dest.set_len(end)?;
                }
            }
            if r.stopping {
                terminate(&r, 0);
                r.stopping = false;
                r.restart_at = None;
                m.finish(
                    &mut r,
                    ContainerState::Stopped,
                    143,
                    Some("interrupted stop".into()),
                    Default::default(),
                    Default::default(),
                )?;
            }
            let needs_monitor = running(&r) || r.restart_at.is_some();
            m.records().insert(id.clone(), r);
            if needs_monitor {
                m.monitor(id, None);
            }
        }
        Ok(m)
    }
    pub(super) fn acknowledge_wait(&self, request: &Record) -> Result<()> {
        let mut all = self.records();
        let current = all.get_mut(&request.view.container_id).ok_or_else(denied)?;
        if !running(current)
            || current.token_hash != request.token_hash
            || current.view.sync.input_seq != request.view.sync.input_seq
        {
            return Err(denied());
        }
        let mut next = current.clone();
        next.waiting_seq = Some(next.view.sync.input_seq);
        self.save(&next)?;
        *current = next;
        Ok(())
    }
    pub fn by_token(&self, t: &str) -> Option<Record> {
        self.records()
            .values()
            .find(|r| running(r) && r.token_hash == token_hash(t))
            .cloned()
    }
    pub(super) fn serves(&self, name: &str, url: &str) -> bool {
        let Ok(addr) = WorkloadPolicy::service_address(url) else {
            return false;
        };
        let provider = self
            .records()
            .values()
            .find(|r| {
                let env = &r.req.control.env;
                !r.stopping
                    && r.view.sync.state == ContainerState::Running
                    && env.get("AG_SERVICE_NAME").is_some_and(|n| n == name)
                    && env.get("AG_SERVICE_ENDPOINT").is_some_and(|u| u == url)
            })
            .cloned();
        provider.is_some_and(|r| {
            r.view
                .pid
                .is_some_and(|pid| live(&r) && listener::owns_listener(pid, addr) && live(&r))
        })
    }
    // A service-scoped capability for the Teacher bridge. Never forward the
    // publisher credential or a token that can be used to call the sidecar.
    pub(super) fn owns_service(&self, id: &str, url: &str, proof: &str) -> Option<String> {
        let addr = WorkloadPolicy::service_address(url).ok()?;
        let r = self.records().get(id).cloned()?;
        // Only an attached controller has the scoped, process-signed identity.
        // It is stripped from state.json and replaced before launching a Pod.
        let expected = r.context.as_ref()?.tool_token.as_deref()?;
        if !expected.starts_with("scoped|")
            || expected.len() != proof.len()
            || expected
                .bytes()
                .zip(proof.bytes())
                .fold(0u8, |v, (a, b)| v | (a ^ b))
                != 0
        {
            return None;
        }
        let pid = r.view.pid?;
        if r.stopping
            || r.view.sync.state != ContainerState::Running
            || r.req.control.env.get("AG_SERVICE_ENDPOINT")? != url
            || !live(&r)
            || !listener::owns_listener(pid, addr)
            || !live(&r)
        {
            return None;
        }
        Some(self.teacher_key(&r))
    }
    // Per-process entropy never enters Pod state or the service environment.
    fn teacher_key(&self, r: &Record) -> String {
        token_hash(&format!(
            "teacher-v1:{}:{}",
            r.token_hash, self.teacher_secret
        ))
    }
    pub(super) fn verify_teacher(&self, token: &str, proof: &str) -> bool {
        self.by_token(token).is_some_and(|r| {
            let key = self.teacher_key(&r);
            !r.stopping
                && r.req.control.env.contains_key("AG_SERVICE_ENDPOINT")
                && key.len() == proof.len()
                && key
                    .bytes()
                    .zip(proof.bytes())
                    .fold(0u8, |v, (a, b)| v | (a ^ b))
                    == 0
        })
    }
    pub fn inspect(&self, id: &str) -> Result<AgentContainer> {
        self.records()
            .get(id)
            .map(|r| r.view.clone())
            .ok_or_else(|| Error::not_found(id))
    }
    pub fn ps(&self, q: &AgentdQuery) -> Result<Vec<AgentContainer>> {
        let filter = if q.index_prefix.is_some() || !q.tags.is_empty() {
            Some(self.store.images(q)?)
        } else {
            None
        };
        Ok(self
            .records()
            .values()
            .filter(|r| {
                q.state.is_none_or(|s| s == r.view.sync.state)
                    && filter
                        .as_ref()
                        .is_none_or(|imgs| imgs.iter().any(|im| im.digest == r.view.image))
            })
            .map(|r| r.view.clone())
            .collect())
    }
    fn save(&self, r: &Record) -> Result<()> {
        // Upstream credentials are refreshed by the controller after reconnect.
        let mut saved = r.clone();
        if let Some(ctx) = &mut saved.context {
            ctx.tool_token = None;
        }
        atomic(
            &self
                .store
                .container(&r.view.container_id)?
                .join("state.json"),
            &encode(&saved)?,
            false,
        )
    }
    pub fn start(
        self: &Arc<Self>,
        parent: &str,
        id: String,
        req: ContainerStart,
        context: Option<ContainerStartSpec>,
    ) -> Result<AgentContainer> {
        if parent.is_empty() || parent != req.relation.parent {
            return Err(denied());
        }
        if context
            .as_ref()
            .is_some_and(|s| s.agent_id != id || s.worktree_path != req.workspace.workdir)
        {
            return Err(Error::invalid("invalid controller context"));
        }
        let mut all = self.records();
        if let Some(existing) = all.get_mut(&id) {
            let mut original = existing.req.clone();
            original.input = existing.first_input.clone();
            let mut registered = existing.context.clone();
            if let (Some(prev), Some(current)) = (&mut registered, &context) {
                prev.tool_token = current.tool_token.clone();
                prev.tool_endpoint = current.tool_endpoint.clone();
                if existing.view.sync.state == ContainerState::Idle
                    && prev.bootstrap.mount_branch != current.bootstrap.mount_branch
                {
                    let path = Path::new(&current.worktree_path);
                    if !path.is_dir() || path.canonicalize()? != path {
                        return Err(Error::invalid("invalid rebind directory"));
                    }
                    prev.bootstrap
                        .mount_branch
                        .clone_from(&current.bootstrap.mount_branch);
                    prev.bootstrap
                        .worktree_path
                        .clone_from(&current.bootstrap.worktree_path);
                    prev.worktree_path.clone_from(&current.worktree_path);
                    original
                        .workspace
                        .workdir
                        .clone_from(&current.worktree_path);
                }
            }
            if original == req && registered == context {
                let mut next = existing.clone();
                next.view.needs_context = false;
                next.view.mount_branch = context.as_ref().map(|c| c.bootstrap.mount_branch.clone());
                next.context = context;
                next.req.workspace = req.workspace;
                self.save(&next)?;
                *existing = next;
                return Ok(existing.view.clone());
            }
            return Err(Error::invalid("different start for existing container"));
        }
        let dir = self.store.container(&id)?;
        fs::create_dir_all(&dir)?;
        let mut r = Record {
            view: AgentContainer {
                needs_context: false,
                mount_branch: context.as_ref().map(|c| c.bootstrap.mount_branch.clone()),
                container_id: id.clone(),
                image: req.image.clone(),
                lifecycle: req.control.lifecycle.clone(),
                relation: req.relation.clone(),
                pid: None,
                pgid: None,
                sync: AgentSyncState {
                    state: ContainerState::Created,
                    session_id: None,
                    input_seq: req.input.seq,
                    last_exit: None,
                    state_since_ms: now(),
                },
            },
            first_input: req.input.clone(),
            req,
            context,
            token_hash: String::new(),
            waiting_seq: None,
            stopping: false,
            captured: 0,
            stderr_offset: 0,
            raw_end: 0,
            events_end: 0,
            guard_pid: 0,
            guard_ticks: None,
            restart_at: None,
            start_ticks: None,
        };
        let child = self.launch(&mut r)?;
        let view = r.view.clone();
        all.insert(id.clone(), r);
        drop(all);
        self.monitor(id, Some(child));
        Ok(view)
    }
    pub fn send(self: &Arc<Self>, parent: &str, id: &str, input: ActivationInput) -> Result<u64> {
        let mut all = self.records();
        let r = all.get_mut(id).ok_or_else(|| Error::not_found(id))?;
        if r.view.relation.parent != parent {
            return Err(denied());
        }
        if input.seq <= r.view.sync.input_seq {
            return Ok(r.view.sync.input_seq);
        }
        if r.view.sync.state != ContainerState::Idle || r.stopping || r.restart_at.is_some() {
            return Err(Error::invalid("send requires Idle"));
        }
        let seq = input.seq;
        let mut next = r.clone();
        next.req.input = input;

        let child = self.launch(&mut next)?;
        *r = next;
        drop(all);
        self.monitor(id.to_owned(), Some(child));
        Ok(seq)
    }
    pub fn stop(&self, parent: &str, id: &str, stop: ContainerStop) -> Result<ContainerExit> {
        let mut all = self.records();
        let r = all.get_mut(id).ok_or_else(|| Error::not_found(id))?;
        if r.view.relation.parent != parent {
            return Err(denied());
        }
        if let Some(exit) = &r.view.sync.last_exit
            && !running(r)
            && r.restart_at.is_none()
            && r.view.sync.state != ContainerState::Idle
        {
            // A repeated Stop acknowledges the same state as the first call.
            let mut receipt = exit.clone();
            if r.view.sync.state == ContainerState::Stopped {
                receipt.state = ContainerState::Stopped;
            }
            return Ok(receipt);
        }
        if r.stopping {
            return Err(Error::new(crate::ErrorCode::Busy, "stop in progress"));
        }
        if !running(r)
            && r.restart_at.is_none()
            && r.view.sync.state == ContainerState::Idle
            && let Some(mut exit) = r.view.sync.last_exit.clone()
        {
            // Releasing an idle session is not another (failed) turn.
            let mut done = r.clone();
            exit.state = ContainerState::Stopped;
            // Stop returns an acknowledgement. The recorded turn remains
            // unchanged, including its original state, metrics, and reason.
            done.view.sync.state = ContainerState::Stopped;
            done.view.sync.state_since_ms = now();
            done.view.pid = None;
            done.view.pgid = None;
            done.start_ticks = None;
            done.token_hash.clear();
            self.save(&done)?;
            *r = done;
            return Ok(exit);
        }
        let mut stopping = r.clone();
        stopping.stopping = true;
        self.save(&stopping)?;
        r.stopping = true;
        drop(all);
        terminate(&stopping, stop.grace_secs);
        let mut all = self.records();
        let r = all.get_mut(id).ok_or_else(|| Error::not_found(id))?;
        if !r.stopping || r.token_hash != stopping.token_hash {
            return Err(Error::invalid("different container generation"));
        }
        r.stopping = false;
        r.restart_at = None;
        self.finish(
            r,
            ContainerState::Stopped,
            143,
            Some(format!("{:?}", stop.reason)),
            Default::default(),
            Default::default(),
        )
    }
    pub fn remove(&self, parent: &str, id: &str) -> Result<()> {
        let mut all = self.records();
        let r = all.get(id).ok_or_else(|| Error::not_found(id))?;
        if r.view.relation.parent != parent {
            return Err(denied());
        }
        if running(r) || r.view.sync.state == ContainerState::Idle || r.restart_at.is_some() {
            return Err(Error::invalid("stop before removing a container"));
        }
        fs::remove_dir_all(self.store.container(id)?)?;
        all.remove(id);
        Ok(())
    }
    fn launch(&self, r: &mut Record) -> Result<Child> {
        let dir = self.store.container(&r.view.container_id)?;
        let im = self.store.image(&r.view.image)?;
        let token = new_id("scope");
        r.token_hash = token_hash(&token);
        r.req.input.brief.validate()?;
        for art in r.req.input.artifacts.values() {
            art.validate()?;
        }
        let work = Path::new(&r.req.workspace.workdir);
        if !work.is_absolute() || !work.is_dir() || work.canonicalize()? != work {
            return Err(Error::invalid("expected a canonical workspace directory"));
        }
        let mut layers = String::new();
        for id in &im.layers {
            let layer = self.store.layer(id)?;
            let root = format!(".genome/layers/{}", layer.name);
            for (path, art) in &layer.resources {
                let out = safe_path(work, &format!("{root}/{path}"), true)?;
                let bytes = self.store.artifacts.get(art)?;
                if out.exists() && fs::read(&out)? != bytes {
                    return Err(Error::invalid("conflicting layer file"));
                }
                atomic(&out, &bytes, true)?;
            }
            let entry = self.store.artifacts.get(&layer.entry)?;
            let files = layer
                .resources
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",");
            layers.push_str(&format!(
                r#"<layer name="{}" root="{}" description="{}" files="{}">{}</layer>"#,
                xml_attr(&layer.name),
                xml_attr(&root),
                xml_attr(&layer.description),
                xml_attr(&files),
                xml(&String::from_utf8_lossy(&entry))
            ));
        }
        for io in &im.inputs {
            read_io(io, work, &dir)?;
        }
        let contract = serde_json::json!({"inputs":im.inputs,"outputs":im.outputs});
        let path = dir.join("io.json");
        atomic(&path, &encode(&contract)?, true)?;
        let mut launch = match &im.entry {
            EntrySpec::Script { command } => {
                if matches!(r.view.lifecycle, LifecycleMode::LongRunning { .. })
                    && r.view.sync.session_id.is_none()
                {
                    r.view.sync.session_id = Some(new_id("session"));
                }
                ScriptDriver::launch(command, &r.req.input)?
            }
            EntrySpec::Llm {
                instructions,
                runtime,
            } => {
                let mut spec = r
                    .context
                    .clone()
                    .ok_or_else(|| Error::invalid("LLM requires controller context"))?;
                let rt = runtime
                    .as_ref()
                    .ok_or_else(|| Error::invalid("LLM requires a runtime"))?;
                let driver = vendor(&rt.backend)?;
                if matches!(r.view.lifecycle, LifecycleMode::LongRunning { .. }) {
                    spec.session_mode = crate::core::protocol::entities::SessionMode::Resumable;
                }
                spec.model = rt.model.clone();
                spec.reasoning_effort = rt.reasoning_effort.clone();
                let text = self.store.artifacts.get(instructions)?;
                spec.instructions =
                    String::from_utf8(text).map_err(|_| Error::invalid("bad LLM entry"))?;
                spec.tool_endpoint = Some(self.endpoint.clone());
                spec.tool_token = Some(token.clone());
                let input = serde_json::to_string(&r.req.input)
                    .map_err(|e| Error::invalid(e.to_string()))?;
                let prompt = format!(
                    "<agent_context><entry>{}</entry>{layers}<io_contract>{}</io_contract><input>{}</input><sandbox>{}</sandbox></agent_context>",
                    xml(&spec.instructions),
                    xml(&contract.to_string()),
                    xml(&input),
                    xml(&serde_json::to_string(&spec.bootstrap)
                        .map_err(|e| Error::invalid(e.to_string()))?)
                );
                let turn = TurnInput {
                    delivery_seq: r.req.input.seq,
                    messages: vec![],
                    rendered_prompt: prompt,
                    session_ref: r.view.sync.session_id.clone(),
                };
                // 与 agent-mcp 按同一逗号边界识别工具。服务绑定 name=URL 不授予工具权限。
                let allowed = &r.req.relation.allowed_targets;
                spec.granted_tools = spec
                    .granted_tools
                    .iter()
                    .flat_map(|s| s.split(','))
                    .filter(|s| {
                        let tool = s.trim();
                        if tool == "call_service" || tool.starts_with("call_service:") {
                            !tool.contains('=') && allowed.iter().any(|t| t == tool)
                        } else {
                            true
                        }
                    })
                    .map(str::to_owned)
                    .collect();
                let mount = crate::adapter::runtime::tool_mount(
                    &dir,
                    driver.name(),
                    &spec,
                    r.req
                        .control
                        .env
                        .get("AG_MANAGED_SERVICES")
                        .map(String::as_str),
                )?;
                let mut launch = driver.build_launch(
                    &spec,
                    &turn,
                    turn.session_ref.as_deref(),
                    mount.as_ref(),
                )?;
                if driver.name() == "codex" {
                    let home = dir.join("codex-home");
                    crate::adapter::materialize_sanitized_codex_home(
                        crate::adapter::runtime::resolve_host_codex_home().as_deref(),
                        &home,
                    )?;
                    launch
                        .env
                        .insert("CODEX_HOME".into(), home.display().to_string());
                }
                launch
            }
        };
        let receipt = dir.join("exit.json");
        if receipt.exists() {
            fs::remove_file(&receipt)?;
        }
        let executable = std::env::current_exe()?;
        let mut cmd = Command::new(&executable);
        cmd.args(["agentd", "__supervise"])
            .arg(dir.join("stdout"))
            .arg(receipt)
            .arg(&launch.program);
        if matches!(im.entry, EntrySpec::Script { .. }) {
            cmd.env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", work);
        }
        // Script checks start with a cleared environment. Resolve package compilation
        // against the running CLI even when the shell has an older release in PATH.
        if matches!(
            executable.file_name().and_then(|s| s.to_str()),
            Some("agentgenome" | "agentgenome.exe")
        ) && !r.req.control.env.contains_key("AGENTGENOME_BIN")
        {
            cmd.env("AGENTGENOME_BIN", &executable);
        }
        launch
            .env
            .insert("AGENTGENOME_ENDPOINT".into(), self.endpoint.clone());
        launch.env.insert("AGENTGENOME_TOKEN".into(), token.clone());
        cmd.current_dir(work)
            .args(&launch.args)
            // 只采用 Controller 下发的本次路由标记。
            .env_remove("AG_MANAGED_SERVICES")
            .envs(&r.req.control.env)
            .envs(&launch.env)
            .env("AG_IO_CONTRACT_PATH", path)
            .env("AG_INPUT_SEQ", r.req.input.seq.to_string())
            .env(
                "AG_SESSION_ID",
                r.view.sync.session_id.as_deref().unwrap_or(""),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(fs::File::create(dir.join("stderr"))?);
        use std::io::BufRead;
        let mut child = cmd.spawn()?;
        let out = child
            .stdout
            .take()
            .ok_or_else(|| Error::internal("missing supervisor output"))?;
        let mut message = String::new();
        std::io::BufReader::new(out).read_line(&mut message)?;
        let Ok(pid) = message.trim().parse::<u32>() else {
            let _ = child.wait();
            return Err(Error::new(
                crate::ErrorCode::BackendUnavailable,
                "failed to start worker",
            ));
        };
        r.captured = 0;
        r.guard_pid = child.id();
        r.guard_ticks = ticks(child.id());
        r.view.pid = Some(pid);
        r.view.pgid = Some(pid);
        r.start_ticks = ticks(pid);
        r.restart_at = None;
        r.view.sync.state = if r.req.control.env.contains_key("AG_SERVICE_ENDPOINT") {
            ContainerState::Created
        } else {
            ContainerState::Running
        };
        r.view.sync.state_since_ms = now();
        r.view.sync.input_seq = r.req.input.seq;
        r.view.sync.last_exit = None;
        if let Err(e) = (|| -> Result<()> {
            r.stderr_offset = 0;
            r.raw_end = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("raw.log"))?
                .metadata()?
                .len();
            log(
                &dir,
                &AgentEvent::TurnStarted {
                    delivery_seq: r.req.input.seq,
                },
            )?;
            r.events_end = fs::metadata(dir.join("events.jsonl"))?.len();
            self.save(r)
        })() {
            signal_group(pid, libc::SIGKILL);
            let _ = child.wait();
            return Err(e);
        }
        if let Some(mut stdin) = child.stdin.take() {
            thread::spawn(move || {
                if stdin.write_all(&[1]).is_ok() {
                    let _ = stdin.write_all(launch.stdin_payload.as_bytes());
                }
            });
        }
        Ok(child)
    }
    fn monitor(self: &Arc<Self>, id: String, mut child: Option<Child>) {
        let m = self.clone();
        thread::spawn(move || {
            let result = m.watch(&id, &mut child);
            if let Err(e) = result {
                eprintln!("agentd monitor {id}: {e}");
                let mut records = m.records();
                if let Some(r) = records.get_mut(&id)
                    && running(r)
                {
                    terminate(r, 0);
                    r.restart_at = None;
                    let _ = m.finish(
                        r,
                        ContainerState::Failed,
                        1,
                        Some(e.to_string()),
                        Default::default(),
                        Default::default(),
                    );
                }
            }
            if let Some(mut guard) = child {
                let _ = guard.wait();
            }
        });
    }

    fn watch(&self, id: &str, child: &mut Option<Child>) -> Result<()> {
        let dir = self.store.container(id)?;

        let mut events = Vec::new();
        let Some(initial) = self.records().get(id).cloned() else {
            return Ok(());
        };
        let service = initial
            .req
            .control
            .env
            .get("AG_SERVICE_ENDPOINT")
            .map(|s| WorkloadPolicy::service_address(s))
            .transpose()?;
        let mut next_check = Instant::now();
        let mut read = initial.captured;
        let mut expected_token = initial.token_hash;
        let im = self.store.image(&initial.view.image)?;
        let driver = match &im.entry {
            EntrySpec::Llm {
                runtime: Some(rt), ..
            } => Some(vendor(&rt.backend)?),
            _ => None,
        };
        if let Some(d) = driver.as_deref()
            && read > 0
        {
            let mut prefix = Vec::new();
            fs::File::open(dir.join("stdout"))?
                .take(read)
                .read_to_end(&mut prefix)?;
            for line in String::from_utf8_lossy(&prefix).lines() {
                events.extend(d.parse_event_lines(line));
            }
        }
        loop {
            thread::sleep(Duration::from_millis(25));
            // Inspect the socket table outside the global records mutex. During
            // startup the controller observes Created, never a routable Running.
            let probe = if let Some(addr) = service
                && Instant::now() >= next_check
            {
                let record = {
                    let all = self.records();
                    let Some(r) = all.get(id) else {
                        return Ok(());
                    };
                    r.clone()
                };
                next_check = Instant::now()
                    + if record.view.sync.state == ContainerState::Created {
                        Duration::from_millis(80)
                    } else {
                        Duration::from_secs(1)
                    };
                Some(record.view.pid.is_some_and(|pid| {
                    live(&record) && listener::owns_listener(pid, addr) && live(&record)
                }))
            } else {
                None
            };
            let mut all = self.records();
            let Some(r) = all.get_mut(id) else {
                return Ok(());
            };
            if r.stopping || r.token_hash != expected_token {
                return Ok(());
            }
            if let Some(ts) = r.restart_at {
                if now() >= ts {
                    let mut next = r.clone();
                    match self.launch(&mut next) {
                        Ok(proc) => {
                            *r = next;
                            *child = Some(proc);
                        }
                        Err(e) => {
                            schedule_restart(r);
                            self.finish(
                                r,
                                ContainerState::Failed,
                                1,
                                Some(e.to_string()),
                                Default::default(),
                                Default::default(),
                            )?;
                            continue;
                        }
                    }
                    expected_token = r.token_hash.clone();
                    read = 0;
                    events.clear();
                }
                continue;
            }
            if !running(r) {
                return Ok(());
            }

            let receipt = wait_status(r, &dir, child)?;
            if let Some(addr) = service {
                let starting = r.view.sync.state == ContainerState::Created;
                if starting && receipt.is_none() && probe == Some(true) {
                    r.view.sync.state = ContainerState::Running;
                    r.view.sync.state_since_ms = now();
                    self.save(r)?;
                } else if (starting
                    && (receipt.is_some()
                        || now().saturating_sub(r.view.sync.state_since_ms) >= 5_000))
                    || (!starting && receipt.is_none() && probe == Some(false) && live(r))
                {
                    if receipt.is_none() {
                        terminate(r, 0);
                    }
                    let reason = format!(
                        "declared listener {addr} is not owned by the service (port occupied, unavailable or wrong bind address)"
                    );
                    self.finish(
                        r,
                        ContainerState::Failed,
                        SERVICE_BIND_FAILURE,
                        Some(reason),
                        Default::default(),
                        Default::default(),
                    )?;
                    return Ok(());
                }
            }
            let ended_at = receipt.map_or_else(now, |(_, at)| at);
            let timeout = r.req.control.timeout_secs.is_some_and(|limit| {
                ended_at.saturating_sub(r.view.sync.state_since_ms).max(0) as u64
                    >= limit.saturating_mul(1000)
            });
            if timeout && receipt.is_none() {
                terminate(r, 0);
            }
            let code = receipt.map(|(code, _)| code);
            capture(
                &dir,
                &mut read,
                &mut events,
                driver.as_deref(),
                code.is_some(),
            )?;
            let mut err = fs::File::open(dir.join("stderr"))?;
            let end = err.metadata()?.len();
            if end > r.stderr_offset || r.captured != read {
                use std::io::{Seek, SeekFrom};
                err.seek(SeekFrom::Start(r.stderr_offset))?;
                let mut raw = fs::OpenOptions::new()
                    .append(true)
                    .open(dir.join("raw.log"))?;
                r.stderr_offset +=
                    std::io::copy(&mut err.take(end.saturating_sub(r.stderr_offset)), &mut raw)?;
                r.captured = read;
                r.raw_end = raw.metadata()?.len();
                r.events_end = fs::metadata(dir.join("events.jsonl"))?.len();
                self.save(r)?;
            }
            let Some(mut code) = code else {
                continue;
            };
            let mut usage = Usage {
                provider_calls: Some(0),
                tokens: Some(0),
                ..Default::default()
            };
            let mut reason = None;
            let mut summary = None;
            if driver.is_some() {
                let (obs, _) = fold_events(
                    &events,
                    false,
                    false,
                    None,
                    None,
                    r.view.sync.session_id.clone(),
                );
                usage = obs.usage;
                r.view.sync.session_id = obs.session_ref;
                reason = obs.error;
                if matches!(
                    r.view.lifecycle,
                    LifecycleMode::LongRunning {
                        auto_restart: false,
                        ..
                    }
                ) && r
                    .view
                    .sync
                    .session_id
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty())
                {
                    reason = Some("LLM did not return a resumable session".into());
                }
                summary = obs.summary;
                if reason.is_some() {
                    code = 1;
                }
            }
            let mut outputs = BTreeMap::new();
            if code == 0 {
                for io in &im.outputs {
                    let mut io = io.clone();
                    if matches!(r.view.lifecycle, LifecycleMode::LongRunning { .. })
                        && r.waiting_seq == Some(r.view.sync.input_seq)
                    {
                        io.required = false;
                    }
                    match read_io(&io, Path::new(&r.req.workspace.workdir), &dir) {
                        Ok(Some(bytes)) => {
                            let mime = match io.format.as_str() {
                                "json" => "application/json",
                                "csv" => "text/csv",
                                "markdown" => "text/markdown",
                                _ => "application/octet-stream",
                            };
                            outputs.insert(io.key.clone(), self.store.artifacts.put(&bytes, mime)?);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            code = 1;
                            reason = Some(e.to_string());
                            break;
                        }
                    }
                }
            }
            let state = if timeout {
                code = 124;
                reason = Some("turn timed out".into());
                ContainerState::Timeout
            } else if code != 0 {
                ContainerState::Failed
            } else if r.view.lifecycle == LifecycleMode::OneShot {
                ContainerState::Exited
            } else {
                ContainerState::Idle
            };
            schedule_restart(r);
            self.finish(r, state, code, reason, usage, (outputs, summary))?;
            if r.restart_at.is_none() {
                return Ok(());
            }
        }
    }

    fn finish(
        &self,
        r: &mut Record,
        state: ContainerState,
        code: i32,
        reason: Option<String>,
        usage: Usage,
        result: (
            BTreeMap<String, crate::core::protocol::model::ArtifactRef>,
            Option<String>,
        ),
    ) -> Result<ContainerExit> {
        let dir = self.store.container(&r.view.container_id)?;
        let summary = result
            .1
            .or_else(|| reason.clone())
            .unwrap_or_else(|| format!("exit {code}"));
        // Treat explicit control envelopes separately from ordinary script stdout.
        // Rejected envelopes must never become a successful Report by fallback.
        let mut code = code;
        let mut state = state;
        let mut reason = reason;
        let mut control = None;
        if code == 0 {
            let stdout = dir.join("stdout");
            let wire = if stdout.metadata()?.len() <= 65536 {
                fs::read_to_string(stdout).ok()
            } else {
                // Stream past arbitrarily large values. The discriminator may follow the payload.
                #[derive(Deserialize)]
                struct Header {
                    kind: BriefKind,
                }
                if let Ok(header) = serde_json::from_reader::<_, Header>(std::io::BufReader::new(
                    fs::File::open(stdout)?,
                )) {
                    code = 1;
                    state = ContainerState::Failed;
                    reason = Some(format!("oversized {:?} control envelope", header.kind));
                }
                None
            };
            for raw in wire
                .as_deref()
                .into_iter()
                .chain(std::iter::once(summary.as_str()))
            {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
                    continue;
                };
                if code != 0
                    || !value.get("kind").and_then(|v| v.as_str()).is_some_and(|k| {
                        matches!(
                            k.to_ascii_lowercase().as_str(),
                            "report" | "verdict" | "escalate" | "dispatch"
                        )
                    })
                {
                    continue;
                }
                if let Ok(b) = serde_json::from_value::<ControlBrief>(value)
                    && b.validate().is_ok()
                {
                    control = Some(b);
                } else {
                    code = 1;
                    state = ContainerState::Failed;
                    reason = Some("invalid control envelope".into());
                }
                break;
            }
        }
        let summary: String = if code == 0 {
            summary.chars().take(200).collect()
        } else {
            reason
                .as_deref()
                .unwrap_or(&summary)
                .chars()
                .take(200)
                .collect()
        };
        let event = if code == 0 {
            AgentEvent::TurnCompleted {
                summary: Some(summary.clone()),
            }
        } else {
            AgentEvent::TurnFailed {
                message: summary.clone(),
            }
        };
        log(&dir, &event)?;
        r.events_end = fs::metadata(dir.join("events.jsonl"))?.len();
        let events = self
            .store
            .artifacts
            .put(&fs::read(dir.join("events.jsonl"))?, "application/x-ndjson")?;
        let receipt = ContainerExit {
            code,
            state,
            reason: reason.map(|s| s.chars().take(200).collect()),
            metrics: RunMetrics {
                elapsed_ms: now().saturating_sub(r.view.sync.state_since_ms).max(0) as u64,
                usage,
                events_ref: Some(events),
            },
            output: ActivationOutput {
                brief: control.unwrap_or(ControlBrief {
                    kind: BriefKind::Report,
                    status: if code == 0 {
                        BriefStatus::Ok
                    } else {
                        BriefStatus::Failed
                    },
                    summary,
                    action_hint: None,
                    checkpoints: vec![],
                    refs: vec![],
                }),
                artifacts: result.0,
            },
        };
        receipt.output.brief.validate()?;
        r.view.sync.last_exit = Some(receipt.clone());
        r.view.sync.state = state;
        r.view.sync.state_since_ms = now();
        r.view.pid = None;
        r.view.pgid = None;
        r.start_ticks = None;
        self.save(r)?;
        Ok(receipt)
    }
}

fn schedule_restart(r: &mut Record) {
    if let LifecycleMode::LongRunning {
        auto_restart: true,
        restart_backoff_secs,
    } = r.view.lifecycle
    {
        r.restart_at = Some(
            now().saturating_add(
                restart_backoff_secs
                    .saturating_mul(1000)
                    .min(i64::MAX as u64) as i64,
            ),
        );
    }
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_attr(s: &str) -> String {
    xml(s)
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
        .replace('\n', "&#10;")
        .replace('\t', "&#9;")
        .replace('\r', "&#13;")
}

fn vendor(backend: &str) -> Result<Box<dyn VendorDriver>> {
    if backend == "pi" {
        return Ok(Box::new(PiDriver {
            executable: "pi".into(),
            model: None,
        }));
    }
    let (vendor, bin) = match backend {
        "qoder" | "qodercli" => (CliVendor::Qoder, "qodercli"),
        "codex" => (CliVendor::Codex, "codex"),
        "claude" => (CliVendor::Claude, "claude"),
        _ => return Err(Error::invalid("unknown LLM driver")),
    };
    Ok(Box::new(CliDriver {
        vendor,
        executable: bin.into(),
        model: None,
    }))
}

fn log(dir: &Path, event: &AgentEvent) -> Result<()> {
    let mut line = encode(event)?;
    line.push(b'\n');
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("events.jsonl"))?
        .write_all(&line)?;
    Ok(())
}

fn capture(
    dir: &Path,
    offset: &mut u64,
    events: &mut Vec<AgentEvent>,
    driver: Option<&dyn VendorDriver>,
    ended: bool,
) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut file = fs::File::open(dir.join("stdout"))?;
    file.seek(SeekFrom::Start(*offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if !ended {
        bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
    }
    if bytes.is_empty() {
        return Ok(());
    }
    *offset += bytes.len() as u64;
    fs::OpenOptions::new()
        .append(true)
        .open(dir.join("raw.log"))?
        .write_all(&bytes)?;
    for line in String::from_utf8_lossy(&bytes).lines() {
        if let Some(d) = driver {
            for event in d.parse_event_lines(line) {
                log(dir, &event)?;
                events.push(event);
            }
        } else {
            log(dir, &AgentEvent::AssistantText { text: line.into() })?;
        }
    }
    Ok(())
}

fn read_io(io: &IoEntry, work: &Path, dir: &Path) -> Result<Option<Vec<u8>>> {
    let file = if io.path == "$stdout" {
        dir.join("stdout")
    } else {
        safe_path(work, &io.path, false)?
    };
    if !io.required && !file.exists() {
        return Ok(None);
    }
    if !file.is_file() {
        return Err(Error::invalid(format!("missing IO {}", io.key)));
    }
    let bytes = fs::read(file)?;
    let valid = match io.format.as_str() {
        "json" => serde_json::from_slice::<serde_json::Value>(&bytes).is_ok(),
        "csv" => std::str::from_utf8(&bytes).is_ok_and(|text| {
            let mut lines = text.lines();
            lines.next().is_some_and(|h| {
                !h.trim().is_empty() && lines.all(|l| l.split(',').count() == h.split(',').count())
            })
        }),
        "markdown" => std::str::from_utf8(&bytes).is_ok(),
        "binary" => true,
        _ => false,
    };
    if !valid {
        return Err(Error::invalid(format!(
            "invalid {} output {}",
            io.format, io.key
        )));
    }
    Ok(Some(bytes))
}
