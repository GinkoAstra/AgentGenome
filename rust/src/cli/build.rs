//! 离线构建。使用独立短生命周期 agentd，不接入本机控制面或模型。
use super::{bootstrap, daemon, flag_value, packages, positional_first};
use crate::{
    Error, Result,
    adapter::{agentd, runtime::Services},
    core::protocol::{
        compiler::CompiledPackage,
        cri::{AgentdRuntime, RuntimeServices, ScriptTask},
        entities::WorkerTemplate,
        graph::NodeDefinition,
        image::{AgentImage, EntrySpec, IoEntry},
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

pub(super) fn entry(worker: &WorkerTemplate, image: &AgentImage) -> bool {
    let entries = &worker.routing.entry_agents;
    if entries.is_empty() {
        // 同一批初始 Agent 共用创建时间，调度快照按 agent_id（含名称）升序。
        worker.agents.iter().map(|a| &a.name).min() == Some(&image.name)
    } else {
        entries.contains(&image.name)
    }
}

pub(super) fn run(args: &[String]) -> Result<()> {
    let root = Path::new(
        positional_first(args)
            .ok_or_else(|| Error::invalid("build <PKG_DIR> [-o|--out ARCHIVE.tar.gz]"))?,
    )
    .canonicalize()?;
    let home = daemon::resolve_home(flag_value(args, "--data-dir").map(Path::new))?;
    let files = inventory(&root)?;
    let pkg =
        packages::compile_with_profile(&root, None, None, &packages::RuntimeProfile::load(&home))?;
    // build 验收的是可直接 apply 的 Run，不能根据端口或标签推断工作负载类型。
    packages::policy(&root)?;
    {
        validate_usage(&root, &pkg).map_err(|e| Error::invalid(format!("G1: {e}")))?;
        let specs: BTreeSet<_> = files
            .keys()
            .filter(|p| p.starts_with("spec/"))
            .map(String::as_str)
            .collect();
        let bound: BTreeSet<_> = pkg
            .graph
            .nodes
            .iter()
            .filter_map(|n| n.contract.verifier.as_deref())
            .collect();
        if specs != bound
            || bound.iter().any(|p| !p.starts_with("spec/verify_"))
            || pkg
                .graph
                .nodes
                .iter()
                .any(|n| n.contract.verifier.is_none())
        {
            return Err(Error::invalid(
                "G1: bind a verifier to every node and remove unused spec files",
            ));
        }
        let sandbox = tempfile::tempdir()?;
        let rt = Runner::start(&sandbox.path().canonicalize()?)?;
        for node in &pkg.graph.nodes {
            smoke(&rt, &pkg, node, &root)?;
        }
    }
    if let Some(out) = flag_value(args, "--out").or_else(|| flag_value(args, "-o")) {
        let out = Path::new(out);
        let parent = out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // 先解析现存祖先及符号链接，拒绝路径时不留下空目录。
        let absolute = std::path::absolute(out)?;
        for ancestor in absolute.ancestors() {
            if ancestor.try_exists()? {
                if ancestor.canonicalize()?.starts_with(&root) {
                    return Err(Error::invalid("G4: --out must be outside the package"));
                }
                break;
            }
            if ancestor.file_name().is_none() {
                return Err(Error::invalid("G4: unresolved --out path"));
            }
        }
        fs::create_dir_all(parent)?;
        if parent.canonicalize()?.starts_with(&root) {
            return Err(Error::invalid("G4: --out must be outside the package"));
        }
        archive(&files, out)?;
    }
    println!("verified {} {}", pkg.name, pkg.version);
    Ok(())
}

fn inventory(root: &Path) -> Result<BTreeMap<String, (Vec<u8>, bool)>> {
    let mut queue = vec![root.to_owned()];
    let mut files = BTreeMap::new();
    let mut total = 0;
    while let Some(dir) = queue.pop() {
        for item in fs::read_dir(dir)? {
            let p = item?.path();
            let rel = p
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| Error::invalid("invalid package path"))?;
            if matches!(
                p.file_name().and_then(|v| v.to_str()),
                Some(".git" | "__pycache__" | ".DS_Store")
            ) || rel.ends_with(".pyc")
            {
                continue;
            }
            let stat = p.symlink_metadata()?;
            if stat.is_dir() {
                queue.push(p);
                continue;
            }
            if !stat.is_file() || stat.nlink() != 1 || rel.contains(['\\', '\n', '\r']) {
                return Err(Error::invalid(format!(
                    "G1: unsupported link or invalid entry {rel}"
                )));
            }
            total += stat.len();
            if files.len() >= 4096 || total > 64 * 1024 * 1024 {
                return Err(Error::invalid("G1: package exceeds 4096 files or 64 MiB"));
            }
            let bytes = fs::read(&p)?;
            if let Ok(s) = std::str::from_utf8(&bytes) {
                if [
                    "/home/",
                    "/Users/",
                    "/root/",
                    r"C:\Users\",
                    "Path.home(",
                    "expanduser(",
                ]
                .iter()
                .any(|x| s.contains(x))
                {
                    return Err(Error::invalid(format!(
                        "G1: non-portable host path in {rel}"
                    )));
                }
                if rel.starts_with("agents/") && rel.ends_with(".md") {
                    let body = s
                        .strip_prefix("---\n")
                        .and_then(|s| s.split_once("\n---\n"))
                        .map_or(s, |(_, body)| body);
                    if body.lines().filter(|l| !l.trim().is_empty()).count() > 45 {
                        return Err(Error::invalid(format!("G1: {rel} exceeds 45 lines")));
                    }
                }
            }
            files.insert(rel.to_owned(), (bytes, stat.mode() & 0o111 != 0));
        }
    }
    Ok(files)
}

fn validate_usage(root: &Path, pkg: &CompiledPackage) -> Result<()> {
    let text = fs::read_to_string(root.join("USAGE.md"))
        .map_err(|_| Error::invalid("missing or unreadable USAGE.md"))?;
    let mut parts = text.split("\n## ");
    let intro = parts.next().unwrap_or_default();
    if !intro.to_lowercase().contains(&pkg.name.to_lowercase())
        || text.to_lowercase().contains("```mermaid")
    {
        return Err(Error::invalid(
            "USAGE.md needs package introduction and terminal diagram",
        ));
    }
    let mut section = |name: &str| {
        parts
            .next()
            .and_then(|s| s.split_once('\n'))
            .filter(|(title, _)| title.trim() == name)
            .map(|(_, s)| s)
            .ok_or_else(|| Error::invalid(format!("USAGE.md missing {name}")))
    };
    let example = section("1. 直接使用")?;
    let inputs = section("2. 输入内容")?;
    let flow = section("3. 执行流程")?;
    let outputs = section("4. 最终产物")?;
    if parts.next().is_some()
        || !example.lines().any(|s| {
            s.trim()
                .strip_prefix('>')
                .is_some_and(|s| !s.trim().is_empty())
        })
        || !(inputs.contains('|') || inputs.contains("━━") || inputs.contains("──"))
        || !"┌─┐│└┘".chars().all(|c| flow.contains(c))
        || !flow.contains(['→', '↓', '▶', '▼', '►', '↑', '←', '▲', '◀'])
        || pkg.graph.nodes.iter().any(|n| n.start_gate.is_some())
            && !(flow.contains('◇') && flow.contains("审批前，你可以看到"))
    {
        return Err(Error::invalid(
            "invalid USAGE.md example, input table, flow or approval",
        ));
    }
    for (keys, body) in [
        (pkg.declared_inputs.clone(), inputs),
        (pkg.graph.output_bindings.keys().cloned().collect(), outputs),
    ] {
        for key in keys {
            if !body
                .split(|c: char| !c.is_ascii_alphanumeric() && !"_-".contains(c))
                .any(|w| w == key)
            {
                return Err(Error::invalid(format!("USAGE.md missing {key}")));
            }
        }
    }
    Ok(())
}

struct Runner {
    process: Child,
    home: PathBuf,
    client: agentd::AgentdClient,
}
impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
impl Runner {
    fn start(home: &Path) -> Result<Self> {
        let process = Command::new(std::env::current_exe()?)
            .args(["agentd", "serve", "--data-dir"])
            .arg(home)
            .env_clear()
            .env("HOME", home)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?;
        let mut rt = Self {
            process,
            home: home.to_owned(),
            client: bootstrap::agentd_client(home, "build"),
        };
        for _ in 0..200 {
            if home.join("agentd.sock").exists() {
                return Ok(rt);
            }
            if rt.process.try_wait()?.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Err(Error::invalid("build agentd failed to start"))
    }
    fn check(&self, work: &Path, path: &str, bytes: &[u8], case: &str) -> Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        let reason = Services.one_shot(
            Some(&self.client),
            ScriptTask {
                id: &id,
                parent: "build",
                workspace: work,
                path,
                source: Some(bytes.to_vec()),
                timeout: 15,
            },
        )?;
        let cid = format!("check-{id}");
        let exit = self
            .client
            .inspect(&cid)?
            .sync
            .last_exit
            .ok_or_else(|| Error::invalid("missing verifier exit"))?;
        let err = fs::read_to_string(self.home.join("agentd/containers").join(cid).join("stderr"))?;
        if (exit.code == 0) != (case == "pass")
            || (case == "pass" && reason.is_some())
            || !(0..=125).contains(&exit.code)
            || err.contains("Traceback (most recent call last)")
        {
            return Err(Error::invalid(format!(
                "{path} failed {case} test (exit {}): {}",
                exit.code,
                err.chars().take(450).collect::<String>()
            )));
        }
        Ok(())
    }
}

fn write(work: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let p = work.join(rel);
    fs::create_dir_all(
        p.parent()
            .ok_or_else(|| Error::invalid("invalid workspace path"))?,
    )?;
    fs::write(p, bytes)?;
    Ok(())
}

// 标准输出仅存在于容器日志中，测试工作区按声明键提供同一份字节。
fn sample_path(io: &IoEntry) -> Result<String> {
    if io.path != "$stdout" {
        return Ok(io.path.clone());
    }
    if io.key.is_empty() || io.key.contains(['/', '\\']) || matches!(io.key.as_str(), "." | "..") {
        return Err(Error::invalid("invalid stdout key"));
    }
    Ok(format!("out/{}", io.key))
}

fn valid(io: &IoEntry, bytes: &[u8]) -> bool {
    match io.format.as_str() {
        "binary" => true,
        "json" => serde_json::from_slice::<serde_json::Value>(bytes).is_ok(),
        "csv" => std::str::from_utf8(bytes).is_ok_and(|s| {
            let mut rows = s.lines();
            rows.next().is_some_and(|h| {
                !h.trim().is_empty() && rows.all(|r| r.split(',').count() == h.split(',').count())
            })
        }),
        _ => std::str::from_utf8(bytes).is_ok(),
    }
}

fn smoke(rt: &Runner, pkg: &CompiledPackage, node: &NodeDefinition, root: &Path) -> Result<()> {
    let name = &node.name;
    if name.is_empty() || name.contains('/') || matches!(name.as_str(), "." | "..") {
        return Err(Error::invalid("invalid sample node name"));
    }
    let tmp = tempfile::tempdir_in(&rt.home)?;
    let stage = tmp.path();
    let spec = node
        .contract
        .verifier
        .as_deref()
        .ok_or_else(|| Error::invalid("missing verifier"))?;
    let verifier = fs::read(root.join(spec))?;
    let samples = root.join("tests/smoke");
    let separate = ["pass", "fail"]
        .iter()
        .any(|c| samples.join(c).join(name).join("out").is_dir());
    let sample = |c: &str| {
        if separate {
            samples.join(c).join(name)
        } else {
            samples.join(c)
        }
    };
    let mut changed = false;
    let mut entries = Vec::new();
    for worker in &node.workers {
        for b in pkg
            .graph
            .images
            .iter()
            .filter(|b| b.node == *name && b.worker == worker.local_id)
        {
            let im = &b.image;
            if entry(worker, im) {
                entries.push((worker, im))
            }
            for (input, fields) in [(true, &im.inputs), (false, &im.outputs)] {
                for io in fields {
                    let rel = &sample_path(io)?;
                    if rel.contains('*') {
                        continue;
                    }
                    let a = sample("pass").join(rel);
                    let b = sample("fail").join(rel);
                    if !io.required && !a.exists() && !b.exists() {
                        continue;
                    }
                    if !a.is_file() || !b.is_file() {
                        return Err(Error::invalid(format!(
                            "G2: pass and fail samples both need {rel}"
                        )));
                    }
                    let pass = fs::read(a)?;
                    let fail = fs::read(b)?;
                    if input {
                        if pass != fail {
                            return Err(Error::invalid(format!(
                                "G2: pass and fail samples need identical inputs: {rel}"
                            )));
                        }
                        write(&stage.join("zero"), rel, &pass)?;
                        write(&stage.join("real"), rel, &pass)?;
                    } else {
                        if pass.is_empty() || fail.is_empty() {
                            return Err(Error::invalid(format!("G2: need nonempty output {rel}")));
                        }
                        changed |= pass != fail;
                        write(&stage.join("zero"), rel, &[])?;
                    }
                    for (case, data) in [("pass", pass), ("fail", fail)] {
                        if !valid(io, &data) {
                            return Err(Error::invalid(format!(
                                "G2: {case} sample has invalid {} in {rel}",
                                io.format.to_uppercase()
                            )));
                        }
                        write(&stage.join(case), rel, &data)?;
                    }
                }
            }
        }
    }
    if !changed {
        return Err(Error::invalid(format!(
            "G2: provide a different, well-formed nonempty output for {name}"
        )));
    }
    for case in ["pass", "fail", "empty", "zero"] {
        let work = stage.join(case);
        fs::create_dir_all(&work)?;
        rt.check(&work, spec, &verifier, case)
            .map_err(|e| Error::invalid(format!("G2 {name}: {e}")))?;
    }
    if entries.is_empty()
        || entries
            .iter()
            .any(|(_, im)| !matches!(im.entry, EntrySpec::Script { .. }))
    {
        return Ok(());
    }
    let work = stage.join("real");
    fs::create_dir_all(work.join("out"))?;
    let mount = |path: &str, reference: &crate::core::protocol::model::ArtifactRef| -> Result<()> {
        let (_, bytes) = pkg
            .blobs
            .iter()
            .find(|(a, _)| a.id == reference.id)
            .ok_or_else(|| Error::invalid(format!("G3: missing resource {path}")))?;
        let file = work.join(path);
        if file.exists() {
            if file.symlink_metadata()?.is_symlink() || fs::read(&file)? != *bytes {
                return Err(Error::invalid(format!("G3: conflicting mount {path}")));
            }
            return Ok(());
        }
        write(&work, path, bytes)?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o444))?;
        Ok(())
    };
    for (w, im) in &entries {
        for (p, art) in &w.mounts {
            mount(p, art)?;
        }
        for digest in &im.layers {
            let layer = &pkg.graph.layers[digest];
            for (path, art) in &layer.resources {
                mount(&format!(".genome/layers/{}/{path}", layer.name), art)?;
            }
        }
    }
    for (_, im) in entries {
        if let EntrySpec::Script { command } = &im.entry {
            let id = uuid::Uuid::new_v4().to_string();
            if let Some(reason) =
                agentd::one_shot(&rt.client, &id, "build", command.clone(), &work, 30)?
            {
                return Err(Error::invalid(format!("G3 {name} script failed: {reason}")));
            }
            for io in &im.outputs {
                let p = work.join(&io.path);
                if io.path == "$stdout" {
                    // 实际工作区没有 stdout 文件，按 pass 样本验真后保持裁判视图不变。
                    let stdout = rt
                        .home
                        .join("agentd/containers")
                        .join(format!("check-{id}"))
                        .join("stdout");
                    let bytes = fs::read(stdout)?;
                    if !valid(io, &bytes)
                        || bytes != fs::read(sample("pass").join(sample_path(io)?))?
                    {
                        return Err(Error::invalid("G3: stdout differs from pass sample"));
                    }
                    continue;
                }
                if !io.required && !p.exists() {
                    continue;
                }
                if !p.is_file()
                    || !p.canonicalize()?.starts_with(&work)
                    || !valid(io, &fs::read(&p)?)
                {
                    return Err(Error::invalid(format!(
                        "G3 invalid or missing output {}",
                        io.path
                    )));
                }
            }
        }
    }
    rt.check(&work, spec, &verifier, "pass")
        .map_err(|e| Error::invalid(format!("G3 {name}: {e}")))
}

