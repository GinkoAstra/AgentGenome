//! Supply the embedded toolkit only when a package explicitly requests it.
use super::*;
use crate::core::protocol::{
    compiler::{LayerResolver, compile_package_with_layers, register_blob},
    image::Layer,
    model::ArtifactRef,
};
use sha2::{Digest, Sha256};
use std::cell::RefCell;

const FILES: &[(&str, &[u8], &str)] = &[
    (
        "adapters.py",
        include_bytes!("../../../../examples/agent-hub/layers/hub-toolkit/adapters.py"),
        "3da4c5cc0318a53279eb3cf3d4f2f9b9fde623f8bcdbd7c42923b3b7844b9888",
    ),
    (
        "cli.py",
        include_bytes!("../../../../examples/agent-hub/layers/hub-toolkit/cli.py"),
        "f9855c01d7e389d76c1860f03ec1594ac126cb818c60a6a0e570b16fbcfb04e3",
    ),
    (
        "materialize.py",
        include_bytes!("../../../../examples/agent-hub/layers/hub-toolkit/materialize.py"),
        "110d01803aeb059d25e696a7b6de9661be552b13fbeaa5dba396a5e3f09ec32b",
    ),
    (
        "matrix.py",
        include_bytes!("../../../../examples/agent-hub/layers/hub-toolkit/matrix.py"),
        "7796b29846c88fed78db0f532319ecd6cee656e79af156315a4023ad960c3370",
    ),
    (
        "store.py",
        include_bytes!("../../../../examples/agent-hub/layers/hub-toolkit/store.py"),
        "2f49c2e2a21a7a297026b2331516a37dbed3f82ae6a11df9f78e1c43c21e1e3e",
    ),
];

#[derive(Default)]
struct Toolkit(RefCell<BTreeMap<String, (ArtifactRef, Vec<u8>)>>);
impl LayerResolver for Toolkit {
    fn resolve(&self, name: &str, version: &str) -> Result<Layer> {
        if (name, version) != ("hub-toolkit", "1") {
            return Err(Error::invalid("unknown local layer"));
        }
        let mut blobs = self.0.borrow_mut();
        let mut resources = BTreeMap::new();
        for (file, bytes, expected) in FILES {
            let art = register_blob(bytes.to_vec(), &mut blobs);
            if art.sha256 != *expected {
                return Err(Error::invalid(format!(
                    "hub-toolkit resource mismatch: {file}"
                )));
            }
            resources.insert(file.to_string(), art);
        }
        let mut layer = Layer {
            name: name.into(),
            version: version.into(),
            digest: String::new(),
            tags: vec!["system".into()],
            description: "Pinned single-client agent-manager toolkit".into(),
            entry: register_blob(
                b"Use store.Paths(isolated_home) and one explicit target.".to_vec(),
                &mut blobs,
            ),
            resources,
            requires_shell: false,
            required_tools: Default::default(),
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
    let resolver = Toolkit::default();
    let mut pkg = compile_package_with_layers(dir, backend, model, effort, Some(&resolver))?;
    pkg.blobs.extend(resolver.0.into_inner().into_values());
    Ok(pkg)
}
