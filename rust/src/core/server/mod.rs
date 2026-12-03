//! Loopback HTTP/JSON server hosting `CoreApi`, `AgentToolGateway`, and decoupled
//! `Scheduler` + `PodController` watch loops. Zero direct dependency on outer satellites.

use crate::core::api::CoreApi;
use crate::core::controller::PodController;
use crate::core::protocol::entities::DesiredRunState;
use crate::core::protocol::graph::GraphDefinition;
use crate::core::protocol::model::{Actor, ArtifactRef};
use crate::core::protocol::ports::TraceObserver;
use crate::core::protocol::primitives::MemoryQuery;
use crate::core::protocol::{Error, Result};
use crate::core::scheduler::Scheduler;
use crate::core::tools::{AgentToolCall, AgentToolGateway};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{
    HeaderMap, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Notify;

#[derive(Clone)]
pub struct ServerState {
    pub api: Arc<CoreApi>,
    pub tools: Arc<AgentToolGateway>,
    pub publisher_token: String,
    pub trace: Option<Arc<dyn TraceObserver>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRunRequest {
    pub graph: GraphDefinition,
    #[serde(default)]
    pub inputs: BTreeMap<String, ArtifactRef>,
    #[serde(default)]
    pub draft: bool,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadArtifactRequest {
    pub media_type: String,
    pub content_base64: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DownloadArtifactQuery {
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunDesiredRequest {
    pub desired: DesiredRunState,
    #[serde(default)]
    pub inputs: Option<BTreeMap<String, ArtifactRef>>,
    pub expected_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveGateRequest {
    pub expected_revision: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EventsQuery {
    pub run_id: Option<String>,
    pub after_seq: Option<u64>,
    pub limit: Option<usize>,
}

pub struct RunningServer {
    pub endpoint: String,
    stop: Arc<Notify>,
}

impl RunningServer {
    pub fn shutdown(&self) {
        self.stop.notify_waiters();
    }
}

pub async fn bind_listener(bind_addr: SocketAddr) -> Result<(TcpListener, String)> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local = listener.local_addr()?;
    Ok((listener, format!("http://{local}")))
}

pub async fn start_server(
    bind_addr: SocketAddr,
    state: ServerState,
    scheduler: Arc<Scheduler>,
    controller: Arc<PodController>,
    extra_routes: Option<Router>,
) -> Result<RunningServer> {
    let (listener, endpoint) = bind_listener(bind_addr).await?;
    start_server_with_listener(
        listener,
        endpoint,
        state,
        scheduler,
        controller,
        extra_routes,
    )
    .await
}

pub async fn start_server_with_listener(
    listener: TcpListener,
    endpoint: String,
    state: ServerState,
    scheduler: Arc<Scheduler>,
    controller: Arc<PodController>,
    extra_routes: Option<Router>,
) -> Result<RunningServer> {
    let stop = Arc::new(Notify::new());

    let sched_stop = Arc::clone(&stop);
    tokio::spawn(async move {
        scheduler.run_watch_loop(sched_stop).await;
    });

    let ctrl_stop = Arc::clone(&stop);
    let ctrl_api = Arc::clone(&state.api);
    tokio::spawn(async move {
        run_controller_loop(ctrl_api, controller, ctrl_stop).await;
    });

    let app = build_router(state, extra_routes);
    let srv_stop = Arc::clone(&stop);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                srv_stop.notified().await;
            })
            .await;
    });

    Ok(RunningServer { endpoint, stop })
}

async fn run_controller_loop(api: Arc<CoreApi>, controller: Arc<PodController>, stop: Arc<Notify>) {
    let mut rx = api.subscribe();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.notified() => break,
            msg = rx.recv() => {
                match msg {
                    Ok(ev) => {
                        let c = Arc::clone(&controller);
                        let rid = ev.run_id;
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = c.reconcile_run(&rid);
                        }).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        reconcile_active_runs(&api, &controller).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = tick.tick() => {
                reconcile_active_runs(&api, &controller).await;
            }
        }
    }
}

async fn reconcile_active_runs(api: &Arc<CoreApi>, controller: &Arc<PodController>) {
    let a = Arc::clone(api);
    let c = Arc::clone(controller);
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(runs) = a.list_runs(100) {
            for r in runs {
                if !r.status.phase.is_terminal() {
                    let _ = c.reconcile_run(&r.meta.id);
                }
            }
        }
    })
    .await;
}

const MAX_HTTP_BODY_BYTES: usize = 256 * 1024 * 1024;

