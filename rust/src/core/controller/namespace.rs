//! Pod Namespace & Git Worktree manager owned by `Controller (Kubelet)`.
//! Provides shared Pod workspace (`main`) + zero-copy Git worktrees per branch (`fork`/`diff`/`merge`).

use crate::core::protocol::entities::MergeConflict;
use crate::core::protocol::model::new_id;
use crate::core::protocol::ports::{
    MergeOutcome, NamespaceManager, VolumeBinding, WorkspaceMaterializer,
};
use crate::core::protocol::primitives::DiffView;
use crate::core::protocol::{Error, ErrorCode, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Default local Git-worktree implementation of `WorkspaceMaterializer`.
/// Confines all reads strictly inside `workspace_root` (rejecting `..`, absolute paths, and symlink escapes).
pub struct LocalWorktreeMaterializer;

impl WorkspaceMaterializer for LocalWorktreeMaterializer {
    fn read_output(&self, workspace_root: &Path, logical_path: &str) -> Result<(Vec<u8>, String)> {
        let trimmed = logical_path.trim();
        if trimmed.is_empty() {
            return Err(Error::invalid("logical output path cannot be empty"));
        }
        let rel = Path::new(trimmed);
        if rel.is_absolute() {
            return Err(Error::invalid(format!(
                "output path `{trimmed}` must be relative to the container worktree"
            )));
        }
        for comp in rel.components() {
            if matches!(
                comp,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err(Error::invalid(format!(
                    "path traversal disallowed in output path `{trimmed}`"
                )));
            }
        }
        let canon_root = fs::canonicalize(workspace_root)?;
        let candidate = canon_root.join(rel);
        let canon_file = fs::canonicalize(&candidate).map_err(|e| {
            Error::not_found(format!(
                "output file `{trimmed}` not found in worktree: {e}"
            ))
        })?;
        if !canon_file.starts_with(&canon_root) {
            return Err(Error::unauthorized(format!(
                "output path `{trimmed}` escapes container worktree boundary"
            )));
        }
        let bytes = fs::read(&canon_file)?;
        let media_type = infer_media_type(trimmed).to_owned();
        Ok((bytes, media_type))
    }
}

fn infer_media_type(path: &str) -> &'static str {
    if path.ends_with(".json") {
        "application/json"
    } else if path.ends_with(".md") {
        "text/markdown"
    } else if path.ends_with(".html") {
        "text/html"
    } else if path.ends_with(".yaml") || path.ends_with(".yml") || path.ends_with(".txt") {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}

pub struct GitNamespaceManager {
    pods_root: PathBuf,
}

impl GitNamespaceManager {
    pub fn new(pods_root: impl AsRef<Path>) -> Result<Self> {
        let pods_root = pods_root.as_ref().to_path_buf();
        fs::create_dir_all(&pods_root)?;
        Ok(Self { pods_root })
    }

    pub(crate) fn safe_slug(raw: &str) -> String {
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    fn main_dir(pod_dir: &Path) -> PathBuf {
        pod_dir.join("shared")
    }

    pub fn worktree_dir(pod_dir: &Path, branch: &str) -> PathBuf {
        if branch == "main" {
            Self::main_dir(pod_dir)
        } else {
            pod_dir.join("worktrees").join(Self::safe_slug(branch))
        }
    }

    /// Materializes joined child Pod outputs into `<worktree>/inputs/joined/<safe_key>` and commits
    /// ONLY `inputs/joined` onto `branch` so the resumed parent Agent can read them on disk without
    /// tripping `check_write_sandbox` or losing `expected_main_rev` parity.
    pub(crate) fn materialize_joined_inputs(
        pod_dir: &Path,
        branch: &str,
        joined: &BTreeMap<String, Vec<u8>>,
    ) -> Result<String> {
        let wt = Self::worktree_dir(pod_dir, branch);
        if !wt.exists() {
            return git_ok(&Self::main_dir(pod_dir), &["rev-parse", "HEAD"]);
        }
        let joined_dir = wt.join("inputs").join("joined");
        fs::create_dir_all(&joined_dir)?;
        for (key, bytes) in joined {
            fs::write(joined_dir.join(Self::safe_slug(key)), bytes)?;
        }
        git_ok(&wt, &["add", "-f", "--", "inputs/joined"])?;
        let (_, cached, _) = run_git(
            &wt,
            &["diff", "--cached", "--name-only", "--", "inputs/joined"],
        )?;
        if !cached.is_empty() {
            git_ok(
                &wt,
                &[
                    "commit",
                    "--only",
                    "-m",
                    "pod: materialize joined sub-worker outputs",
                    "--",
                    "inputs/joined",
                ],
            )?;
        }
        git_ok(&wt, &["rev-parse", "HEAD"])
    }
}

fn run_git_env(
    cwd: &Path,
    args: &[&str],
    extra_env: &[(&str, &Path)],
) -> Result<(bool, String, String)> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "AgentGenome")
        .env("GIT_AUTHOR_EMAIL", "pod@agentgenome.local")
        .env("GIT_COMMITTER_NAME", "AgentGenome")
        .env("GIT_COMMITTER_EMAIL", "pod@agentgenome.local")
        .args(["-c", "core.quotepath=false"])
        .args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output()?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

fn run_git_raw(cwd: &Path, args: &[&str]) -> Result<(bool, String, String)> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args(["-c", "core.quotepath=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "AgentGenome")
        .env("GIT_AUTHOR_EMAIL", "pod@agentgenome.local")
        .env("GIT_COMMITTER_NAME", "AgentGenome")
        .env("GIT_COMMITTER_EMAIL", "pod@agentgenome.local");
    let out = cmd.output()?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout)
            .trim_end_matches(['\r', '\n'])
            .to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<(bool, String, String)> {
    run_git_env(cwd, args, &[])
}

fn git_ok(cwd: &Path, args: &[&str]) -> Result<String> {
    let (ok, stdout, stderr) = run_git(cwd, args)?;
    if !ok {
        return Err(Error::internal(format!("git {:?} failed: {stderr}", args)));
    }
    Ok(stdout)
}

fn git_ok_env(cwd: &Path, args: &[&str], extra_env: &[(&str, &Path)]) -> Result<String> {
    let (ok, stdout, stderr) = run_git_env(cwd, args, extra_env)?;
    if !ok {
        return Err(Error::internal(format!("git {:?} failed: {stderr}", args)));
    }
    Ok(stdout)
}

fn commit_if_dirty(wt: &Path, msg: &str) -> Result<String> {
    let (_, status, _) = run_git(wt, &["status", "--porcelain"])?;
    if !status.is_empty() {
        git_ok(wt, &["add", "-A"])?;
        git_ok(wt, &["commit", "-m", msg])?;
    }
    git_ok(wt, &["rev-parse", "HEAD"])
}

impl NamespaceManager for GitNamespaceManager {
    fn mount_volumes(&self, pod: &Path, names: &[String]) -> Result<String> {
        let work = Self::main_dir(pod);
        let bindings = self.bindings(names)?;
        let record = pod.join("mounts.json");
        if record.is_file() {
            if fs::read(&record)?
                != serde_json::to_vec(&bindings).map_err(|e| Error::invalid(e.to_string()))?
            {
                return Err(Error::invalid("volume mapping changed"));
            }
            return git_ok(&work, &["rev-parse", "HEAD"]);
        }
        for (name, b) in &bindings {
            let dest = safe_target(&work, &format!("volumes/{name}"))?;
            stage_tree(&b.host_dir, &dest, b.mode == "ro")?;
        }
        let head = commit_if_dirty(&work, "pod: stage volumes")?;
        fs::write(
            record,
            serde_json::to_vec(&bindings).map_err(|e| Error::invalid(e.to_string()))?,
        )?;
        Ok(head)
    }
    fn publish_volumes(
        &self,
        pod: &Path,
        branch: &str,
        names: &[String],
        paths: &[String],
        allow: &[String],
    ) -> Result<()> {
        let bindings = self.bindings(names)?;
        if !names.is_empty()
            && fs::read(pod.join("mounts.json"))?
                != serde_json::to_vec(&bindings).map_err(|e| Error::invalid(e.to_string()))?
        {
            return Err(Error::invalid("volume mapping changed"));
        }
        let work = Self::worktree_dir(pod, branch);
        let mut writes = vec![];
        for path in paths.iter().filter(|p| p.starts_with("volumes/")) {
            let (key, rel) = path[8..]
                .split_once('/')
                .ok_or_else(|| Error::invalid("invalid volume path"))?;
            let b = bindings
                .get(key)
                .ok_or_else(|| Error::invalid("unbound volume"))?;
            if b.mode != "rw" || !super::matches_write_allowlist(path, allow) {
                return Err(Error::unauthorized("volume write denied"));
            }
            let src = safe_target(&work, path)?;
            if !src.is_file() {
                return Err(Error::unauthorized(
                    "only regular volume outputs can be published",
                ));
            }
            writes.push((src, safe_target(&b.host_dir, rel)?));
        }
        for (src, dest) in writes {
            let parent = dest
                .parent()
                .ok_or_else(|| Error::invalid("missing volume root"))?;
            fs::create_dir_all(parent)?;
            let tmp = tempfile::NamedTempFile::new_in(parent)?;
            fs::copy(src, tmp.path())?;
            tmp.persist(dest).map_err(|e| Error::from(e.error))?;
        }
        Ok(())
    }

    fn init_pod(
        &self,
        worker_id: &str,
        inputs: &BTreeMap<String, Vec<u8>>,
        mounts: &BTreeMap<String, Vec<u8>>,
    ) -> Result<(PathBuf, String)> {
        let pod_dir = self.pods_root.join(Self::safe_slug(worker_id));
        let main_wt = Self::main_dir(&pod_dir);
        if main_wt.join(".git").exists() {
            let head = git_ok(&main_wt, &["rev-parse", "HEAD"])?;
            return Ok((pod_dir, head));
        }
        fs::create_dir_all(main_wt.join("inputs"))?;
        fs::create_dir_all(pod_dir.join("worktrees"))?;
        fs::write(
            pod_dir.join("shared/.pod_keep"),
            b"agentgenome pod namespace\n",
        )?;
        for (key, bytes) in inputs {
            let safe_key = Self::safe_slug(key);
            let path = main_wt.join("inputs").join(safe_key);
            fs::write(&path, bytes)?;
            let mut mode = fs::metadata(&path)?.permissions();
            mode.set_readonly(true);
            fs::set_permissions(&path, mode)?;
        }
        for (rel_path, bytes) in mounts {
            let dst = safe_target(&main_wt, rel_path)?;
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(dst, bytes)?;
        }
        git_ok(&main_wt, &["init", "-b", "main"])?;
        git_ok(&main_wt, &["add", "-A"])?;
        git_ok(&main_wt, &["commit", "-m", "pod: initial inputs"])?;
        let head = git_ok(&main_wt, &["rev-parse", "HEAD"])?;
        Ok((pod_dir, head))
    }

    fn ensure_branch(
        &self,
        pod_dir: &Path,
        branch: &str,
        base_rev: &str,
    ) -> Result<(PathBuf, String)> {
        let main_wt = Self::main_dir(pod_dir);
        if branch == "main" {
            let head = git_ok(&main_wt, &["rev-parse", "HEAD"])?;
            return Ok((main_wt, head));
        }
        let target_wt = Self::worktree_dir(pod_dir, branch);
        if target_wt.exists() {
            let head = git_ok(&target_wt, &["rev-parse", "HEAD"])?;
            return Ok((target_wt, head));
        }
        let start = if base_rev.is_empty() || base_rev == "HEAD" {
            "main"
        } else {
            base_rev
        };
        let target_str = target_wt.to_string_lossy().to_string();
        git_ok(
            &main_wt,
            &["worktree", "add", "-b", branch, &target_str, start],
        )?;
        let head = git_ok(&target_wt, &["rev-parse", "HEAD"])?;
        Ok((target_wt, head))
    }

    /// Pure read-only diff: stages worktree changes into an ephemeral `GIT_INDEX_FILE`
    /// so zero commits are created and neither `HEAD` nor the real git index is mutated.
    fn diff(
        &self,
        pod_dir: &Path,
        worker_id: &str,
        base_ref: &str,
        head_ref: &str,
    ) -> Result<DiffView> {
        let main_wt = Self::main_dir(pod_dir);
        let head_wt = Self::worktree_dir(pod_dir, head_ref);
        let (names_raw, patch) = if head_wt.exists() {
            let tmp_idx = pod_dir.join(format!(".diff_idx_{}", new_id("idx")));
            let env = [("GIT_INDEX_FILE", tmp_idx.as_path())];
            let res = (|| -> Result<(String, String)> {
                git_ok_env(&head_wt, &["read-tree", "HEAD"], &env)?;
                git_ok_env(&head_wt, &["add", "-A"], &env)?;
                let n = git_ok_env(
                    &head_wt,
                    &["diff", "--cached", "--name-only", base_ref],
                    &env,
                )?;
                let p = git_ok_env(&head_wt, &["diff", "--cached", base_ref], &env)?;
                Ok((n, p))
            })();
            let _ = fs::remove_file(&tmp_idx);
            res?
        } else {
            let range = format!("{base_ref}..{head_ref}");
            let n = git_ok(&main_wt, &["diff", "--name-only", &range])?;
            let p = git_ok(&main_wt, &["diff", &range])?;
            (n, p)
        };
        let changed_files = names_raw
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        Ok(DiffView {
            worker_id: worker_id.to_string(),
            base_ref: base_ref.to_string(),
            head_ref: head_ref.to_string(),
            changed_files,
            patch,
        })
    }

    fn merge_branch(
        &self,
        pod_dir: &Path,
        source_branch: &str,
        target_branch: &str,
        expected_target_rev: &str,
        message: &str,
    ) -> Result<MergeOutcome> {
        let dst_wt = Self::worktree_dir(pod_dir, target_branch);
        let mut pre_sync_dst = git_ok(&dst_wt, &["rev-parse", "HEAD"])?;
        // Journal the operation before any commit. A commit trailer distinguishes a replay
        // from an unrelated HEAD move after a controller crash.
        let marker = message
            .lines()
            .last()
            .filter(|l| l.starts_with("AgentGenome-Request: "));
        if let Some(id) = marker {
            let journal = pod_dir.join("merge.json");
            let previous = if journal.exists() {
                Some(
                    serde_json::from_slice::<(String, String)>(&fs::read(&journal)?)
                        .map_err(|e| Error::invalid(e.to_string()))?,
                )
            } else {
                None
            };
            if let Some((pending, original)) = previous
                && pending == id
            {
                if original != pre_sync_dst {
                    let message = git_ok(&dst_wt, &["log", "-1", "--format=%B"])?;
                    let trailer = message.lines().last().unwrap_or_default();
                    if trailer == id {
                        return Ok(MergeOutcome::Merged {
                            prev_head_rev: original,
                            new_head_rev: pre_sync_dst,
                        });
                    }
                    if trailer != format!("Sync-{id}")
                        || git_ok(&dst_wt, &["rev-parse", "HEAD^"])? != original
                    {
                        return Err(Error::new(
                            ErrorCode::RevisionConflict,
                            "unrelated HEAD during merge replay",
                        ));
                    }
                    pre_sync_dst = original;
                }
            } else {
                let tmp = tempfile::NamedTempFile::new_in(pod_dir)?;
                fs::write(
                    tmp.path(),
                    serde_json::to_vec(&(id, &pre_sync_dst))
                        .map_err(|e| Error::invalid(e.to_string()))?,
                )?;
                tmp.as_file().sync_all()?;
                tmp.persist(journal).map_err(|e| Error::from(e.error))?;
            }
        }
        let src_wt = Self::worktree_dir(pod_dir, source_branch);
        if src_wt.exists() && source_branch != target_branch {
            commit_if_dirty(&src_wt, &format!("pod: pre-merge {source_branch}"))?;
        }
        let mut sync_message = format!("pod: sync {target_branch}");
        if let Some(id) = marker {
            sync_message.push_str(&format!("\n\nSync-{id}"));
        }
        if marker.is_some()
            && !expected_target_rev.is_empty()
            && expected_target_rev != pre_sync_dst
        {
            return Err(Error::new(ErrorCode::RevisionConflict, "target HEAD moved"));
        }
        let current_dst = commit_if_dirty(
            &dst_wt,
            if source_branch == target_branch && marker.is_some() {
                message
            } else {
                &sync_message
            },
        )?;
        if !expected_target_rev.is_empty()
            && expected_target_rev != pre_sync_dst
            && expected_target_rev != current_dst
        {
            return Err(Error::new(
                ErrorCode::RevisionConflict,
                format!(
                    "target branch `{target_branch}` head moved: expected {expected_target_rev}, got {current_dst}"
                ),
            ));
        }
        if source_branch == target_branch {
            return Ok(MergeOutcome::Merged {
                prev_head_rev: pre_sync_dst,
                new_head_rev: current_dst,
            });
        }
        let (ok, _, stderr) =
            run_git(&dst_wt, &["merge", "--no-ff", "-m", message, source_branch])?;
        if ok {
            let new_head_rev = git_ok(&dst_wt, &["rev-parse", "HEAD"])?;
            return Ok(MergeOutcome::Merged {
                prev_head_rev: pre_sync_dst,
                new_head_rev,
            });
        }
        let (_, unmerged, _) = run_git(&dst_wt, &["diff", "--name-only", "--diff-filter=U"])?;
        let (in_merge, _, _) = run_git(&dst_wt, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])?;
        if in_merge {
            git_ok(&dst_wt, &["merge", "--abort"])?;
        }
        let conflicting_paths: Vec<String> = unmerged
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if conflicting_paths.is_empty() {
            return Err(Error::invalid(format!(
                "git merge `{source_branch}` -> `{target_branch}` failed: {stderr}"
            )));
        }
        Ok(MergeOutcome::Conflicted(MergeConflict {
            source_branch: source_branch.to_string(),
            target_branch: target_branch.to_string(),
            conflicting_paths,
        }))
    }

    fn sync_branch_head(&self, pod_dir: &Path, branch: &str) -> Result<String> {
        let wt = Self::worktree_dir(pod_dir, branch);
        commit_if_dirty(&wt, &format!("pod: sync {branch}"))
    }

    fn changed_paths(&self, pod_dir: &Path, branch: &str, base_rev: &str) -> Result<Vec<String>> {
        let wt = Self::worktree_dir(pod_dir, branch);
        if !wt.exists() {
            return Ok(Vec::new());
        }
        let mut paths = std::collections::BTreeSet::new();
        let (_, porcelain, _) = run_git_raw(&wt, &["status", "--porcelain", "-uall"])?;
        for line in porcelain.lines() {
            let entry: String = line.chars().skip(3).collect();
            let cleaned = entry.trim().trim_matches('"');
            if cleaned.is_empty() {
                continue;
            }
            if let Some((old_p, new_p)) = cleaned.split_once(" -> ") {
                paths.insert(old_p.trim().trim_matches('"').to_owned());
                paths.insert(new_p.trim().trim_matches('"').to_owned());
            } else {
                paths.insert(cleaned.to_owned());
            }
        }
        if !base_rev.is_empty() {
            let range = format!("{base_rev}..HEAD");
            if let Ok((true, committed, _)) = run_git(&wt, &["diff", "--name-only", &range]) {
                for p in committed.lines().filter(|l| !l.is_empty()) {
                    paths.insert(p.trim().to_owned());
                }
            }
        }
        Ok(paths.into_iter().collect())
    }

    fn revert_worktree(&self, pod_dir: &Path, branch: &str, target_rev: &str) -> Result<()> {
        let wt = Self::worktree_dir(pod_dir, branch);
        if wt.exists() {
            let rev = if target_rev.is_empty() {
                "HEAD"
            } else {
                target_rev
            };
            let _ = run_git(&wt, &["reset", "--hard", rev])?;
            let _ = run_git(&wt, &["clean", "-fd"])?;
        }
        Ok(())
    }
}

// Never expose a writable host symlink to a worker. Stage a snapshot, then publish
// only individually authorized, regular output files at the turn boundary.
impl GitNamespaceManager {
    fn bindings(&self, names: &[String]) -> Result<BTreeMap<String, VolumeBinding>> {
        if names.is_empty() {
            return Ok(BTreeMap::new());
        }
        let home = self
            .pods_root
            .parent()
            .ok_or_else(|| Error::invalid("missing data root"))?;
        let all: BTreeMap<String, VolumeBinding> =
            serde_json::from_slice(&fs::read(home.join("volumes.json"))?)
                .map_err(|e| Error::invalid(e.to_string()))?;
        let mut selected = BTreeMap::new();
        for name in names {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            {
                return Err(Error::invalid("invalid volume name"));
            }
            let b = all
                .get(name)
                .ok_or_else(|| Error::invalid("unbound volume"))?;
            if !b.host_dir.is_dir()
                || b.host_dir.canonicalize()? != b.host_dir
                || !matches!(b.mode.as_str(), "ro" | "rw")
            {
                return Err(Error::invalid("invalid binding"));
            }
            selected.insert(name.clone(), b.clone());
        }
        Ok(selected)
    }
}
fn stage_tree(src: &Path, dst: &Path, readonly: bool) -> Result<()> {
    fs::create_dir_all(dst)?;
    if dst.canonicalize()?.starts_with(src) {
        return Err(Error::invalid("recursive volume"));
    }
    for item in fs::read_dir(src)? {
        let item = item?;
        if item.file_name() == ".git" {
            continue;
        }
        let path = dst.join(item.file_name());
        let ty = item.file_type()?;
        if ty.is_dir() {
            stage_tree(&item.path(), &path, readonly)?;
        } else if ty.is_file() {
            if path.symlink_metadata().is_ok() {
                return Err(Error::invalid("overlapping volume paths"));
            }
            fs::copy(item.path(), &path)?;
            if readonly {
                let mut mode = fs::metadata(&path)?.permissions();
                mode.set_readonly(true);
                fs::set_permissions(&path, mode)?;
            }
        } else {
            return Err(Error::invalid("volume contains non-regular file"));
        }
    }
    Ok(())
}
fn safe_target(root: &Path, path: &str) -> Result<PathBuf> {
    let mut result = root.to_owned();
    for part in path.split('/') {
        if matches!(part, "" | "." | ".." | ".git") || part.contains(['\\', '\0']) {
            return Err(Error::invalid("unsafe path"));
        }
        result.push(part);
        if result.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
            return Err(Error::invalid("symlink in path"));
        }
    }
    Ok(result)
}
