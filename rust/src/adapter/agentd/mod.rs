//! Node-local runtime. Only the controller connects to the management socket.
mod client;
mod listener;
mod proxy;
mod runtime;
mod server;
mod store;
pub use client::AgentdClient;
pub use runtime::{exec_turn, supervise};
pub use server::serve;

use crate::core::protocol::{
    Error, Result,
    cri::*,
    image::{AgentImage, Layer},
    ports::ArtifactStore,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Serialize, Deserialize)]
enum Rpc {
    Layer(Layer),
    Image(AgentImage),
    Images(AgentdQuery),
    Start(String, Box<ContainerStart>, Option<Box<ContainerStartSpec>>),
    Send(String, ActivationInput),
    Inspect(String),
    OwnsService(String, String, String),
    Ps(AgentdQuery),
    Stop(String, ContainerStop),
    Remove(String),
}

const MAX_RPC: u64 = 4 * 1024 * 1024;
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| Error::invalid(e.to_string()))
}
fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|e| Error::invalid(e.to_string()))
}
fn atomic(path: &Path, bytes: &[u8], readonly: bool) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let dir = path
        .parent()
        .ok_or_else(|| Error::invalid("missing parent"))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    if readonly {
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o444))?;
    }
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| Error::from(e.error))?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Run a scheduler-assigned check as a bounded Script using the same supervisor as user images.
pub(crate) fn one_shot(
    rt: &dyn AgentdRuntime,
    id: &str,
    parent: &str,
    path: &Path,
    workspace: &Path,
    timeout: u64,
) -> Result<Option<String>> {
    use crate::core::protocol::{
        entities::{BriefKind, BriefStatus, ControlBrief},
        image::EntrySpec,
    };
    let mut image = AgentImage {
        digest: String::new(),
        name: "check".into(),
        version: "1".into(),
        index: None,
        tags: vec![],
        summary: "acceptance".into(),
        inputs: vec![],
        outputs: vec![],
        layers: vec![],
        entry: EntrySpec::Script {
            command: vec![
                "python3".into(),
                path.display().to_string(),
                workspace.display().to_string(),
            ],
        },
    };
    image.digest = image.content_digest()?;
    let cid = format!("check-{id}");
    let request = ContainerStart {
        image: rt.put_image(image)?,
        input: ActivationInput {
            seq: 1,
            brief: ControlBrief {
                kind: BriefKind::Dispatch,
                status: BriefStatus::Ready,
                summary: "check".into(),
                checkpoints: vec![],
                action_hint: None,
                refs: vec![],
            },
            artifacts: Default::default(),
        },
        workspace: WorkspaceMount {
            workdir: workspace.display().to_string(),
            volumes: Default::default(),
        },
        relation: RelationSpec {
            parent: parent.to_owned(),
            allowed_targets: vec![],
            upstream: vec![],
            downstream: vec![],
        },
        control: RunControl {
            lifecycle: LifecycleMode::OneShot,
            timeout_secs: Some(timeout),
            env: Default::default(),
        },
    };
    let mut v = match rt.inspect(&cid) {
        Ok(v) => v,
        Err(e) if e.code == crate::ErrorCode::NotFound => rt.start_named(&cid, request, None)?,
        Err(e) => return Err(e),
    };
    while matches!(
        v.sync.state,
        ContainerState::Created | ContainerState::Running
    ) {
        std::thread::sleep(std::time::Duration::from_millis(25));
        v = rt.inspect(&cid)?;
    }
    let exit = v
        .sync
        .last_exit
        .ok_or_else(|| Error::invalid("missing check exit"))?;
    // Keep the check receipt until the controller has durably recorded its candidate.
    Ok(
        (exit.code != 0 || exit.output.brief.status != BriefStatus::Ok)
            .then_some(exit.output.brief.summary),
    )
}
