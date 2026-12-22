mod edit;

use crate::{App, Error, err, json_body};
use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};

pub const REQUEST_LIMIT: usize = 64 << 10;
pub const JSON_LIMIT: usize = 8 << 20;
pub const FILE_LIMIT: usize = 1 << 20;
const QUERY_LIMIT: usize = 4 << 10;
const CONCURRENCY: usize = 32;
// Process waits may hold for 55 s and lifecycle operations can start containers.
const TIMEOUT: Duration = Duration::from_secs(120);
const FILE_HEADERS: [&str; 6] = [
    "content-range",
    "accept-ranges",
    "etag",
    "last-modified",
    "x-total-bytes",
    "x-pt-eof",
];

pub struct Upstream {
    pub(crate) client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    permits: Semaphore,
    guest_write: Mutex<()>,
}

impl Upstream {
    pub fn new() -> Self {
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(Duration::from_secs(10)));
        // Same ring provider as the Sandport binary; aws-lc would complicate static musl builds.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(provider)
            .expect("TLS provider")
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);
        Self {
            client: Client::builder(TokioExecutor::new())
                .pool_idle_timeout(Duration::from_secs(30))
                .build(tls),
            permits: Semaphore::new(CONCURRENCY),
            guest_write: Mutex::new(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Json,
    /// Raw guest or volume file bytes, never rendered by the browser.
    File,
}

/// Sandbox IDs, names, process handles, template IDs and volume names.
pub(crate) fn ident(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The HTTP allowlist. Terminal upgrades are handled separately.
pub fn route(method: &Method, segments: &[&str]) -> Option<Kind> {
    use Kind::*;
    let m = method.as_str();
    let kind = match (m, segments) {
        ("GET", ["diagnostics" | "regions" | "runtimes"]) => Json,
        ("GET" | "POST", ["sandboxes"]) => Json,
        ("GET" | "PATCH" | "DELETE", ["sandboxes", id]) if ident(id) => Json,
        (
            "GET",
            [
                "sandboxes",
                id,
                "metrics" | "logs" | "volumes" | "processes",
            ],
        ) if ident(id) => Json,
        ("GET", ["sandboxes", id, "processes", h]) if ident(id) && ident(h) => Json,
        ("GET", ["sandboxes", id, "processes", h, "logs"]) if ident(id) && ident(h) => Json,
        ("GET", ["sandboxes", id, "files"]) if ident(id) => File,
        ("PUT", ["sandboxes", id, "files", "atomic"]) if ident(id) => Json,
        ("GET", ["sandboxes", id, "files", "list" | "stat"]) if ident(id) => Json,
        (
            "POST",
            [
                "sandboxes",
                id,
                "start" | "stop" | "restart" | "pause" | "resume" | "archive",
            ],
        ) if ident(id) => Json,
        ("GET", ["templates"]) => Json,
        ("GET", ["templates", id]) if ident(id) => Json,
        ("GET" | "POST", ["volumes"]) => Json,
        // Also matches the fixed `GET /v1/volumes/limits` route.
        ("GET", ["volumes", name]) if ident(name) => Json,
        ("GET", ["volumes", name, "mounts" | "files" | "commits" | "usage"]) if ident(name) => Json,
        ("GET", ["volumes", name, "files", "content"]) if ident(name) => File,
        ("PUT", ["volumes", name, "files", "content"]) if ident(name) => Json,
        ("GET", ["volumes", name, "files", "stat" | "usage"]) if ident(name) => Json,
        _ => return None,
    };
    Some(kind)
}

pub async fn forward(app: &App, req: Request) -> Result<Response, Error> {
    let path = req
        .uri()
        .path()
        .strip_prefix("/api")
        .unwrap_or_default()
        .to_owned();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let kind = match segments.split_first() {
        Some((&"v1", rest)) => route(req.method(), rest),
        _ => None,
    }
    .ok_or_else(|| {
        err(
            404,
            "route_not_allowed",
            "The dashboard does not expose this route",
        )
    })?;
    let query = req.uri().query().unwrap_or_default();
    if query.len() > QUERY_LIMIT {
        return Err(err(414, "query_too_long", "Query string too long"));
    }
    if req.method() == Method::PUT {
        return edit::save(app, &path, req).await;
    }
    let mut target = format!("{}{path}", app.config.upstream);
    if !query.is_empty() {
        target = format!("{target}?{query}");
    }
    let method = req.method().clone();
    let idempotency = req
        .headers()
        .get("idempotency-key")
        .filter(|value| {
            method == Method::POST
                && path == "/v1/sandboxes"
                && (8..=255).contains(&value.len())
                && value.to_str().is_ok()
        })
        .cloned();
    let range = req
        .headers()
        .get(header::RANGE)
        .filter(|v| v.len() <= 64 && v.to_str().is_ok_and(|s| s.starts_with("bytes=")))
        .cloned();
    let body = if matches!(method, Method::POST | Method::PATCH) {
        let bytes = json_body(req, REQUEST_LIMIT).await?;
        if !bytes.is_empty() && serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_err() {
            return Err(err(400, "invalid_json", "Request body is not valid JSON"));
        }
        bytes
    } else {
        Bytes::new()
    };

    let mut out = hyper::Request::builder().method(method).uri(&target);
    if !body.is_empty() {
        out = out.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(key) = idempotency {
        out = out.header("idempotency-key", key);
    }
    if let (Kind::File, Some(range)) = (kind, range) {
        out = out.header(header::RANGE, range);
    }
    let (status, mut headers, bytes) = exchange(app, out, body, kind).await?;
    if kind == Kind::File && status == StatusCode::OK && path.starts_with("/v1/sandboxes/") {
        edit::tag_guest(&mut headers, &bytes);
    }
    reply(kind, status, &headers, bytes)
}

async fn exchange(
    app: &App,
    out: axum::http::request::Builder,
    body: Bytes,
    kind: Kind,
) -> Result<(StatusCode, HeaderMap, Bytes), Error> {
    let out = out
        .header(header::AUTHORIZATION, format!("Bearer {}", app.config.key))
        .header(header::USER_AGENT, "sandport-dashboard")
        .header(
            header::ACCEPT,
            if kind == Kind::File {
                "application/octet-stream, application/json"
            } else {
                "application/json"
            },
        )
        .body(Full::new(body))
        .map_err(|_| err(400, "invalid_request", "Invalid request target"))?;

    let _permit = app.upstream.permits.try_acquire().map_err(|_| {
        err(
            503,
            "dashboard_busy",
            "Too many concurrent Sandport requests",
        )
    })?;
    let limit = if kind == Kind::File {
        FILE_LIMIT
    } else {
        JSON_LIMIT
    };
    let exchange = async {
        let res = app
            .upstream
            .client
            .request(out)
            .await
            .map_err(|_| err(502, "upstream_unavailable", "Cannot reach Sandport"))?;
        let (parts, body) = res.into_parts();
        let bytes = Limited::new(body, limit)
            .collect()
            .await
            .map_err(|e| {
                if e.downcast_ref::<LengthLimitError>().is_some() {
                    too_large(kind)
                } else {
                    err(
                        502,
                        "upstream_unavailable",
                        "Sandport response was interrupted",
                    )
                }
            })?
            .to_bytes();
        Ok::<_, Error>((parts.status, parts.headers, bytes))
    };
    tokio::time::timeout(TIMEOUT, exchange)
        .await
        .map_err(|_| err(504, "upstream_timeout", "Sandport did not respond in time"))?
}

fn too_large(kind: Kind) -> Error {
    match kind {
        Kind::File => err(
            413,
            "preview_too_large",
            "File previews are limited to 1 MiB. Request a smaller range.",
        ),
        Kind::Json => err(
            502,
            "upstream_response_too_large",
            "Sandport response exceeds the dashboard limit",
        ),
    }
}

fn reply(
    kind: Kind,
    status: StatusCode,
    headers: &HeaderMap,
    bytes: Bytes,
) -> Result<Response, Error> {
    if status == StatusCode::UNAUTHORIZED {
        // The browser session is valid here, so a 401 means the server-side key is wrong.
        return Err(err(
            502,
            "upstream_auth_failed",
            "Sandport rejected the dashboard service key",
        ));
    }
    if status.is_redirection() || status.is_informational() {
        return Err(err(
            502,
            "upstream_redirect",
            "Sandport returned a redirect",
        ));
    }
    if kind == Kind::File && status.is_success() {
        let mut res = (status, Body::from(bytes)).into_response();
        let h = res.headers_mut();
        for name in FILE_HEADERS {
            if let Some(v) = headers.get(name) {
                h.insert(name, v.clone());
            }
        }
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        h.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
        return Ok(res);
    }
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    if bytes.is_empty() {
        return Ok(status.into_response());
    }
    if json && serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_ok() {
        let mut res = (status, Body::from(bytes)).into_response();
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        return Ok(res);
    }
    if status.is_success() {
        return Err(err(
            502,
            "invalid_upstream_response",
            "Sandport returned an unexpected response",
        ));
    }
    Err(err(
        if status.is_server_error() {
            502
        } else {
            status.as_u16()
        },
        "upstream_error",
        format!("Sandport returned HTTP {}", status.as_u16()),
    ))
}
