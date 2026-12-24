//! Persistent local daemon manager (`~/.agentgenome`):
//! Connects to an already-running local service first; if absent or unreachable,
//! automatically spawns `agentgenome serve` detached in the background and waits until healthy.

use super::bootstrap::agentd_client;
#[cfg(target_os = "macos")]
use crate::adapter::agentd::start_ticks;
use crate::core::client::CoreClient;
use crate::core::protocol::{Error, Result};
use crate::core::protocol::{cri::AgentdRuntime, ports::VolumeBinding};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 18731;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonRecord {
    pub endpoint: String,
    pub token: String,
    pub pid: u32,
    pub data_dir: String,
}

// Keep the public DaemonRecord struct literal compatible with existing callers.
#[derive(Serialize, Deserialize)]
struct StoredDaemon {
    #[serde(flatten)]
    record: DaemonRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_ticks: Option<u64>,
}

pub struct ReadyDaemon {
    pub record: DaemonRecord,
    pub client: CoreClient,
    pub auto_started: bool,
}

pub fn resolve_home(explicit_data_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit_data_dir {
        return Ok(p.to_path_buf());
    }
    if let Some(env_home) = std::env::var_os("AGENTGENOME_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(env_home));
    }
    let user_home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| Error::internal("cannot resolve user HOME directory"))?;
    Ok(user_home.join(".agentgenome"))
}

fn record_path(home: &Path) -> PathBuf {
    home.join("daemon.json")
}

