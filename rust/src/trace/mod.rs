//! Subject 5 (Optional): Read-only `Trace` projection (`Run -> Nodes -> Workers -> Agents`)
//! and Live Web Trace UI (`/trace/live`, `/trace/view/runs`, `/trace/view/runs/{id}/trace`).
//! Depends ONLY on `crate::core`.

mod dag_stats;
pub mod live_model;

use crate::core::api::CoreApi;
use crate::core::protocol::entities::{Agent, Node, Run, Worker};
use crate::core::protocol::model::{Actor, ArtifactRef};
use crate::core::protocol::ports::{ArtifactStore, TraceObserver};
use crate::core::protocol::primitives::{DomainEvent, MemoryQuery};
use crate::core::protocol::{Error, Result};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use live_model::{
    LiveEnvelope, LiveMetrics, LiveRunsPayload, LiveTracePayload, build_live_metrics_with_mounts,
    summarize_run,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerTraceNode {
    pub worker: Worker,
    pub agents: Vec<Agent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeTraceView {
    pub node: Node,
    pub workers: Vec<WorkerTraceNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTraceProjection {
    pub run: Run,
    #[serde(default)]
    pub children: Vec<live_model::LiveRunSummary>,
    #[serde(default)]
    pub pending_gates: Vec<GateNotice>,
    pub nodes: Vec<NodeTraceView>,
    pub recent_events: Vec<DomainEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateNotice {
    pub run_id: String,
    pub node_id: String,
    pub revision: u64,
    pub prompt: String,
}

fn pending_gates(run: &Run, nodes: &[Node]) -> Vec<GateNotice> {
    use crate::core::protocol::entities::{BriefStatus, DesiredRunState};
    if run.status.phase.is_terminal() || run.spec.desired != DesiredRunState::Running {
        return vec![];
    }
    nodes
        .iter()
        .filter(|n| CoreApi::gate_ready(run, n, nodes))
        .filter_map(|n| {
            let prompt = n
                .status
                .brief
                .as_ref()
                .filter(|b| b.status == BriefStatus::Blocked)
                .map(|b| b.summary.clone())
                .or_else(|| n.spec.start_gate.as_ref().map(|g| g.prompt.clone()))?;
            Some(GateNotice {
                run_id: run.meta.id.clone(),
                node_id: n.meta.id.clone(),
                revision: n.meta.revision,
                prompt,
            })
        })
        .collect()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RunsListQuery {
    pub limit: Option<usize>,
}

#[derive(Clone)]
pub struct TraceService {
    api: Arc<CoreApi>,
    data: Option<(PathBuf, Arc<dyn ArtifactStore>)>,
}

impl TraceService {
    pub fn new(api: Arc<CoreApi>) -> Self {
        Self { api, data: None }
    }
    pub fn with_data(mut self, dir: PathBuf, store: Arc<dyn ArtifactStore>) -> Self {
        self.data = Some((dir, store));
        self
    }

    pub fn project_run(&self, run_id: &str) -> Result<RunTraceProjection> {
        let run = self.api.get_run(run_id)?;
        let nodes = self.api.list_nodes(run_id)?;
        let mut pending_gates = pending_gates(&run, &nodes);
        let mut children = vec![];
        let mut tree: BTreeMap<String, Vec<Run>> = BTreeMap::new();
        for child in self.api.list_runs(usize::MAX)? {
            if let Some(id) = &child.spec.parent_run_id {
                tree.entry(id.clone()).or_default().push(child);
            }
        }
        let mut queue = vec![run_id.to_owned()];
        while let Some(id) = queue.pop() {
            for child in tree.remove(&id).unwrap_or_default() {
                let ns = self.api.list_nodes(&child.meta.id)?;
                pending_gates.extend(self::pending_gates(&child, &ns));
                queue.push(child.meta.id.clone());
                children.push(summarize_run(&child, &ns));
            }
        }
        let workers = self.api.list_workers_by_run(run_id)?;
        let mut by_node: BTreeMap<String, Vec<Worker>> = BTreeMap::new();
        for w in workers {
            by_node
                .entry(w.spec.node_id.as_str().to_owned())
                .or_default()
                .push(w);
        }
        let mut node_views = Vec::with_capacity(nodes.len());
        for node in nodes {
            let ws = by_node.remove(&node.meta.id).unwrap_or_default();
            let mut w_views = Vec::with_capacity(ws.len());
            for w in ws {
                let agents = self.api.list_agents_by_worker(&w.meta.id)?;
                w_views.push(WorkerTraceNode { worker: w, agents });
            }
            node_views.push(NodeTraceView {
                node,
                workers: w_views,
            });
        }
        let recent_events = self.api.recent_run_events(run_id, 200)?;
        Ok(RunTraceProjection {
            run,
            children,
            pending_gates,
            nodes: node_views,
            recent_events,
        })
    }

    pub fn live_metrics(&self, run_id: &str) -> Result<LiveMetrics> {
        let proj = self.project_run(run_id)?;
        let memories = self.api.query_memory(&MemoryQuery {
            run_id: run_id.to_owned(),
            node_id: None,
            worker_id: None,
            tag: None,
            keyword: None,
            limit: 100,
        })?;
        let previews = self.load_mount_previews(&proj);
        Ok(build_live_metrics_with_mounts(&proj, &memories, &previews))
    }

    fn load_mount_previews(&self, proj: &RunTraceProjection) -> BTreeMap<String, String> {
        let actor = Actor::publisher("trace-ro");
        let mut refs: BTreeMap<&str, &ArtifactRef> = BTreeMap::new();
        for nv in &proj.nodes {
            if let Some(ref vref) = nv.node.spec.contract.verifier_ref {
                refs.insert(vref.id.as_str(), vref);
            }
            for tpl in &nv.node.spec.root_workers {
                for art in tpl.mounts.values() {
                    refs.insert(art.id.as_str(), art);
                }
            }
            for wn in &nv.workers {
                for art in wn.worker.spec.mounts.values() {
                    refs.insert(art.id.as_str(), art);
                }
                for ag in &wn.agents {
                    for tr in &ag.status.turns {
                        refs.insert(tr.input_ref.id.as_str(), &tr.input_ref);
                        if let Some(ref ev_ref) = tr.events_ref {
                            refs.insert(ev_ref.id.as_str(), ev_ref);
                        }
                    }
                }
            }
        }
        let mut out = BTreeMap::new();
        for (id, art) in refs {
            if art.size > 65_536 {
                continue;
            }
            if let Ok(bytes) = self.api.get_artifact(&actor, art)
                && let Ok(txt) = std::str::from_utf8(&bytes)
            {
                let clipped: String = txt.chars().take(6000).collect();
                out.insert(id.to_owned(), clipped);
            }
        }
        out
    }

    pub fn list_live_runs(&self, limit: usize) -> Result<LiveRunsPayload> {
        let runs = self.api.list_runs(limit.clamp(1, 200))?;
        let mut items = Vec::with_capacity(runs.len());
        for r in runs {
            let nodes = self.api.list_nodes(&r.meta.id)?;
            items.push(summarize_run(&r, &nodes));
        }
        Ok(LiveRunsPayload { runs: items })
    }

    pub fn web_routes(self: Arc<Self>) -> Router {
        Router::new()
            .route("/trace", get(live_html))
            .route("/trace/", get(live_html))
            .route("/trace/live", get(live_html))
            .route("/trace/live.css", get(live_css))
            .route("/trace/live.mjs", get(live_mjs))
            .route("/trace/view/runs", get(view_runs))
            .route("/trace/view/agents/{id}/events", get(view_events))
            .route("/trace/view/nodes/{id}/body", get(view_body))
            .route("/trace/view/runs/{run_id}", get(view_run_projection))
            .route("/trace/view/runs/{run_id}/trace", get(view_run_live_trace))
            .with_state(self)
    }
}

impl TraceObserver for TraceService {
    fn run_projection_json(&self, run_id: &str) -> Result<String> {
        let proj = self.project_run(run_id)?;
        serde_json::to_string(&proj).map_err(|e| Error::internal(e.to_string()))
    }
}

fn csp_asset(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
        ],
        body,
    )
        .into_response()
}

async fn live_html() -> Response {
    csp_asset("text/html; charset=utf-8", include_str!("assets/live.html"))
}

async fn live_css() -> Response {
    csp_asset("text/css; charset=utf-8", include_str!("assets/live.css"))
}

async fn live_mjs() -> Response {
    csp_asset(
        "text/javascript; charset=utf-8",
        include_str!("assets/live.mjs"),
    )
}

async fn view_runs(
    State(svc): State<Arc<TraceService>>,
    Query(q): Query<RunsListQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50);
    let res = tokio::task::spawn_blocking(move || svc.list_live_runs(limit)).await;
    match res {
        Ok(Ok(payload)) => Json(LiveEnvelope {
            ok: true,
            result: payload,
        })
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::from_u16(err.code.http_status())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(err),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(Error::internal(e.to_string())),
        )
            .into_response(),
    }
}

async fn view_run_projection(
    State(svc): State<Arc<TraceService>>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || svc.project_run(&run_id)).await;
    match res {
        Ok(Ok(proj)) => Json(proj).into_response(),
        Ok(Err(err)) => (
            StatusCode::from_u16(err.code.http_status()).unwrap_or(StatusCode::NOT_FOUND),
            Json(err),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(Error::internal(e.to_string())),
        )
            .into_response(),
    }
}

