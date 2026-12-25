//! Match the declared local TCP listener to a socket held by the supervised
//! process or a child in its process group. A successful connect alone would
//! also accept an unrelated process occupying the declared port.
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::{collections::HashSet, fs, net::IpAddr};

#[cfg(target_os = "linux")]
fn address_key(addr: SocketAddr) -> String {
    // Linux prints each address word in native byte order, including IPv6.
    let ip = match addr.ip() {
        IpAddr::V4(ip) => format!("{:08X}", u32::from_ne_bytes(ip.octets())),
        IpAddr::V6(ip) => ip
            .octets()
            .chunks_exact(4)
            .map(|w| format!("{:08X}", u32::from_ne_bytes([w[0], w[1], w[2], w[3]])))
            .collect(),
    };
    format!("{ip}:{:04X}", addr.port())
}

#[cfg(target_os = "linux")]
fn owns_socket(pid: u32, inode: &str) -> bool {
    let expected = format!("socket:[{inode}]");
    let mut queue = vec![pid];
    let mut seen = HashSet::new();
    while let Some(current) = queue.pop() {
        if !seen.insert(current) {
            continue;
        }
        let root = format!("/proc/{current}");
        if current != pid {
            let Ok(stat) = fs::read_to_string(format!("{root}/stat")) else {
                continue;
            };
            if stat
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.split_whitespace().nth(2))
                .and_then(|s| s.parse::<u32>().ok())
                != Some(pid)
            {
                continue;
            }
        }
        if let Ok(fds) = fs::read_dir(format!("{root}/fd"))
            && fds.flatten().any(|fd| {
                fs::read_link(fd.path()).is_ok_and(|p| p.as_os_str() == expected.as_str())
            })
        {
            return true;
        }
        if let Ok(tasks) = fs::read_dir(format!("{root}/task")) {
            for task in tasks.flatten() {
                if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                    queue.extend(
                        children
                            .split_whitespace()
                            .filter_map(|s| s.parse::<u32>().ok()),
                    );
                }
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
pub(super) fn owns_listener(pid: u32, addr: SocketAddr) -> bool {
    let table = if addr.is_ipv4() { "tcp" } else { "tcp6" };
    let Ok(data) = fs::read_to_string(format!("/proc/{pid}/net/{table}")) else {
        return false;
    };
    let key = address_key(addr);
    let mut matched = false;
    for line in data.lines().skip(1) {
        let mut cols = line.split_whitespace();
        if cols.nth(1) != Some(key.as_str()) || cols.nth(1) != Some("0A") {
            continue;
        }
        // Reject shared listeners when another process may receive the traffic.
        if !cols.nth(5).is_some_and(|inode| owns_socket(pid, inode)) {
            return false;
        }
        matched = true;
    }
    matched
}

#[cfg(any(target_os = "macos", test))]
fn parse_darwin_lsof_listeners(output: &str, addr: SocketAddr) -> Vec<u32> {
    let exact = format!("n{addr}");
    let wildcard = format!("n*:{}", addr.port());
    let mut listeners = Vec::new();
    let mut pid = None;
    for line in output.lines() {
        // -Fpn 的一个 p 字段可对应多条 n 记录，直到下一个进程。
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse().ok();
        } else if line == exact || line == wildcard {
            let Some(owner) = pid else {
                return Vec::new();
            };
            listeners.push(owner);
        }
    }
    listeners
}

#[cfg(any(target_os = "macos", test))]
fn darwin_listeners_owned(pid: u32, listeners: &[u32]) -> bool {
    !listeners.is_empty()
        && listeners.iter().all(|&lp| {
            // SAFETY: getpgid 只接收整数 PID，查询失败返回 -1，不匹配存活的进程组。
            lp == pid || unsafe { libc::getpgid(lp as libc::pid_t) } == pid as libc::pid_t
        })
}

#[cfg(target_os = "macos")]
pub(super) fn owns_listener(pid: u32, addr: SocketAddr) -> bool {
    let Ok(output) = std::process::Command::new("/usr/sbin/lsof")
        .args([
            "-nP",
            "-l",
            "-b",
            "-w",
            "-a",
            &format!("-iTCP:{}", addr.port()),
            "-sTCP:LISTEN",
            "-Fpn",
        ])
        .output()
    else {
        return false;
    };
    // macOS lsof 遇到无权限挂载点等非致命告警时也会返回退出码 1，但仍会输出匹配监听项；
    // 无匹配时 stdout 为空，darwin_listeners_owned 仍按空集合 fail-closed 返回 false。
    matches!(output.status.code(), Some(0 | 1))
        && std::str::from_utf8(&output.stdout)
            .is_ok_and(|text| darwin_listeners_owned(pid, &parse_darwin_lsof_listeners(text, addr)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn owns_listener(_pid: u32, _addr: SocketAddr) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    #[test]
    fn darwin_lsof_ipv4() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 44775));
        let output = "p2230958\nn127.0.0.2:44775\np2230959\nn127.0.0.1:44775\n";
        assert_eq!(parse_darwin_lsof_listeners(output, addr), [2230959]);
    }

    #[test]
    fn darwin_lsof_ipv6() {
        let addr = SocketAddr::from((Ipv6Addr::LOCALHOST, 35531));
        let output = "p2230958\nn127.0.0.1:35531\np2230959\nn[::1]:35531\n";
        assert_eq!(parse_darwin_lsof_listeners(output, addr), [2230959]);
    }

    #[test]
    fn darwin_lsof_wildcard() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 38689));
        let output = "p2236987\nn127.0.0.2:38689\nn*:38689\n";
        assert_eq!(parse_darwin_lsof_listeners(output, addr), [2236987]);
    }

    #[test]
    fn darwin_lsof_shared_listener() -> std::io::Result<()> {
        // 两个子进程持有管道等待读取，测试进程自身留在组外。
        let mut leader = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let pid = leader.id();
        let mut member = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .process_group(pid as i32)
            .spawn()?;
        let addr = SocketAddr::from(([127, 0, 0, 1], 38689));
        let output = format!(
            "p{pid}\nn127.0.0.1:38689\nn127.0.0.2:38689\np{}\nn127.0.0.1:38689\n",
            member.id()
        );
        let listeners = parse_darwin_lsof_listeners(&output, addr);
        let owned = darwin_listeners_owned(pid, &listeners);
        let shared = format!("{output}p{}\nn*:38689\n", std::process::id());
        let mixed = darwin_listeners_owned(pid, &parse_darwin_lsof_listeners(&shared, addr));
        member.wait()?;
        leader.wait()?;
        assert_eq!(listeners, [pid, member.id()]);
        assert!(owned);
        assert!(!mixed);
        Ok(())
    }

    #[test]
    fn darwin_lsof_unrelated_ports() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 4477));
        let listeners = parse_darwin_lsof_listeners("p2230959\nn127.0.0.1:44775\nn*:14477\n", addr);
        assert!(listeners.is_empty());
        assert!(!darwin_listeners_owned(2230959, &listeners));
    }
}
