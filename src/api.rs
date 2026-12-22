use crate::{App, Result, equal, err, header, preview, query, sandbox, unsupported};
use axum::{
    Json,
    extract::{Request, State},
    http::HeaderValue,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::sync::Arc;

pub async fn route(State(app): State<Arc<App>>, req: Request) -> Response {
    let mut reply = app.dispatch(req).await.into_response();
    reply
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    reply
}
impl App {
    async fn dispatch(&self, req: Request) -> Result<Response> {
        let c = &self.config;
        let method = req.method().as_str();
        let path = req.uri().path().to_owned();
        if method == "GET" && path == "/healthz" {
            return Ok(Json(json!({"status":"ok","backend":c.backend})).into_response());
        }
        let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
        if c.backend == "docker" {
            if let ["preview", sid, p, ..] = parts.as_slice() {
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
                    let mut boxes = self.boxes.lock().await;
                    let b = boxes.get_mut(*sid).ok_or_else(denied)?;
                    if !preview::valid_preview(c, b, port, token) {
                        return Err(denied());
                    }
                    b.access(c, b.resume).await?;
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
            (_, ["v1", "templates", ..]) => {
                let _guard = if method == "DELETE" {
                    Some(self.boxes.lock().await)
                } else {
                    None
                };
                self.templates.handle(req).await
            }
            ("DELETE", ["v1", "volumes", name]) if c.backend == "docker" => {
                let boxes = self.boxes.lock().await;
                self.volumes
                    .handle(req, sandbox::busy(&boxes, name, false))
                    .await
            }
            (_, ["v1", "volumes", ..]) if c.backend == "docker" => {
                self.volumes.handle(req, false).await
            }
            (_, ["v1", "sandboxes", rest @ ..]) => self.sandboxes(req, rest).await,
            _ => Err(unsupported()),
        }
    }
}