async fn view_run_live_trace(
    State(svc): State<Arc<TraceService>>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    let res = tokio::task::spawn_blocking(move || svc.live_metrics(&run_id)).await;
    match res {
        Ok(Ok(metrics)) => Json(LiveEnvelope {
            ok: true,
            result: LiveTracePayload { metrics },
        })
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::from_u16(err.code.http_status()).unwrap_or(StatusCode::NOT_FOUND),
            Json(err),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(Error::internal(e.to_string())),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct CursorQuery {
    #[serde(default)]
    cursor: u64,
}
#[derive(Deserialize)]
struct BodyQuery {
    key: String,
    version: Option<String>,
}

#[cfg(any(not(target_os = "linux"), test))]
fn matches_event_file(path: &std::path::Path, meta: &std::fs::Metadata) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let sym = std::fs::symlink_metadata(path)?;
    Ok(!sym.file_type().is_symlink()
        && meta.is_file()
        && sym.dev() == meta.dev()
        && sym.ino() == meta.ino())
}

impl TraceService {
    fn events(&self, id: &str, cursor: u64) -> Result<serde_json::Value> {
        use std::os::unix::fs::OpenOptionsExt;
        if id.is_empty()
            || matches!(id, "." | "..")
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.:".contains(&c))
        {
            return Err(Error::invalid("invalid agent id"));
        }
        let agent = self.api.get_agent(id)?;
        let (root, store) = self
            .data
            .as_ref()
            .ok_or_else(|| Error::not_found("data plane"))?;
        let path = root.join("agentd/containers").join(id).join("events.jsonl");
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => {
                let meta = file.metadata()?;
                #[cfg(target_os = "linux")]
                let valid = {
                    use std::os::fd::AsRawFd;
                    meta.is_file()
                        && std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?
                            == path
                };
                #[cfg(not(target_os = "linux"))]
                let valid = matches_event_file(&path, &meta)?;
                if !valid {
                    return Err(Error::invalid("invalid events file"));
                }
                event_page(file, meta.len(), cursor, "live")
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let events = agent
                    .status
                    .sync
                    .as_ref()
                    .and_then(|s| s.last_exit.as_ref())
                    .and_then(|exit| exit.metrics.events_ref.as_ref())
                    .ok_or_else(|| Error::not_found("events"))?;
                event_page(
                    std::io::Cursor::new(store.get(events)?),
                    events.size,
                    cursor,
                    "archive",
                )
            }
            Err(e) => Err(e.into()),
        }
    }
    fn body(&self, id: &str, key: &str, version: Option<&str>) -> Result<serde_json::Value> {
        let (_, store) = self
            .data
            .as_ref()
            .ok_or_else(|| Error::not_found("data plane"))?;
        let node = self.api.get_node(id)?;
        let projection = self.project_run(&node.spec.run_id)?;
        if let Some(view) = projection.nodes.iter().find(|n| n.node.meta.id == id)
            && let Some(brief) = live_model::current_brief(view)
            && let Some(art) = live_model::resolve_ref(&projection, view, brief, key)
            && version.is_none_or(|v| v == art.sha256)
        {
            let text = String::from_utf8(store.get(&art)?)
                .map_err(|_| Error::invalid("not a text artifact"))?;
            return Ok(serde_json::json!({"text":text}));
        }
        Err(Error::not_found("brief reference"))
    }
}