pub fn build_router(state: ServerState, extra_routes: Option<Router>) -> Router {
    let core_routes = Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/artifacts", post(upload_artifact))
        .route("/v1/artifacts/{sha256}", get(download_artifact))
        .route("/v1/runs", post(create_run).get(list_runs))
        .route("/v1/runs/{run_id}", get(get_run))
        .route("/v1/runs/{run_id}/desired", post(set_run_desired))
        .route("/v1/runs/{run_id}/trace", get(get_run_trace))
        .route("/v1/nodes/{node_id}/approve", post(approve_gate))
        .route("/v1/events", get(list_events))
        .route("/v1/memory", get(query_memory))
        .route("/v1/agent/tool", post(agent_tool))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .with_state(state);
    match extra_routes {
        Some(extra) => core_routes.merge(extra),
        None => core_routes,
    }
}

fn auth_actor(headers: &HeaderMap, expected_pub: &str) -> Result<Actor> {
    let raw = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    let token = raw.strip_prefix("Bearer ").unwrap_or(raw).trim();
    if token.is_empty() {
        return Err(Error::unauthorized("missing bearer token"));
    }
    if token == expected_pub {
        return Ok(Actor::publisher("publisher"));
    }
    if let Some(rest) = token.strip_prefix("agent|") {
        let parts: Vec<&str> = rest.splitn(3, '|').collect();
        if parts.len() == 3 && parts.iter().all(|p| !p.is_empty()) {
            return Ok(Actor::agent(parts[0], parts[1], parts[2]));
        }
    }
    Err(Error::unauthorized("invalid bearer token"))
}

fn into_resp<T: Serialize>(res: Result<T>) -> Response {
    match res {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(err) => {
            let code = StatusCode::from_u16(err.code.http_status())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (code, Json(err)).into_response()
        }
    }
}

async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({ "ok": true }))
}

async fn upload_artifact(
    State(st): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match auth_actor(&headers, &st.publisher_token) {
        Ok(a) => a,
        Err(e) => return into_resp::<ArtifactRef>(Err(e)),
    };
    let explicit_media = headers
        .get("x-artifact-media-type")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .trim()
        .to_owned();
    let is_json_envelope = explicit_media.is_none()
        && content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json");
    let res = tokio::task::spawn_blocking(move || {
        if let Some(media) = explicit_media {
            st.api.put_artifact(&actor, &body, &media)
        } else if is_json_envelope {
            let req: UploadArtifactRequest = serde_json::from_slice(&body)
                .map_err(|e| Error::invalid(format!("invalid artifact upload JSON: {e}")))?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&req.content_base64)
                .map_err(|e| Error::invalid(format!("invalid base64: {e}")))?;
            st.api.put_artifact(&actor, &bytes, &req.media_type)
        } else {
            let media = if content_type.is_empty() {
                "application/octet-stream"
            } else {
                content_type.as_str()
            };
            st.api.put_artifact(&actor, &body, media)
        }
    })
    .await
    .map_err(|e| Error::internal(e.to_string()))
    .and_then(|r| r);
    into_resp(res)
}

async fn download_artifact(
    State(st): State<ServerState>,
    headers: HeaderMap,
    AxumPath(raw_sha): AxumPath<String>,
    Query(q): Query<DownloadArtifactQuery>,
) -> Response {
    let actor = match auth_actor(&headers, &st.publisher_token) {
        Ok(a) => a,
        Err(e) => return into_resp::<String>(Err(e)),
    };
    let hex = raw_sha
        .strip_prefix("sha256:")
        .unwrap_or(raw_sha.as_str())
        .to_owned();
    let reference = ArtifactRef {
        id: format!("sha256:{hex}"),
        sha256: hex,
        size: q.size,
        media_type: "application/octet-stream".into(),
    };
    let res = tokio::task::spawn_blocking(move || st.api.get_artifact(&actor, &reference))
        .await
        .map_err(|e| Error::internal(e.to_string()))
        .and_then(|r| r);
    match res {
        Ok(bytes) => (
            StatusCode::OK,
            [("content-type", "application/octet-stream")],
            bytes,
        )
            .into_response(),
        Err(e) => into_resp::<String>(Err(e)),
    }
}

async fn create_run(
    State(st): State<ServerState>,
    headers: HeaderMap,
    Json(req): Json<CreateRunRequest>,
) -> Response {
    let actor = match auth_actor(&headers, &st.publisher_token) {
        Ok(a) => a,
        Err(e) => return into_resp::<crate::core::protocol::entities::Run>(Err(e)),
    };
    let desired = if req.draft {
        DesiredRunState::Draft
    } else {
        DesiredRunState::Running
    };
    let res = tokio::task::spawn_blocking(move || {
        st.api
            .create_run_with_desired(&actor, req.graph, req.inputs, desired, &req.request_id)
    })
    .await
    .map_err(|e| Error::internal(e.to_string()))
    .and_then(|r| r);
    into_resp(res)
}

