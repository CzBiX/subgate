use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{CONTENT_TYPE, HOST, USER_AGENT};
use axum::http::{HeaderMap, HeaderValue, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use url::Url;

use crate::config::Config;
use crate::error::AppError;
use crate::pipeline::{self, Kind};
use crate::rewrite::rewrite;
use crate::source::{Loader, PASSTHROUGH_HEADERS, Target, pick_headers, read_local_provider};

pub struct AppState {
    pub config: Config,
    pub loader: Loader,
}

#[derive(Deserialize)]
struct AuthQuery {
    token: Option<String>,
    p: Option<String>,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/sub", get(sub))
        .route("/provider/{kind}/{name}", get(provider))
        .route("/healthz", get(|| async { "ok" }))
        .layer(middleware::from_fn(access_log))
        .with_state(state)
}

/// Logs the path only: the query carries the token.
async fn access_log(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let start = Instant::now();
    let resp = next.run(req).await;
    tracing::info!(
        %method,
        %path,
        status = resp.status().as_u16(),
        elapsed_ms = start.elapsed().as_millis() as u64,
        "request"
    );
    resp
}

async fn sub(
    State(state): State<Arc<AppState>>,
    Query(q): Query<AuthQuery>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let config = &state.config;
    let profile = config.authorize(q.token.as_deref(), q.p.as_deref())?;
    let mut resolved = pipeline::run(config, &state.loader, profile).await?;
    let public = match &config.public_url {
        Some(url) => url.clone(),
        None => request_origin(&uri, &headers)?,
    };
    rewrite(&mut resolved.config, &public, profile);
    let body = serde_yaml_ng::to_string(&resolved.config)
        .map_err(|e| AppError::internal("cannot serialize config", e.to_string()))?;

    let mut resp = body.into_response();
    let out = resp.headers_mut();
    out.extend(resolved.base_headers);
    out.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/yaml; charset=utf-8"),
    );
    Ok(resp)
}

async fn provider(
    State(state): State<Arc<AppState>>,
    Path((kind, name)): Path<(String, String)>,
    Query(q): Query<AuthQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let config = &state.config;
    let profile = config.authorize(q.token.as_deref(), q.p.as_deref())?;
    let kind = Kind::from_segment(&kind).ok_or_else(|| {
        AppError::not_found("provider not found", format!("unknown kind {kind:?}"))
    })?;
    let resolved = pipeline::run(config, &state.loader, profile).await?;
    let target = resolved.targets.get(&(kind, name.clone())).ok_or_else(|| {
        AppError::not_found("provider not found", format!("{} {name:?}", kind.key()))
    })?;

    match target {
        Target::Remote(url) => {
            let mut req = state.loader.client().get(url.clone());
            if let Some(ua) = headers.get(USER_AGENT) {
                req = req.header(USER_AGENT, ua);
            }
            let upstream = req
                .send()
                .await
                .map_err(|e| AppError::bad_gateway(format!("{url}: {e}")))?;
            let status = upstream.status();
            if !status.is_success() {
                return Err(AppError::bad_gateway(format!(
                    "{url}: upstream status {status}"
                )));
            }
            let mut out = pick_headers(upstream.headers(), &["content-type"]);
            out.extend(pick_headers(upstream.headers(), &PASSTHROUGH_HEADERS));
            let mut resp = Body::from_stream(upstream.bytes_stream()).into_response();
            *resp.headers_mut() = out;
            Ok(resp)
        }
        Target::Local { path, root } => Ok(read_local_provider(path, root).await?.into_response()),
    }
}

/// `{X-Forwarded-Proto | http}://{X-Forwarded-Host | Host}`.
fn request_origin(uri: &Uri, headers: &HeaderMap) -> Result<Url, AppError> {
    let first = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let proto = match first("x-forwarded-proto") {
        Some(p) if p.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    let host = first("x-forwarded-host")
        .or_else(|| first(HOST.as_str()))
        .or_else(|| uri.authority().map(|a| a.as_str()))
        .ok_or_else(|| AppError::bad_request("missing host", "no Host header"))?;
    let bad_host = || AppError::bad_request("invalid host", format!("host {host:?}"));
    if host.contains(['/', '?', '#', '@', '\\']) {
        return Err(bad_host());
    }
    Url::parse(&format!("{proto}://{host}")).map_err(|_| bad_host())
}
