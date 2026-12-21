//! Orthogonal outer-layer abstractions:
//! 1. `RuntimeProfile` (`~/.agentgenome/runtime.json`): decouples portable SOP specs from host CLI bindings.
//! 2. `Package` Registry (`~/.agentgenome/packages/<name>/`): uniform `<name | path>` lookup, discovery, and validated installation.
//! 3. `Artifact` Output Export: symmetric retrieval of verified `Run.status.outputs` back to the host workspace.

use super::install::materialize_builtin_packages;
use crate::core::client::CoreClient;
mod toolkit;
use crate::core::protocol::compiler::CompiledPackage;
use crate::core::protocol::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const RUNTIME_FILE: &str = "runtime.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProfile {
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

impl Default for RuntimeProfile {
    fn default() -> Self {
        Self {
            backend: "qoder".into(),
            model: None,
            reasoning_effort: None,
        }
    }
}

impl RuntimeProfile {
    pub fn load(ag_home: &Path) -> Self {
        let path = ag_home.join(RUNTIME_FILE);
        fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .filter(|p| !p.backend.trim().is_empty())
            .unwrap_or_default()
    }

    pub fn save(&self, ag_home: &Path, overwrite: bool) -> Result<Self> {
        fs::create_dir_all(ag_home)?;
        let path = ag_home.join(RUNTIME_FILE);
        if path.exists() && !overwrite {
            return Ok(Self::load(ag_home));
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| Error::internal(format!("serialize runtime.json: {e}")))?;
        fs::write(&path, body + "\n")?;
        Ok(self.clone())
    }
}

/// Compiles a package, binding `RuntimeProfile` ONLY when the package omitted `spec.runtime`
/// (never silently overriding a package's pinned runtime or `requireExactModel`).
pub fn compile_with_profile(
    pkg_dir: &Path,
    explicit_backend: Option<&str>,
    explicit_model: Option<&str>,
    profile: &RuntimeProfile,
) -> Result<CompiledPackage> {
    compile_with_profile_and_effort(pkg_dir, explicit_backend, explicit_model, None, profile)
}

pub fn compile_with_profile_and_effort(
    pkg_dir: &Path,
    explicit_backend: Option<&str>,
    explicit_model: Option<&str>,
    explicit_effort: Option<&str>,
    profile: &RuntimeProfile,
) -> Result<CompiledPackage> {
    let initial = toolkit::compile(pkg_dir, explicit_backend, explicit_model, explicit_effort)?;
    if explicit_backend.is_some() || initial.has_pinned_runtime {
        return Ok(initial);
    }
    let eff_model = if initial.model.is_empty() {
        explicit_model.or(profile.model.as_deref())
    } else {
        explicit_model
    };
    let eff_effort = if initial.reasoning_effort.is_none() {
        explicit_effort.or(profile.reasoning_effort.as_deref())
    } else {
        explicit_effort
    };
    toolkit::compile(
        pkg_dir,
        Some(profile.backend.as_str()),
        eff_model,
        eff_effort,
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageSummary {
    pub name: String,
    pub namespace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub version: String,
    pub description: String,
    pub has_pinned_runtime: bool,
    pub declared_inputs: Vec<String>,
    pub declared_outputs: Vec<String>,
    pub pkg_dir: String,
}

impl PackageSummary {
    pub fn from_compiled(pkg: &CompiledPackage, pkg_dir: &Path) -> Self {
        Self {
            name: pkg.name.clone(),
            namespace: pkg.namespace.clone(),
            alias: pkg.graph.alias.clone(),
            version: pkg.version.clone(),
            description: pkg.description.clone(),
            has_pinned_runtime: pkg.has_pinned_runtime,
            declared_inputs: pkg.declared_inputs.clone(),
            declared_outputs: pkg.graph.output_bindings.keys().cloned().collect(),
            pkg_dir: pkg_dir.display().to_string(),
        }
    }
}

pub fn packages_root(ag_home: &Path) -> PathBuf {
    ag_home.join("packages")
}

fn validate_safe_segment(seg: &str, label: &str) -> Result<()> {
    let trimmed = seg.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') {
        return Err(Error::invalid(format!("invalid {label} `{seg}`")));
    }
    let p = Path::new(trimmed);
    if p.components().count() != 1 || !matches!(p.components().next(), Some(Component::Normal(_))) {
        return Err(Error::invalid(format!(
            "{label} `{seg}` must be a single path segment without `/` or `..`"
        )));
    }
    Ok(())
}

/// Resolves `<local_dir | package_name>` uniformly (defaulting to `"create-sop"` when omitted).
pub fn resolve_package_ref(ag_home: &Path, raw_ref: Option<&str>) -> Result<PathBuf> {
    let builtin_dir = materialize_builtin_packages(ag_home)?;
    let Some(r) = raw_ref.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(builtin_dir);
    };
    let as_path = Path::new(r);
    if as_path.join("genome.yaml").is_file() {
        return Ok(as_path.to_path_buf());
    }
    validate_safe_segment(r, "package reference")?;
    let candidate = packages_root(ag_home).join(r);
    if candidate.join("genome.yaml").is_file() {
        return Ok(candidate);
    }
    Err(Error::not_found(format!(
        "SOP package `{r}` (checked local directory and `{}`)",
        packages_root(ag_home).display()
    )))
}