async fn list_runs(State(st): State<ServerState>, headers: HeaderMap) -> Response {
    if let Err(e) = auth_actor(&headers, &st.publisher_token) {
        return into_resp::<Vec<crate::core::protocol::entities::Run>>(Err(e));
    }
    let res = tokio::task::spawn_blocking(move || st.api.list_runs(100))
        .await
        .map_err(|e| Error::internal(e.to_string()))
        .and_then(|r| r);
    into_resp(res)
}

async fn get_run(
    State(st): State<ServerState>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    if let Err(e) = auth_actor(&headers, &st.publisher_token) {
        return into_resp::<crate::core::protocol::entities::Run>(Err(e));
    }
    let res = tokio::task::spawn_blocking(move || st.api.get_run(&run_id))
        .await
        .map_err(|e| Error::internal(e.to_string()))
        .and_then(|r| r);
    into_resp(res)
}

async fn set_run_desired(
    State(st): State<ServerState>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Json(req): Json<RunDesiredRequest>,
) -> Response {
    let actor = match auth_actor(&headers, &st.publisher_token) {
        Ok(a) => a,
        Err(e) => return into_resp::<crate::core::protocol::entities::Run>(Err(e)),
    };
    let res = tokio::task::spawn_blocking(move || {
        st.api.set_run_desired_with_inputs(
            &actor,
            &run_id,
            req.desired,
            req.inputs,
            req.expected_revision,
        )
    })
    .await
    .map_err(|e| Error::internal(e.to_string()))
    .and_then(|r| r);
    into_resp(res)
}

async fn approve_gate(
    State(st): State<ServerState>,
    headers: HeaderMap,
    AxumPath(node_id): AxumPath<String>,
    Json(req): Json<ApproveGateRequest>,
) -> Response {
    let actor = match auth_actor(&headers, &st.publisher_token) {
        Ok(a) => a,
        Err(e) => return into_resp::<crate::core::protocol::entities::Node>(Err(e)),
    };
    let res = tokio::task::spawn_blocking(move || {
        st.api
            .approve_node_gate(&actor, &node_id, req.expected_revision)
    })
    .await
    .map_err(|e| Error::internal(e.to_string()))
    .and_then(|r| r);
    into_resp(res)
}

async fn list_events(
    State(st): State<ServerState>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Response {
    if let Err(e) = auth_actor(&headers, &st.publisher_token) {
        return into_resp::<Vec<crate::core::protocol::primitives::DomainEvent>>(Err(e));
    }
    let res = tokio::task::spawn_blocking(move || {
        st.api.watch_events(
            q.run_id.as_deref(),
            q.after_seq.unwrap_or(0),
            q.limit.unwrap_or(100),
        )
    })
    .await
    .map_err(|e| Error::internal(e.to_string()))
    .and_then(|r| r);
    into_resp(res)
}

async fn query_memory(
    State(st): State<ServerState>,
    headers: HeaderMap,
    Query(q): Query<MemoryQuery>,
) -> Response {
    if let Err(e) = auth_actor(&headers, &st.publisher_token) {
        return into_resp::<Vec<crate::core::protocol::primitives::MemoryEntry>>(Err(e));
    }
    let res = tokio::task::spawn_blocking(move || st.api.query_memory(&q))
        .await
        .map_err(|e| Error::internal(e.to_string()))
        .and_then(|r| r);
    into_resp(res)
}

async fn agent_tool(
    State(st): State<ServerState>,
    headers: HeaderMap,
    Json(call): Json<AgentToolCall>,
) -> Response {
    let actor = match auth_actor(&headers, &st.publisher_token) {
        Ok(a) => a,
        Err(e) => return into_resp::<crate::core::tools::AgentToolOutput>(Err(e)),
    };
    let res = tokio::task::spawn_blocking(move || st.tools.execute(&actor, call))
        .await
        .map_err(|e| Error::internal(e.to_string()))
        .and_then(|r| r);
    into_resp(res)
}

async fn get_run_trace(
    State(st): State<ServerState>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    if let Err(e) = auth_actor(&headers, &st.publisher_token) {
        return into_resp::<String>(Err(e));
    }
    let Some(trace) = st.trace else {
        return into_resp::<String>(Err(Error::not_found("trace observer not attached")));
    };
    let res = tokio::task::spawn_blocking(move || trace.run_projection_json(&run_id))
        .await
        .map_err(|e| Error::internal(e.to_string()))
        .and_then(|r| r);
    match res {
        Ok(raw) => (StatusCode::OK, [("content-type", "application/json")], raw).into_response(),
        Err(e) => into_resp::<String>(Err(e)),
    }
}
