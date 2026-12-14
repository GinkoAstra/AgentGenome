use super::*;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

#[derive(Clone)]
pub struct AgentdClient {
    socket: PathBuf,
    parent: String,
}
impl AgentdClient {
    pub fn new(home: impl AsRef<Path>, parent: impl Into<String>) -> Self {
        Self {
            socket: home.as_ref().join("agentd.sock"),
            parent: parent.into(),
        }
    }
    fn call<T: serde::de::DeserializeOwned>(&self, rpc: Rpc) -> Result<T> {
        let mut stream = UnixStream::connect(&self.socket)?;
        // A stalled probe must finish before the next controller heartbeat.
        // Mutations can legitimately wait for a long stop grace period.
        let probe = matches!(
            rpc,
            Rpc::Ps(_) | Rpc::Inspect(_) | Rpc::Images(_) | Rpc::OwnsService(..)
        );
        stream.set_read_timeout(Some(Duration::from_secs(if probe { 2 } else { 120 })))?;
        stream.set_write_timeout(Some(Duration::from_secs(if probe { 2 } else { 10 })))?;
        let data = encode(&(&self.parent, rpc))?;
        if data.len() as u64 > MAX_RPC {
            return Err(Error::invalid("agentd request exceeds limit"));
        }
        stream.write_all(&data)?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut bytes = Vec::new();
        stream.take(MAX_RPC + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RPC {
            return Err(Error::invalid("agentd response exceeds limit"));
        }
        decode::<Result<T>>(&bytes)?
    }
}
impl AgentdRuntime for AgentdClient {
    fn put_layer(&self, l: Layer) -> Result<String> {
        self.call(Rpc::Layer(l))
    }
    fn put_image(&self, i: AgentImage) -> Result<String> {
        self.call(Rpc::Image(i))
    }
    fn query_images(&self, q: &AgentdQuery) -> Result<Vec<AgentImage>> {
        self.call(Rpc::Images(q.clone()))
    }
    fn ps(&self, q: &AgentdQuery) -> Result<Vec<AgentContainer>> {
        self.call(Rpc::Ps(q.clone()))
    }
    fn start_named(
        &self,
        id: &str,
        req: ContainerStart,
        context: Option<ContainerStartSpec>,
    ) -> Result<AgentContainer> {
        self.call(Rpc::Start(id.into(), Box::new(req), context.map(Box::new)))
    }
    fn owns_service(&self, id: &str, endpoint: &str, proof: &str) -> Result<Option<String>> {
        self.call(Rpc::OwnsService(id.into(), endpoint.into(), proof.into()))
    }
    fn inspect(&self, id: &str) -> Result<AgentContainer> {
        self.call(Rpc::Inspect(id.into()))
    }
    fn send(&self, id: &str, input: ActivationInput) -> Result<u64> {
        self.call(Rpc::Send(id.into(), input))
    }
    fn stop(&self, id: &str, stop: ContainerStop) -> Result<ContainerExit> {
        self.call(Rpc::Stop(id.into(), stop))
    }
    fn rm(&self, id: &str) -> Result<()> {
        self.call(Rpc::Remove(id.into()))
    }
}
