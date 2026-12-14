//! Official Core remote HTTP SDK (`CoreClient`) used by `teacher/` and `cli/`.

use crate::core::protocol::entities::{
    DesiredRunState, Node, Run, WorkloadKind, WorkloadPolicy, default_scheduler,
};
use crate::core::protocol::graph::GraphDefinition;
use crate::core::protocol::model::ArtifactRef;
use crate::core::protocol::primitives::DomainEvent;
use crate::core::protocol::{Error, ErrorCode, Result};
use crate::core::server::{ApproveGateRequest, CreateRunRequest, RunDesiredRequest};
use crate::core::tools::{AgentToolCall, AgentToolOutput};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Clone)]
pub struct CoreClient {
    endpoint: String,
    token: String,
    http: reqwest::Client,
}

impl CoreClient {
    pub fn new(
        endpoint: impl Into<String>,
        token: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(timeout)
            .build()
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        Ok(Self {
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            token: token.into(),
            http,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    pub async fn health(&self) -> Result<bool> {
        let resp = self
            .http
            .get(format!("{}/healthz", self.endpoint))
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::BackendUnavailable, e.to_string()))?;
        Ok(resp.status().is_success())
    }

    pub async fn put_artifact(&self, bytes: &[u8], media_type: &str) -> Result<ArtifactRef> {
        let media = if media_type.trim().is_empty() {
            "application/octet-stream"
        } else {
            media_type
        };
        let resp = self
            .http
            .post(format!("{}/v1/artifacts", self.endpoint))
            .header(AUTHORIZATION, self.bearer())
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("x-artifact-media-type", media)
            .body(bytes.to_vec())
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }

    pub async fn get_artifact(&self, reference: &ArtifactRef) -> Result<Vec<u8>> {
        reference.validate()?;
        let resp = self
            .http
            .get(format!(
                "{}/v1/artifacts/{}?size={}",
                self.endpoint, reference.sha256, reference.size
            ))
            .header(AUTHORIZATION, self.bearer())
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        if resp.status().is_success() {
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
            if bytes.len() as u64 != reference.size {
                return Err(Error::internal(format!(
                    "artifact size mismatch for {}",
                    reference.id
                )));
            }
            Ok(bytes.to_vec())
        } else {
            decode_response(resp).await
        }
    }

    pub async fn create_run(
        &self,
        graph: GraphDefinition,
        inputs: BTreeMap<String, ArtifactRef>,
        request_id: &str,
    ) -> Result<Run> {
        self.submit_run(graph, inputs, false, request_id).await
    }

    pub async fn create_draft_run(
        &self,
        graph: GraphDefinition,
        inputs: BTreeMap<String, ArtifactRef>,
        request_id: &str,
    ) -> Result<Run> {
        self.submit_run(graph, inputs, true, request_id).await
    }

    async fn submit_run(
        &self,
        graph: GraphDefinition,
        inputs: BTreeMap<String, ArtifactRef>,
        draft: bool,
        request_id: &str,
    ) -> Result<Run> {
        let req = CreateRunRequest {
            graph,
            inputs,
            draft,
            request_id: request_id.to_string(),
        };
        self.submit_workload(req, WorkloadKind::Run, Default::default())
            .await
    }
    pub async fn submit_workload(
        &self,
        request: CreateRunRequest,
        kind: WorkloadKind,
        policy: WorkloadPolicy,
    ) -> Result<Run> {
        policy.validate()?;
        let path = if kind == WorkloadKind::Daemon {
            "daemons"
        } else {
            "runs"
        };
        let req = crate::core::server::WorkloadRequest {
            request,
            policy,
            scheduler_name: default_scheduler(),
        };
        let resp = self
            .http
            .post(format!("{}/v1/{path}", self.endpoint))
            .header(AUTHORIZATION, self.bearer())
            .json(&req)
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }

    pub async fn set_run_desired(
        &self,
        run_id: &str,
        desired: DesiredRunState,
        expected_revision: u64,
    ) -> Result<Run> {
        self.set_run_desired_with_inputs(run_id, desired, None, expected_revision)
            .await
    }

    pub async fn set_run_desired_with_inputs(
        &self,
        run_id: &str,
        desired: DesiredRunState,
        inputs: Option<BTreeMap<String, ArtifactRef>>,
        expected_revision: u64,
    ) -> Result<Run> {
        let req = RunDesiredRequest {
            desired,
            inputs,
            expected_revision,
        };
        let resp = self
            .http
            .post(format!("{}/v1/runs/{run_id}/desired", self.endpoint))
            .header(AUTHORIZATION, self.bearer())
            .json(&req)
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }

    pub async fn get_run(&self, run_id: &str) -> Result<Run> {
        let resp = self
            .http
            .get(format!("{}/v1/runs/{run_id}", self.endpoint))
            .header(AUTHORIZATION, self.bearer())
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }

    pub async fn list_runs(&self) -> Result<Vec<Run>> {
        self.workloads("runs").await
    }
    pub async fn list_daemons(&self) -> Result<Vec<Run>> {
        self.workloads("daemons").await
    }
    async fn workloads(&self, path: &str) -> Result<Vec<Run>> {
        let resp = self
            .http
            .get(format!("{}/v1/{path}", self.endpoint))
            .header(AUTHORIZATION, self.bearer())
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }

    pub async fn teacher(
        &self,
        run_id: &str,
        message: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        if run_id.is_empty()
            || !run_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(Error::invalid("invalid run_id"));
        }
        let base = format!("{}/v1/runs/{run_id}", self.endpoint);
        let req = match message {
            Some(msg) => self.http.post(format!("{base}/channel")).json(msg),
            None => self.http.get(format!("{base}/brief")),
        };
        let resp = req
            .header(AUTHORIZATION, self.bearer())
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }
    pub async fn get_run_trace(&self, run_id: &str) -> Result<serde_json::Value> {
        let resp = self
            .http
            .get(format!("{}/v1/runs/{run_id}/trace", self.endpoint))
            .header(AUTHORIZATION, self.bearer())
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }

    pub async fn approve_gate(&self, node_id: &str, expected_revision: u64) -> Result<Node> {
        let req = ApproveGateRequest { expected_revision };
        let resp = self
            .http
            .post(format!("{}/v1/nodes/{node_id}/approve", self.endpoint))
            .header(AUTHORIZATION, self.bearer())
            .json(&req)
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }

    pub async fn watch_events(
        &self,
        run_id: Option<&str>,
        after_seq: u64,
    ) -> Result<Vec<DomainEvent>> {
        let mut url = format!("{}/v1/events?after_seq={after_seq}", self.endpoint);
        if let Some(rid) = run_id {
            url.push_str(&format!("&run_id={rid}"));
        }
        let resp = self
            .http
            .get(url)
            .header(AUTHORIZATION, self.bearer())
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }

    pub async fn call_agent_tool(&self, call: &AgentToolCall) -> Result<AgentToolOutput> {
        let resp = self
            .http
            .post(format!("{}/v1/agent/tool", self.endpoint))
            .header(AUTHORIZATION, self.bearer())
            .json(call)
            .send()
            .await
            .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
        decode_response(resp).await
    }
}

async fn decode_response<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
    let ok = resp.status().is_success();
    let text = resp
        .text()
        .await
        .map_err(|e| Error::new(ErrorCode::Io, e.to_string()))?;
    if ok {
        serde_json::from_str(&text).map_err(|e| Error::internal(format!("decode ok body: {e}")))
    } else {
        serde_json::from_str::<Error>(&text).map_or_else(
            |_| Err(Error::internal(format!("remote error: {text}"))),
            Err,
        )
    }
}