// 固定 USTAR 头，gzip 采用无压缩 DEFLATE 块，避免宿主 tar 版本和时间戳影响产物。
fn archive(files: &BTreeMap<String, (Vec<u8>, bool)>, out: &Path) -> Result<()> {
    let mut tar = Vec::new();
    for (path, (data, exec)) in files {
        let mut h = [0u8; 512];
        let (prefix, name) = if path.len() <= 100 {
            ("", path.as_str())
        } else {
            let pos = path
                .match_indices('/')
                .map(|(i, _)| i)
                .find(|i| *i <= 155 && path.len() - i <= 101)
                .ok_or_else(|| Error::invalid(format!("G4: USTAR path too long: {path}")))?;
            (&path[..pos], &path[pos + 1..])
        };
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        h[100..108].copy_from_slice(if *exec { b"0000755\0" } else { b"0000644\0" });
        h[108..124].copy_from_slice(b"0000000\x000000000\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].fill(b' ');
        h[156] = b'0';
        h[257..265].copy_from_slice(b"ustar\x0000");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar.extend(h);
        tar.extend(data);
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(&[31, 139, 8, 0, 0, 0, 0, 0, 0, 255])?;
    let mut crc = !0u32;
    let mut chunks = tar.chunks(65535).peekable();
    while let Some(block) = chunks.next() {
        let len = block.len() as u16;
        f.write_all(&[u8::from(chunks.peek().is_none())])?;
        f.write_all(&len.to_le_bytes())?;
        f.write_all(&(!len).to_le_bytes())?;
        f.write_all(block)?;
        for b in block {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
            }
        }
    }
    f.write_all(&(!crc).to_le_bytes())?;
    f.write_all(&(tar.len() as u32).to_le_bytes())?;
    f.persist(out).map_err(|e| Error::from(e.error))?;
    Ok(())
}
