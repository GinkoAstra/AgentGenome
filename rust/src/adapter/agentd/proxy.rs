//! Only registered data endpoints and allowed control tools are reachable.
use super::runtime::Manager;
use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::{Path as Param, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use std::{io::Write, net::TcpListener, time::Duration};

pub(super) fn bind(root: &Path) -> Result<TcpListener> {
    let file = root.join("proxy.port");
    let port = if file.exists() {
        decode::<u16>(&fs::read(&file)?)?
    } else {
        0
    };
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    listener.set_nonblocking(true)?;
    atomic(&file, &encode(&listener.local_addr()?.port())?, false)?;
    Ok(listener)
}

pub(super) fn serve(listener: TcpListener, m: Arc<Manager>) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| Error::internal(e.to_string()))?;
    let app = Router::new()
        .route("/v1/agent/tool", post(control))
        .route("/v1/service/verify-teacher", post(verify_teacher))
        .route("/v1/data/{target}", post(data))
        .with_state((m, client));
    let listener = {
        let _guard = rt.enter();
        tokio::net::TcpListener::from_std(listener)?
    };
    std::thread::spawn(move || {
        if let Err(e) = rt.block_on(async { axum::serve(listener, app).await }) {
            eprintln!("agentd sidecar: {e}");
        }
    });
    Ok(())
}

type Proxy = (Arc<Manager>, reqwest::Client);

async fn verify_teacher(State((m, _)): State<Proxy>, headers: HeaderMap) -> StatusCode {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let proof = headers
        .get("x-agentgenome-teacher")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if m.verify_teacher(token, proof) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::FORBIDDEN
    }
}

async fn control(State(proxy): State<Proxy>, headers: HeaderMap, body: Bytes) -> Response {
    forward(proxy, headers, None, body).await
}

async fn data(
    State(proxy): State<Proxy>,
    Param(target): Param<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward(proxy, headers, Some(target), body).await
}

async fn forward(
    (m, http): Proxy,
    headers: HeaderMap,
    data: Option<String>,
    body: Bytes,
) -> Response {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let Some(r) = m.by_token(token) else {
        let _ = audit(&m.store.root, "unknown", "denied", false);
        return StatusCode::FORBIDDEN.into_response();
    };
    let allowed = &r.req.relation.allowed_targets;
    let mut waiting = false;
    let (target, route) = if let Some(name) = data {
        // Only the scheduler supplies the service binding. Never accept a URL from the body.
        let url = allowed
            .iter()
            .filter_map(|v| v.split_once('='))
            .find(|(key, _)| *key == name && !name.is_empty())
            .map(|(_, u)| u.to_owned());
        (name, url.map(|u| (u, None)))
    } else {
        let doc = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
        let tool = doc["tool"].as_str().unwrap_or("");
        let key = if tool == "invoke_sop" {
            waiting = doc["wait"] == true;
            format!("invoke_sop:{}", doc["package"].as_str().unwrap_or(""))
        } else {
            tool.into()
        };
        let route = r.context.as_ref().and_then(|ctx| {
            if tool.is_empty()
                || !allowed.contains(&key)
                || (waiting && r.view.lifecycle == LifecycleMode::OneShot)
            {
                return None;
            }
            let endpoint = ctx.tool_endpoint.as_deref()?;
            Some((
                format!("{}/v1/agent/tool", endpoint.trim_end_matches('/')),
                Some(ctx.tool_token.clone()?),
            ))
        });
        (key, route)
    };
    // Managed routes are pinned to a local service. Never fall through to
    // another server reusing the port after the provider has stopped.
    let route = if let Some((url, None)) = &route
        && r.req.control.env.contains_key("AG_MANAGED_SERVICES")
    {
        let manager = m.clone();
        let service = target.clone();
        let endpoint = url.clone();
        // Use the same numeric address for dialing and ownership checks, even
        // on hosts where localhost resolves to both IPv4 and IPv6.
        tokio::task::spawn_blocking(move || {
            if !manager.serves(&service, &endpoint) {
                return None;
            }
            let addr =
                crate::core::protocol::entities::WorkloadPolicy::service_address(&endpoint).ok()?;
            let mut url = reqwest::Url::parse(&endpoint).ok()?;
            url.set_ip_host(addr.ip()).ok()?;
            Some((url.to_string(), None))
        })
        .await
        .unwrap_or(None)
    } else {
        route
    };
    let route = route.filter(|(url, _)| url.starts_with("http://") || url.starts_with("https://"));
    if audit(
        &m.store.root,
        &r.view.container_id,
        &target,
        route.is_some(),
    )
    .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let Some((url, auth)) = route else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let mut request = http
        .post(url)
        .header("content-type", "application/json")
        .body(body);
    if let Some(credential) = auth {
        // Never forward caller-provided sequence headers. The live container owns this fact.
        request = request
            .bearer_auth(credential)
            .header("x-agent-input-seq", r.view.sync.input_seq);
    }
    match request.send().await {
        Ok(resp) => {
            let status = resp.status();
            if waiting && status.is_success() && m.acknowledge_wait(&r).is_err() {
                return StatusCode::CONFLICT.into_response();
            }
            match resp.bytes().await {
                Ok(bytes) => {
                    (status, [("content-type", "application/json")], bytes).into_response()
                }
                Err(_) => StatusCode::BAD_GATEWAY.into_response(),
            }
        }
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

fn audit(root: &Path, id: &str, target: &str, allowed: bool) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("audit.jsonl"))?;
    let mut line = encode(
        &serde_json::json!({"time":chrono::Utc::now().timestamp_millis(),"container":id,"target":target.chars().take(256).collect::<String>(),"allowed":allowed}),
    )?;
    line.push(b'\n');
    file.write_all(&line)?;
    Ok(())
}
