//! Persistent local daemon manager (`~/.agentgenome`):
//! Connects to an already-running local service first; if absent or unreachable,
//! automatically spawns `agentgenome serve` detached in the background and waits until healthy.

use crate::core::client::CoreClient;
use crate::core::protocol::{Error, Result};
use serde::{Deserialize, Serialize};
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
    let body = serde_json::to_string_pretty(rec)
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

    if let Some(rec) = read_record(&home)
        && let Ok(client) = CoreClient::new(&rec.endpoint, &rec.token, Duration::from_secs(15))
        && matches!(client.health().await, Ok(true))
    {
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
    let port = pick_bind_port(DEFAULT_PORT)?;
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

pub async fn stop_daemon(explicit_data_dir: Option<&Path>) -> Result<bool> {
    let home = resolve_home(explicit_data_dir)?;
    let Some(rec) = read_record(&home) else {
        return Ok(false);
    };
    #[cfg(unix)]
    if rec.pid > 1 {
        unsafe {
            let _ = libc::kill(rec.pid as i32, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    if let Ok(client) = CoreClient::new(&rec.endpoint, &rec.token, Duration::from_secs(2)) {
        while Instant::now() < deadline {
            if !matches!(client.health().await, Ok(true)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }
    let _ = fs::remove_file(record_path(&home));
    Ok(true)
}