pub fn read_record(home: &Path) -> Option<DaemonRecord> {
    let raw = fs::read_to_string(record_path(home)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_record_secure(home: &Path, rec: &DaemonRecord) -> Result<()> {
    fs::create_dir_all(home)?;
    let path = record_path(home);
    let body = serde_json::to_string_pretty(&StoredDaemon {
        record: rec.clone(),
        start_ticks: start_ticks(rec.pid),
    })
    .map_err(|e| Error::internal(format!("serialize daemon record: {e}")))?;
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    let mut f = opts.open(&path)?;
    f.write_all(body.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

fn pick_bind_port(preferred: u16) -> Result<u16> {
    if TcpListener::bind(("127.0.0.1", preferred)).is_ok() {
        return Ok(preferred);
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

/// Connect to an existing healthy daemon in `home`, or spawn one in the background if needed.
pub async fn ensure_daemon(explicit_data_dir: Option<&Path>) -> Result<ReadyDaemon> {
    let home = resolve_home(explicit_data_dir)?;
    fs::create_dir_all(&home)?;

    let home = fs::canonicalize(home)?;
    let lock = fs::File::create(home.join("launcher.lock"))?;
    lock.lock()?;
    if let Some(rec) = read_record(&home)
        && let Ok(client) = CoreClient::new(&rec.endpoint, &rec.token, Duration::from_secs(15))
        && matches!(client.health().await, Ok(true))
    {
        // Records pointing at a different directory belong to an externally supplied server.
        if Path::new(&rec.data_dir) == home.join("data") {
            ensure_agentd(&home).await?;
        }
        return Ok(ReadyDaemon {
            record: rec,
            client,
            auto_started: false,
        });
    }

    let token = read_record(&home)
        .map(|r| r.token)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let port = if explicit_data_dir.is_some() || std::env::var_os("AGENTGENOME_HOME").is_some() {
        TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port()
    } else {
        pick_bind_port(DEFAULT_PORT)?
    };
    let bind_addr = format!("127.0.0.1:{port}");
    let endpoint = format!("http://{bind_addr}");
    let state_dir = home.join("data");
    fs::create_dir_all(&state_dir)?;

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("daemon.log"))?;
    let err_file = log_file.try_clone()?;

    let exe = std::env::current_exe()
        .map_err(|e| Error::internal(format!("resolve current executable failed: {e}")))?;

    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .arg("--data-dir")
        .arg(&state_dir)
        .arg("--managed")
        .arg("--bind")
        .arg(&bind_addr)
        .arg("--token")
        .arg(&token)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach into its own session so closing the host CLI window never terminates the service.
        // SAFETY: after fork this capture-free hook only calls POSIX
        // async-signal-safe setsid. It takes no locks and allocates nothing.
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::setsid();
                Ok(())
            });
        }
    }

    let child = cmd
        .spawn()
        .map_err(|e| Error::internal(format!("spawn background daemon failed: {e}")))?;
    let pid = child.id();

    let client = CoreClient::new(&endpoint, &token, Duration::from_secs(15))?;
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut ready = false;
    while Instant::now() < deadline {
        if matches!(client.health().await, Ok(true)) {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    if !ready {
        return Err(Error::internal(format!(
            "background daemon (pid={pid}) did not become healthy on {endpoint}; check {}/daemon.log",
            home.display()
        )));
    }

    let rec = DaemonRecord {
        endpoint,
        token,
        pid,
        data_dir: state_dir.display().to_string(),
    };
    write_record_secure(&home, &rec)?;
    Ok(ReadyDaemon {
        record: rec,
        client,
        auto_started: true,
    })
}

// Linux stat field 22. The parenthesized command can contain spaces and ')'.
#[cfg(target_os = "linux")]
fn start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn start_ticks(_pid: u32) -> Option<u64> {
    None
}

// Darwin's KERN_PROCARGS2 buffer starts with argc, the executable path,
// padding, argv and finally environment data. Only return the argv slice.
// See Apple adv_cmds/ps/print.c. Never tokenize ps display text on spaces.
#[cfg(any(target_os = "macos", test))]
fn darwin_command(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let argc = i32::from_ne_bytes(data.get(..4)?.try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let body = &data[4..];
    let path_end = body.iter().position(|b| *b == 0)?;
    let rest = &body[path_end..];
    let args = &rest[rest.iter().position(|b| *b != 0)?..];
    let end = args
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == 0)
        .nth((argc - 1) as usize)?
        .0;
    Some((&body[..path_end], &args[..=end]))
}

#[cfg(target_os = "macos")]
fn process_command(pid: i32) -> Option<(PathBuf, Vec<u8>)> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: _SC_ARG_MAX is a read-only sysconf query with no pointers.
    let mut len = usize::try_from(unsafe { libc::sysconf(libc::_SC_ARG_MAX) }).ok()?;
    if !(4..=16 * 1024 * 1024).contains(&len) {
        return None;
    }
    let mut data = vec![0u8; len];
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: mib has exactly three c_int entries, data is writable for len
    // bytes and len is a live size_t. Null newp and zero newlen request a read.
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
    if rc != 0 {
        return None;
    }
    let (exe, args) = darwin_command(data.get(..len)?)?;
    Some((
        PathBuf::from(std::ffi::OsStr::from_bytes(exe)),
        args.to_vec(),
    ))
}

#[cfg(not(target_os = "macos"))]
fn process_command(pid: i32) -> Option<(PathBuf, Vec<u8>)> {
    Some((
        fs::read_link(format!("/proc/{pid}/exe")).ok()?,
        fs::read(format!("/proc/{pid}/cmdline")).ok()?,
    ))
}

fn owns_command(pid: i32, root: &Path, runtime: bool) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some((exe, cmd)) = process_command(pid) else {
        return false;
    };
    let args: Vec<_> = cmd
        .strip_suffix(&[0])
        .unwrap_or(&cmd)
        .split(|c| *c == 0)
        .collect();
    let Some((_, args)) = args.split_first() else {
        return false;
    };
    // A package upgrade can unlink the image while the previous service
    // is still running. Linux appends this literal suffix to the exe link.
    let bytes = exe.as_os_str().as_bytes();
    let image = Path::new(std::ffi::OsStr::from_bytes(
        bytes.strip_suffix(b" (deleted)").unwrap_or(bytes),
    ));
    if image.file_name().is_none_or(|n| n != "agentgenome")
        && std::env::current_exe().as_deref().ok() != Some(image)
    {
        return false;
    }
    let expected = root.as_os_str().as_bytes();
    if runtime {
        return args == [b"agentd".as_slice(), b"serve", b"--data-dir", expected];
    }
    let Some((cmd, flags)) = args.split_first() else {
        return false;
    };
    if *cmd != b"serve" {
        return false;
    }
    let mut dirs = flags.windows(2).filter(|p| p[0] == b"--data-dir");
    let Some(pair) = dirs.next() else {
        return false;
    };
    if dirs.next().is_some() {
        return false;
    }
    let path = Path::new(std::ffi::OsStr::from_bytes(pair[1]));
    if path.is_absolute() {
        return path == root;
    }
    #[cfg(target_os = "linux")]
    {
        PathBuf::from(format!("/proc/{pid}/cwd"))
            .join(path)
            .canonicalize()
            .is_ok_and(|d| d == root)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn signal_owned(pid: i32, root: &Path, runtime: bool, ticks: Option<u64>) -> Result<bool> {
    if pid <= 1 {
        return Err(Error::invalid("invalid daemon PID"));
    }
    let verify = || {
        if !owns_command(pid, root, runtime)
            || ticks.is_some_and(|t| start_ticks(pid as u32) != Some(t))
        {
            Err(Error::invalid(
                "daemon identity mismatch, refusing to signal",
            ))
        } else {
            Ok(())
        }
    };
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // SAFETY: pid is a positive process ID, flags are zero and this
        // syscall has no pointer arguments. Check for failure before ownership.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        let err = if raw >= 0 {
            // SAFETY: pidfd_open returns a fresh, uniquely owned int descriptor
            // on success. This is its only owner, including on early returns.
            let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
            verify()?;
            // SAFETY: fd stays open and pins the process verified above. With
            // flags zero and a null siginfo pointer the kernel supplies siginfo.
            let sent = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    libc::SIGTERM,
                    std::ptr::null::<libc::siginfo_t>(),
                    0u32,
                )
            };
            if sent == 0 {
                return Ok(true);
            }
            // Capture errno before closing the descriptor.
            std::io::Error::last_os_error()
        } else {
            std::io::Error::last_os_error()
        };
        match err.raw_os_error() {
            Some(libc::ESRCH) => return Ok(false),
            Some(libc::ENOSYS) => {}
            _ => return Err(err.into()),
        }
    }
    // Older kernels cannot pin PIDs. Recheck immediately before signalling,
    // and refuse to proceed if the process identity is unavailable.
    verify()?;
    // SAFETY: pid > 1 selects a single verified process. SIGTERM is valid
    // and kill takes no pointers. Legacy kernels retain a PID reuse window.
    if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(err.into())
    }
}