pub fn list_packages(ag_home: &Path, profile: &RuntimeProfile) -> Result<Vec<PackageSummary>> {
    let _ = materialize_builtin_packages(ag_home)?;
    installed_packages(ag_home, profile)
}

pub(super) fn installed_packages(
    ag_home: &Path,
    profile: &RuntimeProfile,
) -> Result<Vec<PackageSummary>> {
    let root = packages_root(ag_home);
    let mut items = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let p = entry.path();
            let is_hidden = entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with('.'));
            if is_hidden || !p.join("genome.yaml").is_file() {
                continue;
            }
            if let Ok(compiled) = compile_with_profile(&p, None, None, profile) {
                items.push(PackageSummary::from_compiled(&compiled, &p));
            }
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

pub fn install_package_dir(
    ag_home: &Path,
    src_dir: &Path,
    profile: &RuntimeProfile,
) -> Result<PackageSummary> {
    let root = packages_root(ag_home);
    fs::create_dir_all(&root)?;

    let staging = root.join(format!(".staging-{}", uuid::Uuid::new_v4().simple()));
    if let Err(e) = copy_dir_recursive(src_dir, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }
    let compiled = match compile_with_profile(&staging, None, None, profile) {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    if let Err(e) = validate_safe_segment(&compiled.name, "package metadata.name") {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    let dst_dir = root.join(&compiled.name);
    let same_canonical = fs::canonicalize(src_dir)
        .ok()
        .zip(fs::canonicalize(&dst_dir).ok())
        .is_some_and(|(a, b)| a == b);
    if same_canonical {
        let _ = fs::remove_dir_all(&staging);
        return Ok(PackageSummary::from_compiled(&compiled, &dst_dir));
    }

    if dst_dir.exists() {
        fs::remove_dir_all(&dst_dir)?;
    }
    fs::rename(&staging, &dst_dir)?;
    Ok(PackageSummary::from_compiled(&compiled, &dst_dir))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("._"))
        {
            continue;
        }
        let ftype = entry.file_type()?;
        if ftype.is_symlink() {
            return Err(Error::invalid(format!(
                "package cannot contain symlink `{}`",
                entry.path().display()
            )));
        }
        let target = dst.join(entry.file_name());
        if ftype.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if ftype.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

pub fn install_package_archive_bytes(
    ag_home: &Path,
    archive_bytes: &[u8],
    profile: &RuntimeProfile,
) -> Result<PackageSummary> {
    let tmp = tempfile::TempDir::new()?;
    let archive_path = tmp.path().join("pkg.tar.gz");
    fs::write(&archive_path, archive_bytes)?;

    let verbose_out = Command::new("tar")
        .env("LC_ALL", "C")
        .env("COPYFILE_DISABLE", "1")
        .arg("-tvzf")
        .arg(&archive_path)
        .output()?;
    if !verbose_out.status.success() {
        return Err(Error::invalid(format!(
            "invalid tar.gz package archive: {}",
            String::from_utf8_lossy(&verbose_out.stderr).trim()
        )));
    }
    for line in String::from_utf8_lossy(&verbose_out.stdout).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let kind = trimmed.chars().next().unwrap_or('?');
        // Allow regular files ('-'), directories ('d'), and POSIX PAX extended headers ('x'/'g')
        // emitted by macOS `bsdtar`, while blocking symlinks ('l'), hardlinks ('h'), and special nodes.
        if !matches!(kind, '-' | 'd' | 'x' | 'g') {
            return Err(Error::invalid(format!(
                "package archive cannot contain symlink, hardlink, or special entry (`{trimmed}`)"
            )));
        }
    }

    let list_out = Command::new("tar")
        .arg("-tzf")
        .arg(&archive_path)
        .output()?;
    if !list_out.status.success() {
        return Err(Error::invalid(format!(
            "invalid tar.gz package archive: {}",
            String::from_utf8_lossy(&list_out.stderr).trim()
        )));
    }
    for line in String::from_utf8_lossy(&list_out.stdout).lines() {
        let p = Path::new(line.trim());
        if p.is_absolute()
            || p.components()
                .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
        {
            return Err(Error::invalid(format!(
                "unsafe path `{line}` inside package archive"
            )));
        }
    }

    let unpack_dir = tmp.path().join("unpacked");
    fs::create_dir_all(&unpack_dir)?;
    let ext_out = Command::new("tar")
        .arg("-xzf")
        .arg(&archive_path)
        .arg("-C")
        .arg(&unpack_dir)
        .output()?;
    if !ext_out.status.success() {
        return Err(Error::invalid(format!(
            "failed to extract package archive: {}",
            String::from_utf8_lossy(&ext_out.stderr).trim()
        )));
    }

    let pkg_root = locate_unpacked_genome_root(&unpack_dir)?;
    install_package_dir(ag_home, &pkg_root, profile)
}

fn locate_unpacked_genome_root(unpack_dir: &Path) -> Result<PathBuf> {
    if unpack_dir.join("genome.yaml").is_file() {
        return Ok(unpack_dir.to_path_buf());
    }
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(unpack_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            subdirs.push(entry.path());
        }
    }
    if subdirs.len() == 1 && subdirs[0].join("genome.yaml").is_file() {
        return Ok(subdirs.remove(0));
    }
    Err(Error::invalid(
        "package archive does not contain `genome.yaml` at root",
    ))
}