fn event_page(
    mut f: impl Read + Seek,
    len: u64,
    cursor: u64,
    source: &str,
) -> Result<serde_json::Value> {
    if cursor > len {
        return Err(Error::invalid("cursor beyond end of log"));
    }
    f.seek(SeekFrom::Start(cursor))?;
    let mut buf = Vec::new();
    f.take((len - cursor).min(65536)).read_to_end(&mut buf)?;
    if let Err(e) = std::str::from_utf8(&buf) {
        if e.error_len().is_some() {
            return Err(Error::invalid("invalid event cursor"));
        }
        buf.truncate(e.valid_up_to());
    }
    let text = String::from_utf8(buf).map_err(|_| Error::invalid("invalid event stream"))?;
    Ok(serde_json::json!({"next":cursor+text.len() as u64,"text":text,"source":source}))
}

async fn read_data(read: impl FnOnce() -> Result<serde_json::Value> + Send + 'static) -> Response {
    let result = tokio::task::spawn_blocking(read)
        .await
        .map_err(|e| Error::internal(e.to_string()))
        .and_then(|r| r);
    let (status, body) = match result {
        Ok(v) => (StatusCode::OK, serde_json::json!({"ok":true,"result":v})),
        Err(e) => (
            StatusCode::from_u16(e.code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            serde_json::json!({"ok":false,"message":e.message}),
        ),
    };
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}
async fn view_events(
    State(svc): State<Arc<TraceService>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<CursorQuery>,
) -> Response {
    read_data(move || svc.events(&id, q.cursor)).await
}
async fn view_body(
    State(svc): State<Arc<TraceService>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<BodyQuery>,
) -> Response {
    read_data(move || svc.body(&id, &q.key, q.version.as_deref())).await
}

#[cfg(test)]
mod tests {
    use super::matches_event_file;
    use std::fs;

    #[test]
    fn event_metadata_rejects_replaced_paths_and_directories() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("events.jsonl");
        let file = fs::File::create(&path)?;
        let meta = file.metadata()?;
        assert!(matches_event_file(&path, &meta)?);

        let moved = dir.path().join("original");
        fs::rename(&path, &moved)?;
        std::os::unix::fs::symlink(&moved, &path)?;
        assert!(!matches_event_file(&path, &meta)?);

        let replacement = dir.path().join("replacement");
        fs::write(&replacement, b"")?;
        fs::rename(&replacement, &path)?;
        assert!(!matches_event_file(&path, &meta)?);
        assert!(!matches_event_file(dir.path(), &dir.path().metadata()?)?);
        Ok(())
    }
}