pub async fn stop_daemon(explicit_data_dir: Option<&Path>) -> Result<bool> {
    let home = resolve_home(explicit_data_dir)?;
    if !record_path(&home).exists() {
        return Ok(false);
    }
    let home = home.canonicalize()?;
    // Serialize with ensure_daemon through record removal. Never delete a
    // replacement's registration while waiting for the old server to exit.
    let lock = fs::File::create(home.join("launcher.lock"))?;
    lock.try_lock()
        .map_err(|_| Error::internal("daemon launcher busy"))?;
    let raw = fs::read(record_path(&home))?;
    let stored: StoredDaemon =
        serde_json::from_slice(&raw).map_err(|_| Error::invalid("invalid daemon record"))?;
    let rec = stored.record;
    let pid = i32::try_from(rec.pid).map_err(|_| Error::invalid("daemon PID out of range"))?;
    let root = Path::new(&rec.data_dir);
    if root != home && root != home.join("data") {
        return Err(Error::invalid(
            "daemon belongs to a different data directory",
        ));
    }
    let sent = signal_owned(pid, root, false, stored.start_ticks)?;
    if sent {
        let deadline = Instant::now() + Duration::from_secs(3);
        if let Ok(client) = CoreClient::new(&rec.endpoint, &rec.token, Duration::from_secs(2)) {
            while Instant::now() < deadline {
                if !matches!(client.health().await, Ok(true)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        }
    }
    stop_idle_runtime(&home);
    fs::remove_file(record_path(&home))?;
    Ok(sent)
}

// Separate process group and socket. Control-plane shutdown must never take a live Pod down.
pub(super) async fn ensure_agentd(root: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    fs::create_dir_all(root)?;
    let root = fs::canonicalize(root)?;
    let lock = fs::File::create(root.join("runtime.lock"))?;
    lock.lock()?;
    let client = agentd_client(&root, "observer");
    if client.ps(&Default::default()).is_ok() {
        return Ok(());
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("agentd.log"))?;
    let mut child = Command::new(std::env::current_exe()?)
        .args(["agentd", "serve", "--data-dir"])
        .arg(&root)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            break;
        }
        if client.ps(&Default::default()).is_ok() {
            fs::write(root.join("agentd.pid"), child.id().to_string())?;
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    Err(Error::internal(format!(
        "agentd startup failed in {}",
        root.display()
    )))
}

fn stop_idle_runtime(root: &Path) {
    let Ok(raw) = fs::read_to_string(root.join("agentd.pid")) else {
        return;
    };
    let Ok(pid) = raw.parse::<i32>() else { return };
    if pid <= 1
        || !agentd_client(root, "observer")
            .ps(&Default::default())
            .is_ok_and(|ps| ps.is_empty())
    {
        return;
    }
    if signal_owned(pid, root, true, None).is_ok() {
        let _ = fs::remove_file(root.join("agentd.pid"));
    }
}

pub(super) fn bindings(home: &Path) -> Result<BTreeMap<String, VolumeBinding>> {
    match fs::read(home.join("volumes.json")) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| Error::invalid(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}
pub(super) fn bind_volume(home: &Path, name: &str, path: &Path, mode: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || !matches!(mode, "ro" | "rw")
        || !path.is_dir()
        || path.is_symlink()
    {
        return Err(Error::invalid("expected volume NAME DIR [--mode ro|rw]"));
    }
    let host_dir = path.canonicalize()?;
    fs::create_dir_all(home.join("data"))?;
    let home = home.canonicalize()?;
    if home.starts_with(&host_dir)
        || ["data", "agentd", "artifacts", "pods"]
            .iter()
            .any(|p| host_dir.starts_with(home.join(p)))
    {
        return Err(Error::invalid("volume overlaps daemon state"));
    }
    let lock = fs::File::create(home.join("volumes.lock"))?;
    lock.lock()?;
    let mut entries = bindings(&home)?;
    if let Some(old) = entries.get(name)
        && (old.host_dir != host_dir || old.mode != mode)
    {
        return Err(Error::invalid(
            "volume already bound to a different path or mode",
        ));
    }
    entries.insert(
        name.to_string(),
        VolumeBinding {
            host_dir,
            mode: mode.to_string(),
        },
    );
    let mut tmp = tempfile::NamedTempFile::new_in(&home)?;
    serde_json::to_writer_pretty(&mut tmp, &entries).map_err(|e| Error::internal(e.to_string()))?;
    tmp.as_file().sync_all()?;
    tmp.persist(home.join("volumes.json"))
        .map_err(|e| Error::from(e.error))?;
    Ok(())
}

// Initialize the registry before the controller can see a spec, including a fresh
// installation with zero bindings. Missing names must fail admission, not retry IO.
pub(super) fn prepare_volumes(home: &Path, state: &Path) -> Result<()> {
    let lock = fs::File::create(home.join("volumes.lock"))?;
    lock.lock()?;
    let file = home.join("volumes.json");
    if !file.exists() {
        let tmp = tempfile::NamedTempFile::new_in(home)?;
        fs::write(tmp.path(), b"{}")?;
        tmp.persist_noclobber(file)
            .map_err(|e| Error::from(e.error))?;
    }
    if home != state {
        let link = state.join("volumes.json");
        match fs::read_link(&link) {
            Ok(target) if target == Path::new("../volumes.json") => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::os::unix::fs::symlink("../volumes.json", &link)?
            }
            _ => return Err(Error::invalid("conflicting volume registry")),
        }
    }
    Ok(())
}

#[test]
fn task005_darwin_argv_preserves_spaces_and_excludes_environment() {
    let mut data = 4_i32.to_ne_bytes().to_vec();
    data.extend_from_slice(
        b"/bin/agentgenome\0\0ag\0serve\0--data-dir\0/tmp/ag backup\0SECRET=ignored\0",
    );
    assert_eq!(
        darwin_command(&data),
        Some((
            b"/bin/agentgenome".as_slice(),
            b"ag\0serve\0--data-dir\0/tmp/ag backup\0".as_slice()
        ))
    );
    assert!(darwin_command(&data[..16]).is_none());
}