pub fn install_package_from_path(
    ag_home: &Path,
    source: &Path,
    profile: &RuntimeProfile,
) -> Result<PackageSummary> {
    if source.is_dir() {
        return install_package_dir(ag_home, source, profile);
    }
    if source.is_file() {
        let bytes = fs::read(source)?;
        return install_package_archive_bytes(ag_home, &bytes, profile);
    }
    Err(Error::not_found(format!(
        "package source `{}`",
        source.display()
    )))
}

pub async fn install_package_from_run(
    ag_home: &Path,
    client: &CoreClient,
    run_id: &str,
    output_key: Option<&str>,
    profile: &RuntimeProfile,
) -> Result<PackageSummary> {
    let run = client.get_run(run_id).await?;
    let key = output_key.unwrap_or("package_archive");
    let art_ref = run.status.outputs.get(key).ok_or_else(|| {
        Error::not_found(format!(
            "output `{key}` on run `{run_id}` (phase={:?})",
            run.status.phase
        ))
    })?;
    let bytes = client.get_artifact(art_ref).await?;
    install_package_archive_bytes(ag_home, &bytes, profile)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedArtifact {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

pub async fn export_run_outputs(
    client: &CoreClient,
    run_id: &str,
    out_dir: &Path,
) -> Result<BTreeMap<String, ExportedArtifact>> {
    let run = client.get_run(run_id).await?;
    if run.status.outputs.is_empty() {
        return Err(Error::invalid(format!(
            "run `{run_id}` has no sealed outputs yet (phase={:?})",
            run.status.phase
        )));
    }
    fs::create_dir_all(out_dir)?;
    let mut exported = BTreeMap::new();
    for (key, art_ref) in &run.status.outputs {
        validate_safe_segment(key, "output key")?;
        let bytes = client.get_artifact(art_ref).await?;
        let dst = out_dir.join(key);
        fs::write(&dst, &bytes)?;
        exported.insert(
            key.clone(),
            ExportedArtifact {
                path: dst.display().to_string(),
                sha256: art_ref.sha256.clone(),
                size: art_ref.size,
            },
        );
    }
    Ok(exported)
}

pub(super) fn policy(dir: &Path) -> Result<crate::core::protocol::entities::WorkloadPolicy> {
    let doc = crate::core::protocol::yaml_lite::parse_yaml_doc(&fs::read_to_string(
        dir.join("genome.yaml"),
    )?)?;
    let Some(value) = doc.pointer("/spec/policy") else {
        return Ok(Default::default());
    };
    let policy: crate::core::protocol::entities::WorkloadPolicy =
        serde_json::from_value(value.clone())
            .map_err(|e| Error::invalid(format!("invalid spec.policy: {e}")))?;
    policy.validate()?;
    Ok(policy)
}

pub(super) fn installed_sop(home: &Path, name: &str) -> Result<CompiledPackage> {
    validate_safe_segment(name, "installed SOP")?;
    let root = packages_root(home);
    let dir = root.join(name);
    if root.is_symlink()
        || dir.is_symlink()
        || dir.join("genome.yaml").is_symlink()
        || !dir.join("genome.yaml").is_file()
    {
        return Err(Error::not_found("installed SOP"));
    }
    let pkg = compile_with_profile(&dir, None, None, &RuntimeProfile::load(home))?;
    if pkg.name != name {
        return Err(Error::invalid("installed name mismatch"));
    }
    Ok(pkg)
}
