//! Content-addressed SHA256 immutable blob persistence implementing `ArtifactStore`.

use crate::core::protocol::model::ArtifactRef;
use crate::core::protocol::ports::ArtifactStore;
use crate::core::protocol::{Error, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct FsArtifactStore {
    root: PathBuf,
}

impl FsArtifactStore {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn blob_path(&self, sha256: &str) -> PathBuf {
        let prefix = &sha256[..2.min(sha256.len())];
        self.root.join(prefix).join(sha256)
    }
}

impl ArtifactStore for FsArtifactStore {
    fn put(&self, data: &[u8], media_type: &str) -> Result<ArtifactRef> {
        if media_type.trim().is_empty() {
            return Err(Error::invalid("media_type must not be empty"));
        }
        let sha256 = format!("{:x}", Sha256::digest(data));
        let path = self.blob_path(&sha256);
        if !path.exists() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(&self.root))?;
            tmp.write_all(data)?;
            tmp.as_file().sync_all()?;
            tmp.persist(&path).map_err(|e| Error::from(e.error))?;
        }
        let reference = ArtifactRef {
            id: format!("sha256:{sha256}"),
            sha256,
            size: data.len() as u64,
            media_type: media_type.to_string(),
        };
        reference.validate()?;
        Ok(reference)
    }

    fn get(&self, reference: &ArtifactRef) -> Result<Vec<u8>> {
        reference.validate()?;
        let path = self.blob_path(&reference.sha256);
        if !path.exists() {
            return Err(Error::not_found(&reference.id));
        }
        let bytes = fs::read(&path)?;
        let actual_sha = format!("{:x}", Sha256::digest(&bytes));
        if actual_sha != reference.sha256 || bytes.len() as u64 != reference.size {
            return Err(Error::internal(format!(
                "artifact integrity mismatch for {}",
                reference.id
            )));
        }
        Ok(bytes)
    }
}
