//! Deterministic `AgentGenome` Package Compiler (`agentgenome.io/v1`).
//! Validates `genome.yaml` + `agents/*.md` + `spec/` + `mounts/`, enforces the 6 static
//! admission rules, and compiles into `GraphDefinition` + content-addressed mount blobs.

use super::entities::{
    AgentTemplate, HumanGateSpec, InputSource, JoinRule, OutputBinding, PodRoutingPolicy,
    StepContract, WorkerTemplate,
};
use super::error::{Error, Result};
use super::graph::{GraphDefinition, NodeDefinition};
use super::model::{ArtifactRef, PermissionSet, Quota};
use super::yaml_lite::{parse_yaml_doc, split_frontmatter};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledPackage {
    pub name: String,
    pub version: String,
    pub description: String,
    pub backend: String,
    pub model: String,
    pub has_pinned_runtime: bool,
    pub require_exact_model: bool,
    pub declared_inputs: Vec<String>,
    pub graph: GraphDefinition,
    pub blobs: Vec<(ArtifactRef, Vec<u8>)>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawGenomeDoc {
    api_version: String,
    kind: String,
    metadata: RawMeta,
    spec: RawGenomeSpec,
}

#[derive(Debug, Deserialize)]
struct RawMeta {
    name: String,
    #[serde(default)]
    alias: Option<String>,
    #[serde(default = "default_ver")]
    version: String,
    #[serde(default)]
    description: String,
}

fn default_ver() -> String {
    "0.1.0".into()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawGenomeSpec {
    #[serde(default)]
    runtime: RawRuntime,
    #[serde(default)]
    quota: RawQuota,
    #[serde(default = "default_parallel")]
    max_parallel_pods: usize,
    #[serde(default)]
    io: RawGenomeIo,
    nodes: Vec<RawNode>,
}

fn default_parallel() -> usize {
    4
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRuntime {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    require_exact_model: Option<bool>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawQuota {
    #[serde(default = "d_pcalls")]
    max_provider_calls: u64,
    #[serde(default = "d_tcalls")]
    max_tool_calls: u64,
    #[serde(default = "d_tokens")]
    max_tokens: u64,
    #[serde(default = "d_wall")]
    max_wall_secs: u64,
    #[serde(default = "d_depth")]
    max_depth: u32,
}

fn d_pcalls() -> u64 {
    40
}
fn d_tcalls() -> u64 {
    120
}
fn d_tokens() -> u64 {
    500_000
}
fn d_wall() -> u64 {
    900
}
fn d_depth() -> u32 {
    4
}

impl Default for RawQuota {
    fn default() -> Self {
        Self {
            max_provider_calls: d_pcalls(),
            max_tool_calls: d_tcalls(),
            max_tokens: d_tokens(),
            max_wall_secs: d_wall(),
            max_depth: d_depth(),
        }
    }
}

impl From<RawQuota> for Quota {
    fn from(r: RawQuota) -> Self {
        Self {
            max_provider_calls: r.max_provider_calls,
            max_tool_calls: r.max_tool_calls,
            max_tokens: r.max_tokens,
            max_wall_secs: r.max_wall_secs,
            max_depth: r.max_depth,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawGenomeIo {
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    outputs: BTreeMap<String, RawOutputRef>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOutputRef {
    from_node: String,
    key: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNode {
    id: String,
    #[serde(default)]
    alias: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    start_gate: Option<String>,
    #[serde(default)]
    inputs: BTreeMap<String, RawInputBinding>,
    #[serde(default)]
    contract: RawContract,
    #[serde(default = "default_join_str")]
    join_rule: String,
    workers: Vec<RawWorker>,
}

fn default_join_str() -> String {
    "all".into()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInputBinding {
    #[serde(default)]
    from_run_input: Option<String>,
    #[serde(default)]
    from_node: Option<String>,
    #[serde(default)]
    key: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawContract {
    #[serde(default)]
    description: String,
    #[serde(default)]
    required_outputs: Vec<String>,
    #[serde(default)]
    verifier: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorker {
    id: String,
    #[serde(default)]
    alias: Option<String>,
    goal: String,
    #[serde(default)]
    depends_on: Vec<String>,
    quota: RawQuota,
    #[serde(default)]
    permissions: RawPermissions,
    #[serde(default)]
    mounts: Vec<RawMount>,
    #[serde(default)]
    routing: RawRouting,
    agents: Vec<RawAgentBinding>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPermissions {
    #[serde(default)]
    allowed_tools: BTreeSet<String>,
    #[serde(default)]
    allow_shell: bool,
    #[serde(default)]
    allow_expand: bool,
    #[serde(default)]
    allow_merge: bool,
}

#[derive(Debug, Deserialize)]
struct RawMount {
    from: String,
    to: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRouting {
    #[serde(default)]
    entry_agents: Vec<String>,
    #[serde(default)]
    allowed_mentions: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    mergers: BTreeSet<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAgentBinding {
    name: String,
    #[serde(default)]
    alias: Option<String>,
    #[serde(rename = "ref")]
    agent_file: String,
    #[serde(default = "default_main")]
    mount_branch: String,
    #[serde(default)]
    backend_override: Option<String>,
    #[serde(default)]
    model_override: Option<String>,
}

fn default_main() -> String {
    "main".into()
}

#[derive(Debug, Deserialize)]
struct RawAgentFrontmatter {
    name: String,
    #[serde(default)]
    alias: Option<String>,
    role: String,
    #[serde(default)]
    host_tools: Vec<String>,
    #[serde(default)]
    primitives: Vec<String>,
    #[serde(default)]
    write_paths: Vec<String>,
    #[serde(default)]
    io: RawAgentIo,
}

#[derive(Debug, Default, Deserialize)]
struct RawAgentIo {
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    outputs: Vec<String>,
}

pub fn compile_package(
    pkg_dir: &Path,
    backend_override: Option<&str>,
    model_override: Option<&str>,
) -> Result<CompiledPackage> {
    let manifest_path = safe_join(pkg_dir, "genome.yaml")?;
    let raw_yaml = fs::read_to_string(&manifest_path)
        .map_err(|e| Error::invalid(format!("missing genome.yaml in {:?}: {e}", pkg_dir)))?;
    let doc_val = parse_yaml_doc(&raw_yaml)?;
    let doc: RawGenomeDoc = serde_json::from_value(doc_val)
        .map_err(|e| Error::invalid(format!("genome.yaml schema error: {e}")))?;
    if doc.api_version != "agentgenome.io/v1" || doc.kind != "Genome" {
        return Err(Error::invalid(
            "genome.yaml must declare apiVersion: agentgenome.io/v1 and kind: Genome",
        ));
    }
    ensure_nonempty_tests_dir(pkg_dir)?;

    let raw_rt_backend = doc
        .spec
        .runtime
        .backend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_rt_model = doc
        .spec
        .runtime
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if raw_rt_backend.is_some_and(|s| s.eq_ignore_ascii_case("auto"))
        || raw_rt_model.is_some_and(|s| s.eq_ignore_ascii_case("auto"))
        || backend_override.is_some_and(|s| s.trim().eq_ignore_ascii_case("auto"))
        || model_override.is_some_and(|s| s.trim().eq_ignore_ascii_case("auto"))
    {
        return Err(Error::invalid(
            "`auto` runtime backend or model fallback is forbidden",
        ));
    }

    let pinned_backend = raw_rt_backend;
    let pinned_model = raw_rt_model;
    let require_exact_model = doc
        .spec
        .runtime
        .require_exact_model
        .unwrap_or_else(|| pinned_model.is_some());
    if require_exact_model && pinned_model.is_none() {
        return Err(Error::invalid(
            "`spec.runtime.requireExactModel: true` requires a non-empty `spec.runtime.model`",
        ));
    }

    let clean_b_ovr = backend_override.map(str::trim).filter(|s| !s.is_empty());
    let clean_m_ovr = model_override.map(str::trim).filter(|s| !s.is_empty());
    if require_exact_model {
        if let (Some(pb), Some(ob)) = (pinned_backend, clean_b_ovr)
            && pb != ob
        {
            return Err(Error::invalid(format!(
                "package pins runtime backend `{pb}` (`requireExactModel: true`); cannot override with `{ob}`"
            )));
        }
        if let (Some(pm), Some(om)) = (pinned_model, clean_m_ovr)
            && pm != om
        {
            return Err(Error::invalid(format!(
                "package pins exact model `{pm}` (`requireExactModel: true`); cannot override with `{om}`"
            )));
        }
    }

    let has_pinned_runtime =
        pinned_backend.is_some() || pinned_model.is_some() || require_exact_model;

    let backend = clean_b_ovr.or(pinned_backend).unwrap_or("qoder").to_owned();
    let resolved_model: Option<String> = clean_m_ovr.or(pinned_model).map(str::to_owned);
    let run_inputs: BTreeSet<&str> = doc.spec.io.inputs.iter().map(String::as_str).collect();
    let node_outputs: BTreeMap<String, BTreeSet<String>> = doc
        .spec
        .nodes
        .iter()
        .map(|n| {
            (
                n.id.as_str().to_owned(),
                n.contract
                    .required_outputs
                    .iter()
                    .map(|s| s.as_str().to_owned())
                    .collect(),
            )
        })
        .collect();
    let output_bindings = map_output_bindings(doc.spec.io.outputs);

    let mut blob_map: BTreeMap<String, (ArtifactRef, Vec<u8>)> = BTreeMap::new();
    let mut nodes = Vec::with_capacity(doc.spec.nodes.len());
    for rn in doc.spec.nodes {
        nodes.push(compile_node(
            pkg_dir,
            rn,
            &backend,
            resolved_model.as_deref(),
            &run_inputs,
            &node_outputs,
            &mut blob_map,
        )?);
    }

    let graph = GraphDefinition {
        name: doc.metadata.name.as_str().to_owned(),
        alias: clean_alias(doc.metadata.alias),
        description: doc.metadata.description.as_str().to_owned(),
        quota: doc.spec.quota.into(),
        max_parallel_pods: doc.spec.max_parallel_pods,
        output_bindings,
        nodes,
    };
    graph.validate()?;

    Ok(CompiledPackage {
        name: doc.metadata.name,
        version: doc.metadata.version,
        description: doc.metadata.description,
        backend,
        model: resolved_model.unwrap_or_default(),
        has_pinned_runtime,
        require_exact_model,
        declared_inputs: doc.spec.io.inputs,
        graph,
        blobs: blob_map.into_values().collect(),
    })
}

fn map_output_bindings(raw: BTreeMap<String, RawOutputRef>) -> BTreeMap<String, OutputBinding> {
    raw.into_iter()
        .map(|(k, r)| {
            (
                k,
                OutputBinding {
                    from_node: r.from_node,
                    key: r.key,
                },
            )
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn compile_node(
    pkg_dir: &Path,
    rn: RawNode,
    default_backend: &str,
    default_model: Option<&str>,
    run_inputs: &BTreeSet<&str>,
    node_outputs: &BTreeMap<String, BTreeSet<String>>,
    blobs: &mut BTreeMap<String, (ArtifactRef, Vec<u8>)>,
) -> Result<NodeDefinition> {
    let mut inputs = BTreeMap::new();
    for (local_k, bind) in rn.inputs {
        let src = if let Some(rk) = bind.from_run_input {
            if !run_inputs.contains(rk.as_str()) {
                return Err(Error::invalid(format!(
                    "node `{}` binds undeclared run input `{rk}`",
                    rn.id
                )));
            }
            InputSource::RunInput(rk)
        } else if let (Some(nid), Some(key)) = (bind.from_node, bind.key) {
            if !rn.dependencies.contains(&nid) {
                return Err(Error::invalid(format!(
                    "node `{}` binds fromNode `{nid}` which is not listed in its dependencies",
                    rn.id
                )));
            }
            let valid = node_outputs
                .get(&nid)
                .is_some_and(|outs| outs.contains(&key));
            if !valid {
                return Err(Error::invalid(format!(
                    "node `{}` binds undeclared upstream output `{nid}.{key}`",
                    rn.id
                )));
            }
            InputSource::NodeOutput { node_id: nid, key }
        } else {
            return Err(Error::invalid(format!(
                "node `{}` input `{local_k}` must specify fromRunInput or fromNode+key",
                rn.id
            )));
        };
        inputs.insert(local_k, src);
    }

    let mut verifier_mount: Option<(String, ArtifactRef)> = None;
    if let Some(ref vpath) = rn.contract.verifier {
        let full = safe_join(pkg_dir, vpath)?;
        let bytes = fs::read(&full).map_err(|e| {
            Error::invalid(format!("node `{}` verifier `{vpath}` missing: {e}", rn.id))
        })?;
        if let Ok(txt) = std::str::from_utf8(&bytes) {
            check_no_host_paths(vpath, txt)?;
        }
        let art = register_blob(bytes, blobs);
        verifier_mount = Some((format!(".genome/{vpath}"), art));
    }

    let join_rule = parse_join_rule(&rn.join_rule)?;
    let mut workers = Vec::with_capacity(rn.workers.len());
    for rw in rn.workers {
        workers.push(compile_worker(
            pkg_dir,
            rw,
            default_backend,
            default_model,
            verifier_mount.as_ref(),
            blobs,
        )?);
    }

    Ok(NodeDefinition {
        name: rn.id,
        alias: clean_alias(rn.alias),
        dependencies: rn.dependencies,
        inputs,
        contract: StepContract {
            required_outputs: rn.contract.required_outputs.into_iter().collect(),
            description: rn.contract.description,
            verifier: rn.contract.verifier,
        },
        start_gate: rn.start_gate.map(|prompt| HumanGateSpec { prompt }),
        workers,
        join_rule,
    })
}

fn compile_worker(
    pkg_dir: &Path,
    rw: RawWorker,
    default_backend: &str,
    default_model: Option<&str>,
    verifier_mount: Option<&(String, ArtifactRef)>,
    blobs: &mut BTreeMap<String, (ArtifactRef, Vec<u8>)>,
) -> Result<WorkerTemplate> {
    let mut mounts = BTreeMap::new();
    if let Some((target, art)) = verifier_mount {
        mounts.insert(target.as_str().to_owned(), art.clone());
    }
    for m in rw.mounts {
        validate_rel_path(&m.to)?;
        let src_path = safe_join(pkg_dir, &m.from)?;
        let bytes = fs::read(&src_path).map_err(|e| {
            Error::invalid(format!(
                "worker `{}` mount `{}` missing: {e}",
                rw.id, m.from
            ))
        })?;
        if let Ok(txt) = std::str::from_utf8(&bytes) {
            check_no_machine_paths(&m.from, txt)?;
        }
        let art = register_blob(bytes, blobs);
        mounts.insert(m.to, art);
    }

    let perms = PermissionSet {
        allowed_tools: rw.permissions.allowed_tools,
        allow_shell: rw.permissions.allow_shell,
        allow_expand: rw.permissions.allow_expand,
        allow_merge: rw.permissions.allow_merge,
    };
    let routing = PodRoutingPolicy {
        entry_agents: rw.routing.entry_agents,
        allowed_mentions: rw.routing.allowed_mentions,
        mergers: rw.routing.mergers,
    };

    let mut agents = Vec::with_capacity(rw.agents.len());
    for ab in rw.agents {
        agents.push(compile_agent_binding(
            pkg_dir,
            &rw.id,
            ab,
            default_backend,
            default_model,
            &perms,
            &routing,
        )?);
    }

    Ok(WorkerTemplate {
        local_id: rw.id,
        alias: clean_alias(rw.alias),
        goal: rw.goal,
        depends_on: rw.depends_on,
        quota: rw.quota.into(),
        permissions: perms,
        mounts,
        agents,
        routing,
        max_unsealed_idle_nudges: Some(2),
    })
}

fn compile_agent_binding(
    pkg_dir: &Path,
    worker_id: &str,
    ab: RawAgentBinding,
    default_backend: &str,
    default_model: Option<&str>,
    perms: &PermissionSet,
    routing: &PodRoutingPolicy,
) -> Result<AgentTemplate> {
    let md_path = safe_join(pkg_dir, &ab.agent_file)?;
    let raw_md = fs::read_to_string(&md_path).map_err(|e| {
        Error::invalid(format!(
            "worker `{worker_id}` missing agent file `{}`: {e}",
            ab.agent_file
        ))
    })?;
    let (fm_val, body) = split_frontmatter(&raw_md)?;
    check_no_host_paths(&ab.agent_file, &body)?;
    let fm: RawAgentFrontmatter = serde_json::from_value(fm_val)
        .map_err(|e| Error::invalid(format!("agent `{}` frontmatter error: {e}", ab.agent_file)))?;

    if fm.write_paths.is_empty()
        && fm
            .host_tools
            .iter()
            .any(|t| t == "Write" || t == "Edit" || t == "write_file")
    {
        return Err(Error::invalid(format!(
            "read-only agent `{}` (`write_paths: []`) cannot request Write/Edit host_tools",
            fm.name
        )));
    }
    for prim in &fm.primitives {
        if !perms.allowed_tools.is_empty() && !perms.allowed_tools.contains(prim) {
            return Err(Error::invalid(format!(
                "agent `{}` requests primitive `{prim}` not allowed by worker `{worker_id}`",
                ab.name
            )));
        }
    }
    if fm.primitives.iter().any(|p| p == "merge")
        && !routing.mergers.is_empty()
        && !routing.mergers.contains(&ab.name)
        && !routing.mergers.contains(&fm.role)
    {
        return Err(Error::invalid(format!(
            "agent `{}` requests `merge` primitive but is not in worker `{worker_id}` routing.mergers",
            ab.name
        )));
    }

    Ok(AgentTemplate {
        name: ab.name,
        alias: clean_alias(ab.alias).or_else(|| clean_alias(fm.alias)),
        role: fm.role,
        backend_ref: ab
            .backend_override
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_backend.to_owned()),
        agent_ref: format!("agent:{}", fm.name),
        model: ab
            .model_override
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| default_model.map(str::to_owned)),
        instructions: body,
        mount_branch: ab.mount_branch,
        host_tools: fm.host_tools,
        granted_tools: fm.primitives,
        write_paths: fm.write_paths,
        io_inputs: fm.io.inputs,
        io_outputs: fm.io.outputs,
    })
}

fn clean_alias(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn check_no_host_paths(file_label: &str, body: &str) -> Result<()> {
    for banned in ["/home/", "/Users/", "/root/", "/Qoder/", "~/"] {
        if body.contains(banned) {
            return Err(Error::invalid(format!(
                "agent `{file_label}` contains forbidden hardcoded host path `{banned}`"
            )));
        }
    }
    Ok(())
}

fn check_no_machine_paths(file_label: &str, body: &str) -> Result<()> {
    for banned in ["/home/", "/Users/", "/root/", "/Qoder/"] {
        if body.contains(banned) {
            return Err(Error::invalid(format!(
                "mounted script `{file_label}` contains forbidden machine-specific path `{banned}`"
            )));
        }
    }
    Ok(())
}

fn parse_join_rule(raw: &str) -> Result<JoinRule> {
    let s = raw.trim();
    if s == "all" {
        return Ok(JoinRule::All);
    }
    if let Some(num) = s
        .strip_prefix("any:")
        .or_else(|| s.strip_prefix("any(").and_then(|r| r.strip_suffix(')')))
    {
        let k = num
            .trim()
            .parse::<u32>()
            .map_err(|_| Error::invalid(format!("invalid joinRule `{raw}`")))?;
        return Ok(JoinRule::Any(k.max(1)));
    }
    Err(Error::invalid(format!("unsupported joinRule `{raw}`")))
}

fn register_blob(
    bytes: Vec<u8>,
    blobs: &mut BTreeMap<String, (ArtifactRef, Vec<u8>)>,
) -> ArtifactRef {
    let hex = format!("{:x}", Sha256::digest(&bytes));
    let art = ArtifactRef {
        id: format!("sha256:{hex}"),
        sha256: hex.as_str().to_owned(),
        size: bytes.len() as u64,
        media_type: "application/octet-stream".into(),
    };
    blobs.entry(hex).or_insert_with(|| (art.clone(), bytes));
    art
}

fn validate_rel_path(rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(Error::invalid(format!(
            "path `{rel}` must be relative without `..`"
        )));
    }
    Ok(())
}

fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_rel_path(rel)?;
    Ok(root.join(rel))
}

fn ensure_nonempty_tests_dir(pkg_dir: &Path) -> Result<()> {
    let tests_dir = pkg_dir.join("tests");
    let mut has_entry = false;
    if let Ok(entries) = fs::read_dir(&tests_dir) {
        for entry in entries.flatten() {
            has_entry = true;
            scan_test_tree(&entry.path())?;
        }
    }
    if !has_entry {
        return Err(Error::invalid(format!(
            "package `{}` must contain a non-empty `tests/` regression directory",
            pkg_dir.display()
        )));
    }
    Ok(())
}

fn scan_test_tree(path: &Path) -> Result<()> {
    if path.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                scan_test_tree(&entry.path())?;
            }
        }
    } else if let Ok(bytes) = fs::read(path)
        && let Ok(txt) = std::str::from_utf8(&bytes)
    {
        check_no_machine_paths(&path.display().to_string(), txt)?;
    }
    Ok(())
}
