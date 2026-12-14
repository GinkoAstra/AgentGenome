//! Match the declared local TCP listener to a socket held by the supervised
//! process or a child in its process group. A successful connect alone would
//! also accept an unrelated process occupying the declared port.
use std::collections::HashSet;
use std::fs;
use std::net::{IpAddr, SocketAddr};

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
