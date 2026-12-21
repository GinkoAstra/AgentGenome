//! Static image and layer manifests. Content travels by artifact reference.
use super::entities::WorkerTemplate;
use super::model::ArtifactRef;
use super::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoEntry {
    pub key: String,
    pub path: String,   // 沙箱相对路径（禁 .. 与宿主绝对路径）或 "$stdout"
    pub format: String, // "json" | "csv" | "markdown" | "binary"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default = "default_true")]
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layer {
    pub digest: String, // SHA256
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub description: String,
    pub entry: ArtifactRef, // 必进上下文的能力说明（md/json/xml 不限）
    #[serde(default)]
    pub resources: BTreeMap<String, ArtifactRef>,
    #[serde(default)]
    pub requires_shell: bool,
    #[serde(default)]
    pub required_tools: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSpec {
    pub backend: String, // qoder | codex | claude | pi
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub require_exact_model: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntrySpec {
    Llm {
        instructions: ArtifactRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime: Option<RuntimeSpec>,
    },
    Script {
        command: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentImage {
    pub digest: String,
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub summary: String,
    #[serde(default)]
    pub inputs: Vec<IoEntry>,
    #[serde(default)]
    pub outputs: Vec<IoEntry>,
    pub entry: EntrySpec,
    #[serde(default)]
    pub layers: Vec<String>, // 有序 Layer digest 栈
}

/// Agent names are unique only inside a worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundImage {
    pub node: String,
    pub worker: String,
    pub image: AgentImage,
}

impl AgentImage {
    /// Hash the ordered manifest with the self-referential digest field empty.
    pub fn content_digest(&self) -> super::Result<String> {
        use sha2::{Digest, Sha256};
        let mut unsigned = self.clone();
        unsigned.digest.clear();
        let bytes =
            serde_json::to_vec(&unsigned).map_err(|e| super::Error::internal(e.to_string()))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
}

pub(super) fn sandbox_path(path: &str) -> Result<()> {
    if path.contains(['\\', ':', '\0'])
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(Error::invalid(format!("invalid sandbox path `{path}`")));
    }
    Ok(())
}

fn overlaps(a: &str, b: &str) -> bool {
    // Path components already collapse interior "." segments but preserve a leading one.
    let a = Path::new(a);
    let b = Path::new(b);
    let a = a.strip_prefix(".").unwrap_or(a);
    let b = b.strip_prefix(".").unwrap_or(b);
    a.starts_with(b) || b.starts_with(a)
}

impl AgentImage {
    /// Recheck serialized images at graph admission, including the worker-specific grants.
    pub(super) fn validate_for(
        &self,
        worker: &WorkerTemplate,
        layers: &BTreeMap<String, Layer>,
    ) -> Result<()> {
        let agent = worker
            .agents
            .iter()
            .find(|a| a.name == self.name)
            .ok_or_else(|| Error::invalid("image targets an unknown agent"))?;
        if self.content_digest()? != self.digest {
            return Err(Error::invalid("image digest mismatch"));
        }
        let mut keys = BTreeSet::new();
        for (list, is_output) in [(&self.inputs, false), (&self.outputs, true)] {
            for io in list {
                if io.key.trim().is_empty() || !keys.insert(&io.key) {
                    return Err(Error::invalid("empty or duplicate IO key"));
                }
                sandbox_path(&io.path)?;
                if let Some(schema) = &io.schema {
                    sandbox_path(schema)?;
                    // schema 按裸路径解析，不能同时指向多个挂载层。
                    if self
                        .layers
                        .iter()
                        .filter_map(|id| layers.get(id))
                        .filter(|layer| layer.resources.contains_key(schema))
                        .count()
                        > 1
                    {
                        return Err(Error::invalid(format!("ambiguous IO schema: {schema}")));
                    }
                }
                if (is_output && overlaps(&io.path, ".genome/layers"))
                    || (io.path == "$stdout" && !is_output)
                    || !matches!(io.format.as_str(), "json" | "csv" | "markdown" | "binary")
                {
                    return Err(Error::invalid("invalid IO format or stream"));
                }
            }
        }
        if self.inputs.iter().map(|io| &io.path).ne(&agent.io_inputs)
            || self.outputs.iter().map(|io| &io.path).ne(&agent.io_outputs)
        {
            return Err(Error::invalid("image and template IO disagree"));
        }
        match &self.entry {
            EntrySpec::Script { command } => {
                if command.first().is_none_or(|s| s.trim().is_empty())
                    || command.iter().any(|s| s.contains('\0'))
                {
                    return Err(Error::invalid("script requires a nonempty command"));
                }
                if agent.backend_ref != "script"
                    || self.outputs.iter().any(|o| o.path.contains('*'))
                    || self
                        .outputs
                        .iter()
                        .filter(|o| o.path != "$stdout")
                        .map(|o| &o.path)
                        .ne(&agent.write_paths)
                {
                    return Err(Error::invalid("script permits only literal output paths"));
                }
            }
            EntrySpec::Llm {
                instructions,
                runtime,
            } => {
                use sha2::{Digest, Sha256};
                instructions.validate()?;
                if agent.backend_ref == "script"
                    || instructions.size != agent.instructions.len() as u64
                    || instructions.sha256
                        != format!("{:x}", Sha256::digest(agent.instructions.as_bytes()))
                    || runtime.as_ref().is_some_and(|r| {
                        r.backend != agent.backend_ref
                            || r.model != agent.model
                            || r.reasoning_effort != agent.reasoning_effort
                    })
                {
                    return Err(Error::invalid("LLM image and template disagree"));
                }
            }
        }
        let perms = &worker.permissions;
        let mut names = BTreeSet::new();
        for id in &self.layers {
            let layer = layers
                .get(id)
                .ok_or_else(|| Error::invalid("missing image layer"))?;
            sandbox_path(&layer.name)?;
            if layer.name.contains('/')
                || !names.insert(&layer.name)
                || &layer.digest != id
                || id.len() != 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err(Error::invalid("invalid layer identity"));
            }
            if (layer.requires_shell && !perms.allow_shell)
                || (layer.required_tools.contains("expand") && !perms.allow_expand)
                || (layer.required_tools.contains("merge") && !perms.allow_merge)
                || (!perms.allowed_tools.contains("*")
                    && !layer.required_tools.is_subset(&perms.allowed_tools))
            {
                return Err(Error::invalid(format!(
                    "layer {} exceeds worker permissions",
                    layer.name
                )));
            }
            layer.entry.validate()?;
            let mut paths: Vec<&str> = Vec::new();
            for (path, art) in &layer.resources {
                sandbox_path(path)?;
                art.validate()?;
                let mounted = format!(".genome/layers/{}/{path}", layer.name);
                if paths.iter().any(|p| overlaps(p, path))
                    || worker
                        .mounts
                        .keys()
                        .any(|p| overlaps(p, path) || overlaps(p, &mounted))
                {
                    return Err(Error::invalid(format!("layer path collision at {path}")));
                }
                paths.push(path);
            }
        }
        Ok(())
    }
}
