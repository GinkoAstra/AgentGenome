//! Generic language-agnostic filesystem `LayerResolver`.
//! Resolves declared `spec.layers` from `<pkg_dir>/layers/<name>/` or `<ag_home>/layers/<name>/<version>/`.
use super::*;
use crate::core::protocol::{
    compiler::{LayerResolver, compile_package_with_layers, register_blob},
    image::Layer,
    model::ArtifactRef,
};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeSet;

#[derive(Default, Deserialize)]
struct LayerMetaDoc {
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    entry: String,
    #[serde(default)]
    requires_shell: bool,
    #[serde(default)]
    required_tools: BTreeSet<String>,
}

struct DirLayerResolver<'a> {
    pkg_dir: &'a Path,
    blobs: RefCell<BTreeMap<String, (ArtifactRef, Vec<u8>)>>,
}

impl<'a> DirLayerResolver<'a> {
    fn locate_layer_dir(&self, name: &str, version: &str) -> Result<PathBuf> {
        validate_safe_segment(name, "layer name")?;
        validate_safe_segment(version, "layer version")?;
        let layers_root = self.pkg_dir.join("layers");
        if fs::symlink_metadata(&layers_root).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(Error::invalid("package `layers` cannot be a symlink"));
        }
        let bundled = layers_root.join(name);
        if let Ok(meta) = fs::symlink_metadata(&bundled) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::invalid(format!(
                    "layer `{name}` must be a real directory"
                )));
            }
            let expected = self.pkg_dir.canonicalize()?.join("layers").join(name);
            if bundled.canonicalize()? != expected {
                return Err(Error::invalid("layer path escapes package root"));
            }
            return Ok(bundled);
        }
        if let Some(home) = self
            .pkg_dir
            .parent()
            .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("packages"))
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| super::super::daemon::resolve_home(None).ok())
        {
            let h_layers = home.join("layers");
            let h_named = h_layers.join(name);
            let shared = h_named.join(version);
            for p in [&h_layers, &h_named, &shared] {
                if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err(Error::invalid("shared layer path cannot contain symlinks"));
                }
            }
            if shared.is_dir() {
                let expected = home.canonicalize()?.join("layers").join(name).join(version);
                if shared.canonicalize()? != expected {
                    return Err(Error::invalid("shared layer path escapes home"));
                }
                return Ok(shared);
            }
        }
        Err(Error::not_found(format!(
            "layer `{name}@{version}` (checked `{}`)",
            bundled.display()
        )))
    }
}

fn collect_layer_files(
    root: &Path,
    dir: &Path,
    blobs: &mut BTreeMap<String, (ArtifactRef, Vec<u8>)>,
    resources: &mut BTreeMap<String, ArtifactRef>,
) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::invalid(format!(
            "layer directory `{}` must be a real directory",
            dir.display()
        )));
    }
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        entries.push(item?);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let fname = entry.file_name();
        let Some(fname_str) = fname.to_str() else {
            return Err(Error::invalid("non-UTF-8 filename in layer"));
        };
        if fname_str.starts_with("._") || fname_str == "__pycache__" {
            continue;
        }
        let path = entry.path();
        let ftype = entry.file_type()?;
        if ftype.is_symlink() {
            return Err(Error::invalid(format!(
                "layer cannot contain symlink `{}`",
                path.display()
            )));
        }
        if ftype.is_dir() {
            collect_layer_files(root, &path, blobs, resources)?;
        } else if ftype.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| Error::invalid("layer path escape"))?;
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if rel_posix == "layer.json" {
                continue;
            }
            let art = register_blob(fs::read(&path)?, blobs);
            resources.insert(rel_posix, art);
        }
    }
    Ok(())
}

impl LayerResolver for DirLayerResolver<'_> {
    fn resolve(&self, name: &str, version: &str) -> Result<Layer> {
        let dir = self.locate_layer_dir(name, version)?;
        let meta_path = dir.join("layer.json");
        let meta_doc: LayerMetaDoc = if meta_path.exists() {
            if fs::symlink_metadata(&meta_path)?.file_type().is_symlink() {
                return Err(Error::invalid("layer.json cannot be a symlink"));
            }
            serde_json::from_slice(&fs::read(&meta_path)?)
                .map_err(|e| Error::invalid(format!("invalid layer.json: {e}")))?
        } else {
            LayerMetaDoc {
                description: format!("Layer {name}@{version}"),
                ..Default::default()
            }
        };
        let mut blobs = self.blobs.borrow_mut();
        let mut resources = BTreeMap::new();
        collect_layer_files(&dir, &dir, &mut blobs, &mut resources)?;
        if resources.is_empty() {
            return Err(Error::invalid(format!("layer `{name}@{version}` is empty")));
        }
        let entry = resources
            .get(&meta_doc.entry)
            .cloned()
            .unwrap_or_else(|| register_blob(meta_doc.entry.into_bytes(), &mut blobs));
        let mut layer = Layer {
            name: name.into(),
            version: version.into(),
            digest: String::new(),
            tags: meta_doc.tags,
            description: meta_doc.description,
            entry,
            resources,
            requires_shell: meta_doc.requires_shell,
            required_tools: meta_doc.required_tools,
        };
        let manifest = serde_json::to_vec(&layer).map_err(|e| Error::invalid(e.to_string()))?;
        layer.digest = format!("{:x}", Sha256::digest(manifest));
        Ok(layer)
    }
}

pub(super) fn compile(
    dir: &Path,
    backend: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<CompiledPackage> {
    let resolver = DirLayerResolver {
        pkg_dir: dir,
        blobs: RefCell::default(),
    };
    let mut pkg = compile_package_with_layers(dir, backend, model, effort, Some(&resolver))?;
    pkg.blobs.extend(resolver.blobs.into_inner().into_values());
    Ok(pkg)
}
