use crate::{App, IDLE, Result, buffered, equal, err, header, preview, sandbox, unsupported};
use axum::{
    Json,
    body::{Body, Bytes, HttpBody},
    extract::{Request, State},
    http::HeaderValue,
    response::{IntoResponse, Response},
};
use hyper::body::{Frame, SizeHint};
use serde_json::json;
use std::{
    convert::Infallible,
    future::{Future, Pending, pending},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};
use tokio::time::{Timeout, timeout};

// A client that stops sending must not keep memory, an upload slot or a task until the server
// restarts. This keeps the announced size, which the memory budget of guest operations needs.
struct Expiring {
    body: Body,
    timer: Option<Pin<Box<Timeout<Pending<Infallible>>>>>,
}

impl HttpBody for Expiring {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, axum::Error>>> {
        if let Poll::Ready(frame) = Pin::new(&mut self.body).poll_frame(cx) {
            self.timer = None;
            return Poll::Ready(frame);
        }
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(timeout(IDLE, pending())));
        let Err(e) = ready!(timer.as_mut().poll(cx));
        Poll::Ready(Some(Err(axum::Error::new(e))))
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

fn expire_stalled(body: Body) -> Body {
    Body::new(Expiring { body, timer: None })
}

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
        let method = req.method().clone();
        let method = method.as_str();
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
                let streams = {
                    let (_lease, b) = self.checkout(sid).await.map_err(|_| denied())?;
                    if !preview::authorized(c, &b, port, &req) {
                        return Err(denied());
                    }
                    b.previews.clone()
                };
                // Wait without the lease, then check the token and address again.
                let slot = streams.slot().await?;
                let ip = {
                    let (_lease, mut b) = self.checkout(sid).await.map_err(|_| denied())?;
                    if !preview::authorized(c, &b, port, &req) {
                        return Err(denied());
                    }
                    let resume = b.resume;
                    // Revalidate the destination IP for every forwarded request.
                    b.inspected = None;
                    self.access(&mut b, resume).await?;
                    b.ip.clone()
                };
                return preview::forward(c, &ip, port, req, slot).await;
            }
            if method == "PUT"
                && matches!(parts.as_slice(), ["upload", _])
                && path.starts_with("/upload/")
            {
                return self.templates.handle(req.map(expire_stalled)).await;
            }
        }
        if !equal(header(&req, "authorization"), &format!("Bearer {}", c.key)) {
            return Err(err(401, "unauthorized", "A valid bearer token is required"));
        }
        let req = req.map(expire_stalled);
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
                    "reserved":{"sandboxes":sandbox::occupied(&boxes),"cpu":cpu,"memory_mb":ram},
                    "limits":{"sandboxes":c.limits.max_sandboxes,"cpu":c.limits.max_cpu,"memory_mb":c.limits.max_memory_mb,
                    "disk_gb":c.limits.disk_quota_gb,"volume_bytes":c.volume_quota}})).into_response())
            }
            ("DELETE", ["v1", "templates", key]) => {
                if let Some(refusal) = self.templates.refuse_used(key).await? {
                    return Ok(refusal);
                }
                let removal = {
                    let _guard = self.admission.lock().await;
                    if self.boxes.lock().await.values().any(|b| b.template == *key) {
                        return Err(err(409, "template_in_use", "Template in use"));
                    }
                    self.templates.start_delete(key).await?
                };
                removal
                    .await
                    .map_err(|_| err(500, "lifecycle_failed", "Template delete interrupted"))?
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, config::Builder, listen, tune};
    use axum::{Router, body::to_bytes};
    use futures_util::stream;
    use std::{io, pin::pin, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::{advance, pause, resume, sleep},
    };

    async fn app(dir: &std::path::Path) -> Arc<App> {
        let mut config = Config::test(dir.to_owned());
        config.limits.max_cpu = 2;
        config.builder = Some(Builder {
            image: "builder".into(),
            cpu: 2,
            ram: 2048,
        });
        App::test(config).await
    }

    fn request(app: &App, method: &str, path: &str, body: Body) -> Request {
        Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {}", app.config.key))
            .body(body)
            .unwrap()
    }

    fn stalled() -> Body {
        Body::from_stream(stream::pending::<io::Result<Vec<u8>>>())
    }

    async fn volume(app: &Arc<App>) {
        let req = request(app, "PUT", "/v1/volumes/data", "{}".into());
        assert_eq!(app.dispatch(req).await.unwrap().status(), 201);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_uploads_release_their_transfer_slots() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path()).await;
        volume(&app).await;
        let path = "/v1/volumes/data/files/content?path=note";
        let slow = (0..16).map(|_| app.dispatch(request(&app, "PUT", path, stalled())));
        let slow = timeout(IDLE * 2, futures_util::future::join_all(slow)).await;
        for result in slow.expect("stalled uploads never ended") {
            assert_eq!(result.unwrap_err().status, 408);
        }
        let res = app.dispatch(request(&app, "PUT", path, "ok".into())).await;
        assert_eq!(res.unwrap().status(), 201);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_guest_uploads_release_their_memory() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path()).await;
        app.boxes
            .lock()
            .await
            .insert("sbx".into(), Default::default());
        let free = app.guest_memory.available_permits();
        for (method, path) in [
            ("PUT", "/v1/sandboxes/sbx/files?path=/a"),
            ("POST", "/v1/sandboxes/sbx/exec"),
            ("POST", "/v1/sandboxes/sbx/processes"),
        ] {
            let mut slow = pin!(app.dispatch(request(&app, method, path, stalled())));
            assert!(timeout(IDLE / 2, &mut slow).await.is_err());
            assert!(app.guest_memory.available_permits() < free, "{path}");
            assert_eq!(slow.await.unwrap_err().status, 408, "{path}");
            assert_eq!(app.guest_memory.available_permits(), free, "{path}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_json_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path()).await;
        let slow = app.dispatch(request(&app, "PUT", "/v1/volumes/data", stalled()));
        assert_eq!(slow.await.unwrap_err().status, 408);
        let large = Body::from(vec![b' '; (2 << 20) + 1]);
        let large = app.dispatch(request(&app, "PUT", "/v1/volumes/data", large));
        assert_eq!(large.await.unwrap_err().status, 413);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_build_context_releases_its_upload() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path()).await;
        let path = "/v1/templates/from-build/presign";
        let res = app
            .dispatch(request(&app, "POST", path, Body::empty()))
            .await;
        let bytes = to_bytes(res.unwrap().into_body(), 4096).await.unwrap();
        let grant: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let url = grant["upload_url"].as_str().unwrap();
        let slow = app.dispatch(request(&app, "PUT", url, stalled()));
        let slow = timeout(IDLE * 2, slow).await;
        assert_eq!(
            slow.expect("stalled upload never ended")
                .unwrap_err()
                .status,
            408
        );
    }

    #[test]
    fn accepted_connections_probe_for_vanished_clients() {
        use rustix::net::sockopt::{socket_keepalive, tcp_keepidle};
        let listener = listen(([127, 0, 0, 1], 0).into()).unwrap();
        let address = listener.local_addr().unwrap();
        let _client = std::net::TcpStream::connect(address).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        assert!(socket_keepalive(&accepted).unwrap());
        assert_eq!(tcp_keepidle(&accepted).unwrap().as_secs(), 60);
    }

    // A paused clock jumps ahead while data is still on its way through a socket. Pause it only to
    // skip the idle time.
    #[tokio::test]
    async fn silent_connections_are_closed() {
        let dir = tempfile::tempdir().unwrap();
        let handle = axum_server::Handle::<std::net::SocketAddr>::new();
        let listener = listen(([127, 0, 0, 1], 0).into()).unwrap();
        let mut server = axum_server::from_tcp(listener)
            .unwrap()
            .handle(handle.clone());
        tune(&mut server);
        let router = Router::new()
            .fallback(route)
            .with_state(app(dir.path()).await);
        let serving = tokio::spawn(server.serve(router.into_make_service()));
        let addr = handle.listening().await.unwrap();
        for unfinished in ["", "GET /healthz HTTP/1.1\r\nhost:"] {
            let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
            conn.write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n\r\n")
                .await
                .unwrap();
            let mut reply = [0; 1024];
            assert!(conn.read(&mut reply).await.unwrap() > 0);
            conn.write_all(unfinished.as_bytes()).await.unwrap();
            // Let the server read this and start its timer.
            sleep(Duration::from_millis(500)).await;
            pause();
            advance(IDLE).await;
            resume();
            let mut rest = Vec::new();
            let rest = timeout(Duration::from_secs(10), conn.read_to_end(&mut rest)).await;
            assert!(rest.is_ok(), "connection stayed open after {unfinished:?}");
        }
        serving.abort();
    }
}
