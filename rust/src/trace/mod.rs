//! Subject 5 (Optional): Read-only `Trace` projection (`Run -> Nodes -> Workers -> Agents`)
//! and Live Web Trace UI (`/trace/live`, `/trace/view/runs`, `/trace/view/runs/{id}/trace`).
//! Depends ONLY on `crate::core`.

mod dag_stats;
pub mod live_model;

use crate::core::api::CoreApi;
use crate::core::protocol::entities::{Agent, Node, Run, Worker};
use crate::core::protocol::model::{Actor, ArtifactRef};
use crate::core::protocol::ports::TraceObserver;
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
    pub nodes: Vec<NodeTraceView>,
    pub recent_events: Vec<DomainEvent>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RunsListQuery {
    pub limit: Option<usize>,
}

#[derive(Clone)]
pub struct TraceService {
    api: Arc<CoreApi>,
}

impl TraceService {
    pub fn new(api: Arc<CoreApi>) -> Self {
        Self { api }
    }

    pub fn project_run(&self, run_id: &str) -> Result<RunTraceProjection> {
        let run = self.api.get_run(run_id)?;
        let nodes = self.api.list_nodes(run_id)?;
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
        let recent_events = self.api.watch_events(Some(run_id), 0, 200)?;
        Ok(RunTraceProjection {
            run,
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
