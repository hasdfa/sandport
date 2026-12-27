use crate::{App, Result, buffered, equal, err, header, preview, query, unsupported};
use axum::{
    Json,
    extract::{Request, State},
    http::HeaderValue,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::sync::Arc;

pub async fn route(State(app): State<Arc<App>>, req: Request) -> Response {
    let method = req.method().clone();
    let result = app.dispatch(req).await;
    if let Err(e) = &result
        && e.status >= 500
    {
        eprintln!(
            "{}",
            json!({"event":"request_failed","method":method.as_str(),"status":e.status,"code":e.code})
        );
    }
    let mut reply = result.into_response();
    reply
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    reply
}
impl App {
    async fn dispatch(self: &Arc<Self>, req: Request) -> Result<Response> {
        let c = &self.config;
        let method = req.method().as_str();
        let path = req.uri().path().to_owned();
        if method == "GET" && path == "/healthz" {
            return Ok(Json(json!({"status":"ok","backend":c.backend})).into_response());
        }
        let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
        let volumes = matches!(c.backend.as_str(), "docker" | "gvisor" | "kata" | "podman");
        if volumes {
            if let ["preview", sid, p, ..] = parts.as_slice()
                && c.backend != "podman"
            {
                let denied = || err(403, "invalid_preview_token", "Preview access denied");
                let port = p.parse::<u16>().map_err(|_| denied())?;
                let q = query(&req);
                let token = q.get("t").map(String::as_str).unwrap_or_else(|| {
                    let t = header(&req, "x-pt-token");
                    if t.is_empty() {
                        header(&req, "x-pt-preview-token")
                    } else {
                        t
                    }
                });
                let ip = {
                    let (_lease, mut b) = self.checkout(sid).await.map_err(|_| denied())?;
                    if !preview::valid_preview(c, &b, port, token) {
                        return Err(denied());
                    }
                    let resume = b.resume;
                    // Revalidate the destination IP for every forwarded request.
                    b.inspected = None;
                    self.access(&mut b, resume).await?;
                    b.ip.clone()
                };
                return preview::forward(c, &ip, port, req).await;
            }
            if method == "PUT"
                && matches!(parts.as_slice(), ["upload", _])
                && path.starts_with("/upload/")
            {
                return self.templates.handle(req).await;
            }
        }
        if !equal(header(&req, "authorization"), &format!("Bearer {}", c.key)) {
            return Err(err(401, "unauthorized", "A valid bearer token is required"));
        }
        match (method, parts.as_slice()) {
            ("GET", ["v1", "runtimes"]) => Ok(Json(json!([c.backend])).into_response()),
            ("GET", ["v1", "regions"]) => Ok(Json(
                json!([{"region":"local","label":"Local","gpuAvailable":false,"api_url":c.origin}]),
            )
            .into_response()),
            ("GET", ["v1", "diagnostics"]) => {
                let boxes = self.boxes.lock().await;
                let mut states = std::collections::BTreeMap::new();
                for b in boxes.values().filter(|b| !b.standby) {
                    *states.entry(&b.state).or_insert(0_u64) += 1;
                }
                let (cpu, ram) = self.reserved(&boxes);
                Ok(Json(json!({"backend":c.backend,"database":c.store.engine(),"states":states,
                    "warm_pool":{"target":c.warm_pool,"ready":boxes.values().filter(|b| b.standby && b.state=="running").count()},
                    "reserved":{"sandboxes":boxes.len(),"cpu":cpu,"memory_mb":ram},
                    "limits":{"sandboxes":c.limits.max_sandboxes,"cpu":c.limits.max_cpu,"memory_mb":c.limits.max_memory_mb,
                    "disk_gb":c.limits.disk_quota_gb,"volume_bytes":c.volume_quota}})).into_response())
            }
            ("DELETE", ["v1", "templates", key]) => {
                let _guard = self.admission.lock().await;
                if self.boxes.lock().await.values().any(|b| b.template == *key) {
                    return Err(err(409, "template_in_use", "Template in use"));
                }
                self.templates.handle(req).await
            }
            ("POST", ["v1", "templates", "from-build"]) if c.builds => {
                let req = buffered(req).await?;
                let slot = self.reserve_build().await?;
                self.templates.start_build(req, slot).await
            }
            (_, ["v1", "templates", ..]) => self.templates.handle(req).await,
            ("GET", ["v1", "volumes", name, "mounts"]) if volumes => self.volume_mounts(name).await,
            ("DELETE", ["v1", "volumes", name]) | ("POST", ["v1", "volumes", name, "restore"])
                if volumes =>
            {
                let req = buffered(req).await?;
                let (app, name) = (self.clone(), name.to_string());
                // The claim must outlive a client that disconnects during the operation.
                self.lifecycle
                    .spawn(async move {
                        let claim = app.claim_volume(&name).await;
                        app.volumes.handle(req, claim.is_none()).await
                    })
                    .await
                    .map_err(|_| err(500, "lifecycle_failed", "Volume operation interrupted"))?
            }
            (_, ["v1", "volumes", ..]) if volumes => self.volumes.handle(req, false).await,
            ("POST" | "PATCH" | "DELETE", ["v1", "sandboxes", rest @ ..])
                if !matches!(
                    rest.get(1),
                    Some(&"exec" | &"files" | &"processes" | &"terminal")
                ) =>
            {
                // A disconnected client must not cancel a partially committed transition.
                let app = self.clone();
                self.lifecycle
                    .spawn(async move {
                        let parts = path
                            .trim_start_matches('/')
                            .split('/')
                            .skip(2)
                            .collect::<Vec<_>>();
                        app.sandboxes(req, &parts).await
                    })
                    .await
                    .map_err(|_| err(500, "lifecycle_failed", "Sandbox operation interrupted"))?
            }
            (_, ["v1", "sandboxes", rest @ ..]) => self.sandboxes(req, rest).await,
            _ => Err(unsupported()),
        }
    }
}

#[tokio::test]
async fn unfinished_build_requests_reserve_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::Config::test(dir.path().to_owned());
    config.backend = "gvisor".into();
    config.builder = Some(crate::config::Builder {
        image: "builder".into(),
        cpu: 2,
        ram: 8192,
    });
    let app = App::test(config).await;
    let body = futures_util::stream::pending::<std::io::Result<axum::body::Bytes>>();
    let req = Request::post("/v1/templates/from-build")
        .header("authorization", format!("Bearer {}", app.config.key))
        .body(axum::body::Body::from_stream(body))
        .unwrap();
    let mut pending = std::pin::pin!(route(State(app.clone()), req));
    let wait = std::time::Duration::from_millis(200);
    assert!(tokio::time::timeout(wait, &mut pending).await.is_err());
    assert_eq!(app.reserved(&*app.boxes.lock().await), (0, 0));
}
