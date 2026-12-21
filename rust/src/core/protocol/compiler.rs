//! Deterministic `AgentGenome` Package Compiler (`agentgenome.io/v1`).
//! Validates `genome.yaml` + `agents/*.md` + `spec/` + `mounts/`, enforces the 6 static
//! admission rules, and compiles into `GraphDefinition` + content-addressed mount blobs.

use super::entities::{
    AgentTemplate, HumanGateSpec, InputSource, JoinRule, OutputBinding, PodRoutingPolicy,
    SessionMode, StepContract, WorkerTemplate,
};
use super::error::{Error, Result};
use super::graph::{GraphDefinition, NodeDefinition, RouteEdge};
use super::image::{AgentImage, BoundImage, EntrySpec, IoEntry, Layer, RuntimeSpec, sandbox_path};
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
    #[serde(default = "default_ns")]
    pub namespace: String,
    pub version: String,
    pub description: String,
    pub backend: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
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
    #[serde(default = "default_ns")]
    namespace: String,
    #[serde(default)]
    alias: Option<String>,
    #[serde(default = "default_ver")]
    version: String,
    #[serde(default)]
    description: String,
}

fn default_ns() -> String {
    "local".into()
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
    #[serde(default)]
    layers: Vec<LayerRef>,
    edges: Option<Vec<RouteEdge>>,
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
    #[serde(default, alias = "reasoning_effort")]
    reasoning_effort: Option<String>,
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
    #[serde(default)]
    layers: Vec<LayerRef>,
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
    primitives: Vec<String>,
    #[serde(default)]
    alias: Option<String>,
    entrypoint: Option<RawEntrypoint>,
    inputs: Option<Vec<IoEntry>>,
    outputs: Option<Vec<IoEntry>>,
    index: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    layers: Vec<LayerRef>,
    #[serde(default, rename = "ref")]
    agent_file: String,
    #[serde(default = "default_main")]
    mount_branch: String,
    #[serde(default)]
    backend_override: Option<String>,
    #[serde(default)]
    model_override: Option<String>,
    #[serde(default, alias = "reasoning_effort")]
    reasoning_effort: Option<String>,
    #[serde(default, alias = "session_mode")]
    session_mode: Option<SessionMode>,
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
    #[serde(default, alias = "reasoningEffort")]
    reasoning_effort: Option<String>,
    #[serde(default, alias = "sessionMode")]
    session_mode: Option<SessionMode>,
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

pub trait LayerResolver {
    fn resolve(&self, name: &str, version: &str) -> Result<Layer>;
}

#[derive(Debug, Clone, Deserialize)]
struct LayerRef {
    name: String,
    version: String,
    digest: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawEntrypoint {
    AgentFile(String),
    Command(Vec<String>),
}

struct Compilation<'a> {
    version: &'a str,
    require_exact_model: bool,
    resolver: Option<&'a dyn LayerResolver>,
    layers: BTreeMap<String, Layer>,
    images: Vec<BoundImage>,
    blobs: BTreeMap<String, (ArtifactRef, Vec<u8>)>,
}

pub fn compile_package(
    pkg_dir: &Path,
    backend_override: Option<&str>,
    model_override: Option<&str>,
) -> Result<CompiledPackage> {
    compile_package_with_effort(pkg_dir, backend_override, model_override, None)
}

pub fn compile_package_with_effort(
    pkg_dir: &Path,
    backend_override: Option<&str>,
    model_override: Option<&str>,
    reasoning_effort_override: Option<&str>,
) -> Result<CompiledPackage> {
    compile_package_with_layers(
        pkg_dir,
        backend_override,
        model_override,
        reasoning_effort_override,
        None,
    )
}

pub fn compile_package_with_layers(
    pkg_dir: &Path,
    backend_override: Option<&str>,
    model_override: Option<&str>,
    reasoning_effort_override: Option<&str>,
    resolver: Option<&dyn LayerResolver>,
) -> Result<CompiledPackage> {
    let manifest_path = safe_join(pkg_dir, "genome.yaml")?;
    let raw_yaml = fs::read_to_string(&manifest_path)
        .map_err(|e| Error::invalid(format!("missing genome.yaml in {:?}: {e}", pkg_dir)))?;
    let doc_val = parse_yaml_doc(&raw_yaml)?;
    let mut doc: RawGenomeDoc = serde_json::from_value(doc_val)
        .map_err(|e| Error::invalid(format!("genome.yaml schema error: {e}")))?;
    if doc.api_version != "agentgenome.io/v1" || doc.kind != "Genome" {
        return Err(Error::invalid(
            "genome.yaml must declare apiVersion: agentgenome.io/v1 and kind: Genome",
        ));
    }
    ensure_nonempty_tests_dir(pkg_dir)?;

    // A script-only package has no LLM runtime to pin or override.
    let scripts_only = doc
        .spec
        .nodes
        .iter()
        .flat_map(|node| &node.workers)
        .flat_map(|worker| &worker.agents)
        .all(|agent| matches!(agent.entrypoint, Some(RawEntrypoint::Command(_))));
    let (backend_override, model_override, reasoning_effort_override) = if scripts_only {
        doc.spec.runtime = RawRuntime::default();
        (Some("script"), None, None)
    } else {
        (backend_override, model_override, reasoning_effort_override)
    };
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
    let raw_rt_effort = doc
        .spec
        .runtime
        .reasoning_effort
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
    let pinned_effort = raw_rt_effort;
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
    let clean_e_ovr = reasoning_effort_override
        .map(str::trim)
        .filter(|s| !s.is_empty());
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
        if let (Some(pe), Some(oe)) = (pinned_effort, clean_e_ovr)
            && pe != oe
        {
            return Err(Error::invalid(format!(
                "package pins exact reasoningEffort `{pe}` (`requireExactModel: true`); cannot override with `{oe}`"
            )));
        }
    }

    let has_pinned_runtime = pinned_backend.is_some()
        || pinned_model.is_some()
        || pinned_effort.is_some()
        || require_exact_model;

    let backend = clean_b_ovr.or(pinned_backend).unwrap_or("qoder").to_owned();
    let resolved_model: Option<String> = clean_m_ovr.or(pinned_model).map(str::to_owned);
    let resolved_effort: Option<String> = clean_e_ovr.or(pinned_effort).map(str::to_owned);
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

    let mut build = Compilation {
        version: &doc.metadata.version,
        require_exact_model,
        resolver,
        layers: BTreeMap::new(),
        images: Vec::new(),
        blobs: BTreeMap::new(),
    };
    let mut nodes = Vec::with_capacity(doc.spec.nodes.len());
    for mut rn in doc.spec.nodes {
        for worker in &mut rn.workers {
            worker.layers.splice(..0, doc.spec.layers.iter().cloned());
        }
        nodes.push(compile_node(
            pkg_dir,
            rn,
            &backend,
            resolved_model.as_deref(),
            resolved_effort.as_deref(),
            &run_inputs,
            &node_outputs,
            doc.spec.edges.as_deref().unwrap_or_default(),
            &mut build,
        )?);
    }

    let graph = GraphDefinition {
        name: doc.metadata.name.as_str().to_owned(),
        alias: clean_alias(doc.metadata.alias),
        description: doc.metadata.description.as_str().to_owned(),
        quota: doc.spec.quota.into(),
        max_parallel_pods: doc.spec.max_parallel_pods,
        output_bindings,
        images: build.images,
        layers: build.layers,
        edges: doc
            .spec
            .edges
            .unwrap_or_else(|| RouteEdge::from_dependencies(&nodes)),
        nodes,
    };
    graph.validate()?;

    let blobs = build.blobs.into_values().collect();
    Ok(CompiledPackage {
        name: doc.metadata.name,
        namespace: doc.metadata.namespace,
        version: doc.metadata.version,
        description: doc.metadata.description,
        backend,
        model: resolved_model.unwrap_or_default(),
        reasoning_effort: resolved_effort,
        has_pinned_runtime,
        require_exact_model,
        declared_inputs: doc.spec.io.inputs,
        graph,
        blobs,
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
    default_effort: Option<&str>,
    run_inputs: &BTreeSet<&str>,
    node_outputs: &BTreeMap<String, BTreeSet<String>>,
    edges: &[RouteEdge],
    build: &mut Compilation<'_>,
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
            if !rn.dependencies.contains(&nid)
                && !edges
                    .iter()
                    .any(|edge| edge.from.contains(&nid) && edge.to.contains(&rn.id))
            {
                return Err(Error::invalid(format!(
                    "node `{}` binds fromNode `{nid}` without a dependency or incoming route",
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

    let mut verifier_ref: Option<ArtifactRef> = None;
    if let Some(ref vpath) = rn.contract.verifier {
        let full = safe_join(pkg_dir, vpath)?;
        let bytes = fs::read(&full).map_err(|e| {
            Error::invalid(format!("node `{}` verifier `{vpath}` missing: {e}", rn.id))
        })?;
        if let Ok(txt) = std::str::from_utf8(&bytes) {
            check_no_host_paths(vpath, txt)?;
        }
        verifier_ref = Some(register_blob(bytes, &mut build.blobs));
    }

    let join_rule = parse_join_rule(&rn.join_rule)?;
    let mut workers = Vec::with_capacity(rn.workers.len());
    for rw in rn.workers {
        workers.push(compile_worker(
            pkg_dir,
            rw,
            default_backend,
            default_model,
            default_effort,
            build,
            &rn.id,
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
            verifier_ref,
        },
        start_gate: rn.start_gate.map(|prompt| HumanGateSpec { prompt }),
        workers,
        join_rule,
    })
}

impl Compilation<'_> {
    fn resolve_layers(&mut self, refs: &[LayerRef]) -> Result<Vec<String>> {
        let mut stack = Vec::new();

        for r in refs {
            sandbox_path(&r.name)?;
            sandbox_path(&r.version)?;
            if r.name.contains('/') || r.version.contains('/') {
                return Err(Error::invalid("invalid layer name or version"));
            }
            let layer = match self
                .layers
                .values()
                .find(|l| l.name == r.name && l.version == r.version)
            {
                Some(cached) => cached,
                None => {
                    let resolver = self
                        .resolver
                        .ok_or_else(|| Error::invalid("layers require a LayerResolver"))?;
                    let l = resolver.resolve(&r.name, &r.version)?;
                    if l.name != r.name || l.version != r.version {
                        return Err(Error::invalid("resolver returned wrong layer identity"));
                    }
                    if self.layers.contains_key(&l.digest) {
                        return Err(Error::invalid("inconsistent manifests for layer digest"));
                    }
                    self.layers.entry(l.digest.clone()).or_insert(l)
                }
            };
            if r.digest.as_ref().is_some_and(|d| d != &layer.digest) {
                return Err(Error::invalid("layer digest mismatch"));
            }
            if stack.contains(&layer.digest) {
                continue;
            }
            stack.push(layer.digest.clone());
        }
        Ok(stack)
    }
}

fn validate_schemas(
    root: &Path,
    image: &AgentImage,
    layers: &BTreeMap<String, Layer>,
) -> Result<()> {
    for schema in image
        .inputs
        .iter()
        .chain(&image.outputs)
        .filter_map(|io| io.schema.as_deref())
    {
        sandbox_path(schema)?;
        if image.layers.iter().any(|id| {
            layers
                .get(id)
                .is_some_and(|layer| layer.resources.contains_key(schema))
        }) {
            continue;
        }
        let path = root.join(schema);
        if !path.is_file() || !path.canonicalize()?.starts_with(root.canonicalize()?) {
            return Err(Error::invalid(format!("unresolved IO schema: {schema}")));
        }
    }
    Ok(())
}

fn legacy_io(paths: &[String], direction: &str, reserved: &[IoEntry]) -> Vec<IoEntry> {
    paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let format = match Path::new(path).extension().and_then(|e| e.to_str()) {
                Some("json") => "json",
                Some("csv") => "csv",
                Some("md") => "markdown",
                _ => "binary",
            };
            let mut key = format!("{direction}_{index}");
            while reserved.iter().any(|io| io.key == key) {
                key.push('_');
            }
            IoEntry {
                key,
                path: path.clone(),
                format: format.into(),
                schema: None,
                required: true,
            }
        })
        .collect()
}

fn normalize_io_path(path: &mut String) -> Result<()> {
    validate_rel_path(path)?;
    if path.split('/').any(|part| part == ".") {
        *path = path
            .split('/')
            .filter(|part| *part != ".")
            .collect::<Vec<_>>()
            .join("/");
    }
    sandbox_path(path)
}

fn compile_worker(
    pkg_dir: &Path,
    rw: RawWorker,
    default_backend: &str,
    default_model: Option<&str>,
    default_effort: Option<&str>,
    build: &mut Compilation<'_>,
    node_id: &str,
) -> Result<WorkerTemplate> {
    let mut mounts = BTreeMap::new();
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
        let art = register_blob(bytes, &mut build.blobs);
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
    for mut ab in rw.agents {
        let mut refs = rw.layers.clone();
        refs.append(&mut ab.layers);
        let layers = build.resolve_layers(&refs)?;
        let mut inputs = ab.inputs.take();
        let mut outputs = ab.outputs.take();
        for item in inputs.iter_mut().chain(&mut outputs).flatten() {
            normalize_io_path(&mut item.path)?;
        }
        let index = ab.index.take();
        let tags = std::mem::take(&mut ab.tags);
        let (agent, entry) = match ab.entrypoint.take() {
            Some(RawEntrypoint::Command(command)) => {
                if command.is_empty() || command[0].trim().is_empty() {
                    return Err(Error::invalid(
                        "script entrypoint command must not be empty",
                    ));
                }
                if !ab.agent_file.is_empty() {
                    return Err(Error::invalid(
                        "script entrypoint and agent ref are mutually exclusive",
                    ));
                }
                for key in &ab.primitives {
                    let allowed_pod_prim =
                        matches!(key.as_str(), "mention" | "query_memory" | "put_memory");
                    let allowed_sop = key
                        .strip_prefix("invoke_sop:")
                        .is_some_and(super::entities::valid_sop_name);
                    if !(allowed_pod_prim || allowed_sop) || !perms.allowed_tools.contains(key) {
                        return Err(Error::invalid(
                            "Script primitives require explicit worker permission (`mention`, `query_memory`, `put_memory`, or `invoke_sop:<package>`)",
                        ));
                    }
                }
                let ins = inputs.as_deref().unwrap_or_default();
                let outs = outputs.as_deref().unwrap_or_default();
                let agent = AgentTemplate {
                    agent_ref: format!("agent:{}", ab.name),
                    name: ab.name,
                    alias: clean_alias(ab.alias),
                    role: "script".into(),
                    backend_ref: "script".into(),
                    model: None,
                    reasoning_effort: None,
                    session_mode: SessionMode::Stateless,
                    instructions: String::new(),
                    mount_branch: ab.mount_branch,
                    host_tools: Vec::new(),
                    granted_tools: ab.primitives,
                    write_paths: outs
                        .iter()
                        .filter(|o| o.path != "$stdout")
                        .map(|o| o.path.clone())
                        .collect(),
                    io_inputs: ins.iter().map(|i| i.path.clone()).collect(),
                    io_outputs: outs.iter().map(|o| o.path.clone()).collect(),
                };
                (agent, EntrySpec::Script { command })
            }
            ep => {
                if let Some(RawEntrypoint::AgentFile(md)) = ep {
                    let trimmed = md.trim();
                    if trimmed.is_empty() || !trimmed.ends_with(".md") {
                        return Err(Error::invalid(
                            "string entrypoint must point to a `.md` agent file; use `[cmd, ...]` for scripts",
                        ));
                    }
                    if !ab.agent_file.is_empty() && ab.agent_file != trimmed {
                        return Err(Error::invalid("conflicting entrypoint and ref"));
                    }
                    ab.agent_file = trimmed.to_owned();
                }
                if !ab.primitives.is_empty() {
                    return Err(Error::invalid("LLM primitives belong to agent frontmatter"));
                }
                if ab.agent_file.trim().is_empty() {
                    return Err(Error::invalid(format!(
                        "worker `{}` agent `{}` must declare `entrypoint` or `ref`",
                        rw.id, ab.name
                    )));
                }
                let mut agent = compile_agent_binding(
                    pkg_dir,
                    &rw.id,
                    ab,
                    default_backend,
                    default_model,
                    default_effort,
                    &perms,
                    &routing,
                )?;
                for path in agent.io_inputs.iter_mut().chain(&mut agent.io_outputs) {
                    normalize_io_path(path)?;
                }
                for (binding, paths) in [
                    (&inputs, &mut agent.io_inputs),
                    (&outputs, &mut agent.io_outputs),
                ] {
                    if let Some(items) = binding {
                        if !paths.is_empty() && items.iter().map(|io| &io.path).ne(paths.iter()) {
                            return Err(Error::invalid(
                                "binding IO conflicts with agent frontmatter",
                            ));
                        }
                        *paths = items.iter().map(|io| io.path.clone()).collect();
                    }
                }
                let entry = EntrySpec::Llm {
                    instructions: register_blob(
                        agent.instructions.as_bytes().to_vec(),
                        &mut build.blobs,
                    ),
                    runtime: Some(RuntimeSpec {
                        backend: agent.backend_ref.clone(),
                        model: agent.model.clone(),
                        reasoning_effort: agent.reasoning_effort.clone(),
                        require_exact_model: build.require_exact_model,
                    }),
                };
                (agent, entry)
            }
        };
        let inputs = inputs.unwrap_or_else(|| {
            legacy_io(
                &agent.io_inputs,
                "in",
                outputs.as_deref().unwrap_or_default(),
            )
        });
        let outputs = outputs.unwrap_or_else(|| legacy_io(&agent.io_outputs, "out", &inputs));
        let mut image = AgentImage {
            digest: String::new(),
            name: agent.name.clone(),
            version: build.version.into(),
            index,
            tags,
            summary: rw.goal.clone(),
            inputs,
            outputs,
            entry,
            layers,
        };
        validate_schemas(pkg_dir, &image, &build.layers)?;
        image.digest = image.content_digest()?;
        build.images.push(BoundImage {
            node: node_id.into(),
            worker: rw.id.clone(),
            image,
        });
        agents.push(agent);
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

#[allow(clippy::too_many_arguments)]
fn compile_agent_binding(
    pkg_dir: &Path,
    worker_id: &str,
    ab: RawAgentBinding,
    default_backend: &str,
    default_model: Option<&str>,
    default_effort: Option<&str>,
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
        reasoning_effort: clean_alias(ab.reasoning_effort)
            .or_else(|| clean_alias(fm.reasoning_effort))
            .or_else(|| default_effort.map(str::to_owned)),
        session_mode: ab.session_mode.or(fm.session_mode).unwrap_or_default(),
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

pub(crate) fn register_blob(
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

#[cfg(test)]
mod image_tests {
    use super::*;
    use serde_json::{Value, json};

    fn script() -> Value {
        json!({
            "name":"clean", "entrypoint":["python3","clean.py"],
            "inputs":[{"key":"source","path":"inputs/input.csv","format":"csv"}],
            "outputs":[{"key":"result","path":"$stdout","format":"json"}]
        })
    }

    fn compile(
        agent: Value,
        layers: Value,
        resolver: Option<&dyn LayerResolver>,
    ) -> Result<CompiledPackage> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("tests"))?;
        fs::write(dir.path().join("tests/smoke"), "sample")?;
        fs::write(dir.path().join("local.json"), "{}")?;
        fs::write(
            dir.path().join("clean.md"),
            "---\nname: clean\nrole: writer\nio:\n  inputs: [state.json]\n  outputs: [state.json]\n---\nProcess in place",
        )?;
        #[cfg(unix)]
        let outside = tempfile::NamedTempFile::new()?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape.json"))?;
        let doc = json!({
            "apiVersion":"agentgenome.io/v1","kind":"Genome","metadata":{"name":"test"},
            "spec":{"nodes":[{"id":"step","workers":[{"id":"w","goal":"clean",
                "quota":{"maxDepth":2},"layers":layers,"agents":[agent]}]}]}
        });
        fs::write(dir.path().join("genome.yaml"), doc.to_string())?;
        compile_package_with_layers(dir.path(), None, None, None, resolver)
    }

    #[test]
    fn script_compiles_without_model() -> Result<()> {
        let pkg = compile(script(), json!([]), None)?;
        let agent = &pkg.graph.nodes[0].workers[0].agents[0];
        assert_eq!(agent.backend_ref, "script");
        assert!(agent.model.is_none());
        let image = &pkg.graph.images[0].image;
        assert!(image.outputs[0].required);
        assert!(
            matches!(&image.entry, EntrySpec::Script{command} if command == &["python3","clean.py"])
        );
        assert_eq!(
            image.digest,
            compile(script(), json!([]), None)?.graph.images[0]
                .image
                .digest
        );
        let mut bad = script();
        bad["entrypoint"] = json!([]);
        assert!(compile(bad, json!([]), None).is_err());
        let mut md_entry = json!({"name":"clean","entrypoint":"clean.md"});
        assert!(compile(md_entry.clone(), json!([]), None).is_ok());
        md_entry["entrypoint"] = json!("clean.py");
        assert!(compile(md_entry, json!([]), None).is_err());
        Ok(())
    }

    #[test]
    fn io_paths_keys_and_schemas() -> Result<()> {
        for path in ["../escape", "/etc/passwd", "a/../z", "C:\\root", "", "."] {
            let mut bad = script();
            bad["outputs"][0]["path"] = json!(path);
            assert!(compile(bad, json!([]), None).is_err(), "{path}");
        }
        let mut duplicate = script();
        duplicate["outputs"] =
            json!([duplicate["outputs"][0], {"key":"result","path":"b","format":"binary"}]);
        assert!(compile(duplicate, json!([]), None).is_err());
        for schema in ["missing.json", "../escape.json", "escape.json", "/outside"] {
            let mut bad = script();
            bad["outputs"][0]["schema"] = json!(schema);
            assert!(compile(bad, json!([]), None).is_err(), "{schema}");
        }
        let mut good = script();
        good["outputs"][0]["schema"] = json!("local.json");
        compile(good, json!([]), None)?;
        Ok(())
    }

    #[test]
    fn yaml_script_flow_needs_no_llm_or_legacy_dependencies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("tests"))?;
        fs::write(dir.path().join("tests/smoke"), "sample")?;
        fs::write(
            dir.path().join("genome.yaml"),
            r#"apiVersion: agentgenome.io/v1
kind: Genome
metadata: {name: flow}
spec:
  runtime: {requireExactModel: true}
  edges:
    - from: [extract]
      to: [check]
      when: 200
    - from: [check]
      to: [extract]
      when: 300
      maxRounds: 2
  nodes:
    - id: extract
      contract: {requiredOutputs: [report]}
      workers:
        - id: first
          goal: extract
          quota: {maxDepth: 2}
          agents:
            - name: producer
              entrypoint: [echo, ok]
              outputs: [{key: report, path: "$stdout", format: markdown}]
    - id: check
      inputs:
        data: {fromNode: extract, key: report}
      workers:
        - id: second
          goal: check
          quota: {maxDepth: 2}
          agents:
            - name: verifier
              entrypoint: [cat, data]
"#,
        )?;
        let pkg = compile_package(dir.path(), None, None)?;
        assert_eq!(pkg.backend, "script");
        assert!(!pkg.require_exact_model);
        assert_eq!(pkg.graph.edges[1].max_rounds, Some(2));
        assert_eq!(pkg.graph.images.len(), 2);
        let mut graph = pkg.graph;
        graph.edges[0].max_rounds = Some(1);
        graph.validate()?;
        // Both arcs capped, but the data dependency would require check to run before extract.
        graph.nodes[1]
            .contract
            .required_outputs
            .insert("feedback".into());
        graph.nodes[0].inputs.insert(
            "review".into(),
            InputSource::NodeOutput {
                node_id: "check".into(),
                key: "feedback".into(),
            },
        );
        graph.edges[1].when = Some(crate::core::protocol::entities::BriefStatus::Ok);
        assert!(graph.validate().is_err());
        Ok(())
    }

    #[test]
    fn legacy_paths_layer_writes_and_llm_binding() -> Result<()> {
        for path in ["./out/file.json", "out/./file.json"] {
            let mut agent = script();
            agent["outputs"][0]["path"] = json!(path);
            let pkg = compile(agent, json!([]), None)?;
            assert_eq!(pkg.graph.images[0].image.outputs[0].path, "out/file.json");
        }
        let mut bad = script();
        bad["outputs"][0]["path"] = json!("./.genome/layers/base/schema.json");
        assert!(compile(bad, json!([{"name":"base","version":"1"}]), Some(&Registry)).is_err());
        let graph = compile(json!({"name":"clean","ref":"clean.md"}), json!([]), None)?.graph;
        for field in ["model", "instructions", "backend"] {
            let mut changed = graph.clone();
            let t = &mut changed.nodes[0].workers[0].agents[0];
            match field {
                "model" => t.model = Some("other".into()),
                "instructions" => t.instructions.push_str("tampered"),
                _ => t.backend_ref = "script".into(),
            }
            assert!(changed.validate().is_err(), "{field}");
        }
        Ok(())
    }

    #[test]
    fn script_outputs_never_grant_patterns() {
        for path in ["*", "**", "out/**"] {
            let mut agent = script();
            agent["outputs"][0]["path"] = json!(path);
            assert!(compile(agent, json!([]), None).is_err(), "{path}");
        }
    }

    #[test]
    fn old_in_place_io_and_conflicting_binding() -> Result<()> {
        let agent = json!({"name":"clean","ref":"clean.md"});
        let pkg = compile(agent.clone(), json!([]), None)?;
        let image = &pkg.graph.images[0].image;
        assert_eq!(image.inputs[0].path, image.outputs[0].path);
        assert_ne!(image.inputs[0].key, image.outputs[0].key);
        let mut changed = agent;
        changed["outputs"] = json!([{"key":"in_0","path":"state.json","format":"json"}]);
        let compiled = compile(changed.clone(), json!([]), None)?;
        let hybrid = &compiled.graph.images[0].image;
        assert_eq!(hybrid.outputs[0].key, "in_0");
        assert_ne!(hybrid.inputs[0].key, "in_0");
        changed["outputs"] = json!([{"key":"a","path":"other.json","format":"json"}]);
        assert!(compile(changed, json!([]), None).is_err());
        Ok(())
    }

    #[test]
    fn graph_validates_layer_permissions_bindings_and_paths_after_transport() -> Result<()> {
        let pkg = compile(
            script(),
            json!([{"name":"base","version":"1"}]),
            Some(&Registry),
        )?;
        let graph: GraphDefinition = serde_json::from_value(
            serde_json::to_value(pkg.graph).map_err(|e| Error::internal(e.to_string()))?,
        )
        .map_err(|e| Error::internal(e.to_string()))?;
        graph.validate()?;
        let digest = graph.images[0].image.layers[0].clone();
        let mut missing = graph.clone();
        missing.layers.clear();
        assert!(missing.validate().is_err());
        let mut foreign = graph.clone();
        foreign.images[0].worker = "other".into();
        assert!(foreign.validate().is_err());
        for tool in ["expand", "merge", "shell"] {
            let mut invalid = graph.clone();
            let perms = &mut invalid.nodes[0].workers[0].permissions;
            perms.allowed_tools.insert(tool.into());
            let layer = invalid
                .layers
                .get_mut(&digest)
                .ok_or_else(|| Error::invalid("test layer"))?;
            if tool == "shell" {
                layer.requires_shell = true;
            } else {
                layer.required_tools.insert(tool.into());
            }
            assert!(invalid.validate().is_err(), "{tool}");
        }
        let art = graph.layers[&digest].entry.clone();
        for path in [
            "./.genome/layers/base/schema.json",
            ".genome/layers/base/./schema.json",
            ".genome/layers/base",
            "schema.json/sub",
        ] {
            let mut invalid = graph.clone();
            invalid.nodes[0].workers[0]
                .mounts
                .insert(path.into(), art.clone());
            assert!(invalid.validate().is_err(), "{path}");
        }
        let mut nested = graph.clone();
        nested
            .layers
            .get_mut(&digest)
            .ok_or_else(|| Error::invalid("test layer"))?
            .resources
            .insert("schema.json/sub".into(), art);
        assert!(nested.validate().is_err());
        Ok(())
    }

    #[test]
    fn first_input_cannot_come_only_from_a_loop() -> Result<()> {
        use crate::core::protocol::entities::BriefStatus;
        let mut graph = compile(script(), json!([]), None)?.graph;
        graph.nodes[0]
            .contract
            .required_outputs
            .insert("report".into());
        graph.nodes[0].inputs.insert(
            "data".into(),
            InputSource::NodeOutput {
                node_id: "step".into(),
                key: "report".into(),
            },
        );
        graph.edges.push(RouteEdge {
            from: vec!["step".into()],
            to: vec!["step".into()],
            when: Some(BriefStatus::Revise),
            max_rounds: Some(1),
            key_map: BTreeMap::new(),
        });
        assert!(graph.validate().is_err());
        Ok(())
    }

    struct Registry;
    impl LayerResolver for Registry {
        fn resolve(&self, name: &str, version: &str) -> Result<Layer> {
            let entry = register_blob(name.as_bytes().to_vec(), &mut BTreeMap::new());
            Ok(Layer {
                digest: entry.sha256.clone(),
                name: name.into(),
                version: version.into(),
                tags: vec![],
                description: String::new(),
                requires_shell: name == "shell",
                required_tools: if name == "tool" {
                    BTreeSet::from(["Edit".into()])
                } else {
                    BTreeSet::new()
                },
                resources: BTreeMap::from([("schema.json".into(), entry.clone())]),
                entry,
            })
        }
    }

    #[test]
    fn layer_resolution_is_pinned_deduplicated_and_permission_checked() -> Result<()> {
        let layer = json!({"name":"base","version":"1"});
        let mut with_schema = script();
        with_schema["outputs"][0]["schema"] = json!("schema.json");
        let pkg = compile(with_schema, json!([layer, layer]), Some(&Registry))?;
        assert_eq!(pkg.graph.layers.len(), 1);
        assert_eq!(
            pkg.graph.images[0].image.layers,
            vec![format!("{:x}", Sha256::digest(b"base"))]
        );
        assert!(compile(script(), json!([layer]), None).is_err());
        for name in ["shell", "tool"] {
            assert!(
                compile(
                    script(),
                    json!([{"name":name,"version":"1"}]),
                    Some(&Registry)
                )
                .is_err()
            );
        }
        assert!(
            compile(
                script(),
                json!([{"name":"base","version":"1","digest":"bad"}]),
                Some(&Registry)
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn layer_paths_are_scoped_but_io_schemas_must_be_unambiguous() -> Result<()> {
        let layers = json!([{"name":"base","version":"1"},{"name":"other","version":"1"}]);
        let mut graph = compile(script(), layers.clone(), Some(&Registry))?.graph;
        let ids = &graph.images[0].image.layers;
        assert_eq!(ids.len(), 2);
        for id in ids {
            assert_eq!(
                graph.layers[id].resources["schema.json"],
                graph.layers[id].entry
            );
        }
        let mut agent = script();
        agent["outputs"][0]["schema"] = json!("schema.json");
        let err = compile(agent, layers, Some(&Registry)).unwrap_err();
        assert!(err.message.contains("ambiguous IO schema: schema.json"));

        let image = &mut graph.images[0].image;
        image.inputs[0].schema = Some("schema.json".into());
        image.digest = image.content_digest()?;
        let wire = serde_json::to_vec(&graph).map_err(|e| Error::internal(e.to_string()))?;
        let mut received: GraphDefinition =
            serde_json::from_slice(&wire).map_err(|e| Error::internal(e.to_string()))?;
        assert_eq!(received.validate().unwrap_err().message, err.message);

        // 另一层只含同名前缀时，裸路径仍精确命中一层。
        let id = &received.images[0].image.layers[1];
        let other = received
            .layers
            .get_mut(id)
            .ok_or_else(|| Error::invalid("test layer"))?;
        other.resources = BTreeMap::from([("schema.json/sub".into(), other.entry.clone())]);
        received.validate()?;
        received
            .layers
            .get_mut(id)
            .ok_or_else(|| Error::invalid("test layer"))?
            .name = "base".into();
        assert!(received.validate().is_err());
        Ok(())
    }
}
