use super::*;
use std::collections::BTreeSet;

pub(super) struct Store {
    pub root: PathBuf,
    pub artifacts: Arc<dyn ArtifactStore>,
}
pub(super) fn valid_id(s: &str) -> Result<()> {
    if s.is_empty()
        || s.len() > 240
        || s == "."
        || s == ".."
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
    {
        return Err(Error::invalid("invalid container or layer name"));
    }
    Ok(())
}

fn digest(s: &str) -> Result<()> {
    if s.len() != 64
        || !s
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(Error::invalid("expected SHA256"));
    }
    Ok(())
}

/// Never follow symlinks from a worker-controlled directory, including parents.
pub(super) fn safe_path(root: &Path, path: &str, create: bool) -> Result<PathBuf> {
    if path.contains(['\\', ':', '\0']) || path.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return Err(Error::invalid("invalid mounted path"));
    }
    let mut curr = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(p) = parts.next() {
        curr.push(p);
        match fs::symlink_metadata(&curr) {
            Ok(m) if m.is_symlink() || (parts.peek().is_some() && !m.is_dir()) => {
                return Err(Error::invalid("unsafe mount ancestor"));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if create && parts.peek().is_some() {
                    fs::create_dir(&curr)?;
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(curr)
}
impl Store {
    pub fn container(&self, id: &str) -> Result<PathBuf> {
        valid_id(id)?;
        Ok(self.root.join("containers").join(id))
    }
    pub fn layer(&self, id: &str) -> Result<Layer> {
        digest(id)?;
        let layer: Layer = decode(&fs::read(
            self.root.join("layers").join(id).join("layer.json"),
        )?)?;
        if layer.digest != id {
            return Err(Error::invalid("layer identity mismatch"));
        }
        Ok(layer)
    }
    pub fn put_layer(&self, l: Layer) -> Result<String> {
        digest(&l.digest)?;
        valid_id(&l.name)?;
        let dir = self.root.join("layers").join(&l.digest);
        if dir.exists() {
            if self.layer(&l.digest)? != l {
                return Err(Error::invalid("different layer at same digest"));
            }
            return Ok(l.digest);
        }
        let tmp = tempfile::tempdir_in(self.root.join("layers"))?;
        atomic(
            &tmp.path().join("entry"),
            &self.artifacts.get(&l.entry)?,
            true,
        )?;
        let resources = tmp.path().join("resources");
        fs::create_dir(&resources)?;
        for (path, reference) in &l.resources {
            let out = safe_path(&resources, path, true)?;
            atomic(&out, &self.artifacts.get(reference)?, true)?;
        }
        atomic(&tmp.path().join("layer.json"), &encode(&l)?, true)?;
        fs::rename(tmp.path(), dir)?;
        Ok(l.digest)
    }
    pub fn put_image(&self, im: AgentImage) -> Result<String> {
        let id = im.content_digest()?;
        if id != im.digest {
            return Err(Error::invalid("image digest mismatch"));
        }
        let mut names = BTreeSet::new();
        for d in &im.layers {
            if !names.insert(self.layer(d)?.name) {
                return Err(Error::invalid("duplicate layer"));
            }
        }
        let mut keys = BTreeSet::new();
        for io in im.inputs.iter().chain(&im.outputs) {
            if io.key.trim().is_empty()
                || !keys.insert(&io.key)
                || !matches!(io.format.as_str(), "json" | "csv" | "markdown" | "binary")
            {
                return Err(Error::invalid("invalid image IO"));
            }
            if io.path.contains(['\\', ':', '\0'])
                || io.path.split('/').any(|p| matches!(p, "" | "." | ".."))
            {
                return Err(Error::invalid("invalid image path"));
            }
        }
        if im.inputs.iter().any(|i| i.path == "$stdout")
            || im
                .outputs
                .iter()
                .any(|o| Path::new(&o.path).starts_with(".genome/layers") || o.path == ".genome")
        {
            return Err(Error::invalid("invalid stream or layer output"));
        }
        atomic(
            &self.root.join(format!("images/{id}.json")),
            &encode(&im)?,
            true,
        )?;
        Ok(id)
    }
    pub fn image(&self, id: &str) -> Result<AgentImage> {
        digest(id)?;
        let image: AgentImage = decode(&fs::read(self.root.join(format!("images/{id}.json")))?)?;
        if image.digest != id || image.content_digest()? != id {
            return Err(Error::invalid("corrupt image"));
        }
        Ok(image)
    }
    pub fn images(&self, q: &AgentdQuery) -> Result<Vec<AgentImage>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.root.join("images"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                let im = self.image(path.file_stem().and_then(|s| s.to_str()).unwrap_or(""))?;
                if q.index_prefix
                    .as_ref()
                    .is_none_or(|p| im.index.as_ref().is_some_and(|i| i.starts_with(p)))
                    && q.tags.iter().all(|t| im.tags.contains(t))
                {
                    out.push(im);
                }
            }
        }
        out.sort_by(|a, b| a.digest.cmp(&b.digest));
        Ok(out)
    }
}
