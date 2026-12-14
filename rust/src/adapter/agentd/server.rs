use super::runtime::Manager;
use super::store::Store;
use super::*;
use std::io::{Read, Write};
use std::os::unix::{
    fs::{FileTypeExt, PermissionsExt},
    net::{UnixListener, UnixStream},
};
use std::time::Duration;

pub fn serve(home: &Path, artifacts: Arc<dyn ArtifactStore>) -> Result<()> {
    let root = home.join("agentd");
    fs::create_dir_all(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let lock = fs::File::create(root.join("daemon.lock"))?;
    lock.try_lock()
        .map_err(|_| Error::invalid("agentd already running"))?;
    for sub in ["layers", "images", "containers"] {
        fs::create_dir_all(root.join(sub))?;
    }
    let path = home.join("agentd.sock");
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket() || UnixStream::connect(&path).is_ok() {
            return Err(Error::invalid("agentd socket occupied"));
        }
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let manager = Manager::open(Store { root, artifacts })?;
    for incoming in listener.incoming() {
        let stream = incoming?;
        let m = manager.clone();
        std::thread::spawn(move || {
            if let Err(e) = handle(stream, &m) {
                eprintln!("agentd: {e}");
            }
        });
    }
    Ok(())
}

fn handle(mut stream: UnixStream, m: &Arc<Manager>) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut bytes = Vec::new();
    (&stream).take(MAX_RPC + 1).read_to_end(&mut bytes)?;
    let res = if bytes.len() as u64 > MAX_RPC {
        Err(Error::invalid("request exceeds limit"))
    } else {
        decode::<(String, Rpc)>(&bytes).and_then(|(parent, rpc)| dispatch(m, &parent, rpc))
    };
    stream.write_all(&encode(&res)?)?;
    Ok(())
}

fn dispatch(m: &Arc<Manager>, parent: &str, rpc: Rpc) -> Result<serde_json::Value> {
    fn value<T: Serialize>(v: T) -> Result<serde_json::Value> {
        serde_json::to_value(v).map_err(|e| Error::internal(e.to_string()))
    }
    match rpc {
        Rpc::Layer(l) => value(m.store.put_layer(l)?),
        Rpc::Image(i) => value(m.store.put_image(i)?),
        Rpc::Images(q) => value(m.store.images(&q)?),
        Rpc::Start(id, req, context) => value(m.start(parent, id, *req, context.map(|s| *s))?),
        Rpc::Send(id, input) => value(m.send(parent, &id, input)?),
        Rpc::Stop(id, stop) => value(m.stop(parent, &id, stop)?),
        Rpc::Remove(id) => {
            m.remove(parent, &id)?;
            value(())
        }
        Rpc::OwnsService(id, url, proof) => value(m.owns_service(&id, &url, &proof)),
        Rpc::Inspect(id) => value(m.inspect(&id)?),
        Rpc::Ps(q) => value(m.ps(&q)?),
    }
}
