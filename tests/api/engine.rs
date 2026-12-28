// A private Engine API socket, so these tests never reach the host's Docker daemon.
use super::Server;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::{UnixListener, UnixStream},
    sync::Notify,
    time::{sleep, timeout},
};

fn oversized(image: &str) -> bool {
    image.ends_with("bad1")
}

fn image_reply(image: &str) -> String {
    let reply = |labels: &str| json!({"Config":{"Labels":{"big":labels}}}).to_string();
    let size = (256 << 10) + usize::from(oversized(image));
    reply(&"x".repeat(size - reply("").len()))
}

fn database(dir: &TempDir) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.path().join("data/sandport.sqlite3")).unwrap()
}

#[derive(Default)]
struct Engine {
    objects: Mutex<HashMap<(String, String), Value>>,
    requests: Mutex<Vec<Value>>,
    // A container whose inspection never answers, and whether one was tried.
    stalled: Mutex<Option<String>>,
    stall_seen: Mutex<bool>,
    // Names whose create stays unanswered until `release`.
    held: Mutex<HashSet<String>>,
    hold_next: Mutex<bool>,
    release: Notify,
}

impl Engine {
    fn serve(dir: &TempDir) -> Arc<Self> {
        let engine = Arc::new(Self::default());
        let socket = UnixListener::bind(dir.path().join("engine.sock")).unwrap();
        let app = Router::new().fallback(answer).with_state(engine.clone());
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        engine
    }

    fn names(&self, kind: &str) -> Vec<String> {
        let objects = self.objects.lock().unwrap();
        objects
            .keys()
            .filter(|(k, _)| k == kind)
            .map(|(_, name)| name.clone())
            .collect()
    }

    fn insert(&self, kind: &str, name: &str, mut object: Value) -> Value {
        let id = format!("{:064x}", uuid::Uuid::new_v4().as_u128());
        object["Id"] = id.clone().into();
        let key = (kind.to_owned(), name.to_owned());
        self.objects.lock().unwrap().insert(key, object);
        json!({"Id": id})
    }

    async fn wait(&self, what: &str, seconds: u64, done: impl Fn(&Self) -> bool) {
        for _ in 0..seconds * 20 {
            if done(self) {
                return;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "{what}: containers {:?}, networks {:?}",
            self.names("containers"),
            self.names("networks")
        );
    }
}

async fn answer(State(engine): State<Arc<Engine>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_owned();
    let segments: Vec<_> = path.trim_start_matches('/').split('/').collect();
    let body = to_bytes(body, 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    match (parts.method, segments.as_slice()) {
        // A Dockerfile can grow its labels past any fixed reply limit.
        (Method::GET, ["images", name, "json"]) => image_reply(name).into_response(),
        (Method::POST, ["networks", "create"]) => {
            let name = body["Name"].as_str().unwrap().to_owned();
            Json(engine.insert("networks", &name, body)).into_response()
        }
        (Method::POST, ["containers", "create"]) => {
            engine.requests.lock().unwrap().push(body.clone());
            let name = parts.uri.query().unwrap().strip_prefix("name=").unwrap();
            let name = name.to_owned();
            let mut labels = body["Labels"].clone();
            if oversized(body["Image"].as_str().unwrap()) {
                labels["big"] = "x".repeat(9 << 20).into();
            }
            let container = json!({"Config":{"Labels":labels},
                "State":{"Status":"created","StartedAt":"never"},
                "NetworkSettings":{"Networks":{&name:{"IPAddress":"127.0.0.1"}}}});
            let hold = std::mem::take(&mut *engine.hold_next.lock().unwrap());
            // Like Docker, finish the create even if the client is gone.
            let task = tokio::spawn(async move {
                if hold {
                    engine.held.lock().unwrap().insert(name.clone());
                    engine.release.notified().await;
                }
                engine.insert("containers", &name, container)
            });
            Json(task.await.unwrap()).into_response()
        }
        (Method::GET, ["containers", name, "json"])
            if engine.stalled.lock().unwrap().as_deref() == Some(*name) =>
        {
            *engine.stall_seen.lock().unwrap() = true;
            std::future::pending().await
        }
        (method, [kind @ ("containers" | "networks"), target, rest @ ..]) => {
            let mut objects = engine.objects.lock().unwrap();
            let key = objects
                .iter()
                .find(|((k, name), v)| k == kind && (name == target || v["Id"] == *target))
                .map(|(key, _)| key.clone());
            let Some(key) = key else {
                return (StatusCode::NOT_FOUND, Json(json!({"message":"none"}))).into_response();
            };
            match (method, rest) {
                (Method::GET, _) => Json(objects[&key].clone()).into_response(),
                (Method::DELETE, _) => {
                    objects.remove(&key);
                    StatusCode::NO_CONTENT.into_response()
                }
                (_, ["start"]) => {
                    objects.get_mut(&key).unwrap()["State"]["Status"] = "running".into();
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => StatusCode::NOT_IMPLEMENTED.into_response(),
            }
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn start(dir: &TempDir) -> Server {
    start_with(dir, &[]).await
}

async fn start_with(dir: &TempDir, args: &[&str]) -> Server {
    let socket = format!("unix://{}", dir.path().join("engine.sock").display());
    Server::start_with(dir, "docker", |cmd| {
        cmd.env("DOCKER_HOST", socket).args(args);
    })
    .await
}

#[tokio::test]
async fn a_create_that_finishes_after_the_timeout_is_removed() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::serve(&dir);
    let server = start(&dir).await;
    *engine.hold_next.lock().unwrap() = true;
    let body = r#"{"name":"mine"}"#;
    let request = server
        .request("POST", "")
        .header("idempotency-key", "slow-create")
        .body(Body::from(body))
        .unwrap();
    // Sandport gives up on the engine after 20 seconds.
    let reply = server.client.request(request).await.unwrap();
    assert_eq!(reply.status(), 503);
    // The window for a late create starts when Sandport gives up, not when it asked.
    let waited: i64 = database(&dir)
        .query_row(
            "SELECT data ->> 'creating' - data ->> 'created' FROM sandboxes",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(waited >= 19_000, "{waited}");
    assert_eq!(engine.names("containers"), Vec::<String>::new());

    // Waiting for the lost create must not block a retry.
    let (status, row) = server.create("slow-create", body).await;
    assert_eq!(status, 201, "{row}");
    let kept = format!("sandport-{}", row["id"].as_str().unwrap());
    engine.release.notify_one();
    engine
        .wait("create never finished", 5, |e| {
            e.names("containers").len() == 2
        })
        .await;
    engine
        .wait("late container leaked", 30, |e| {
            e.names("containers") == [kept.clone()] && e.names("networks") == [kept.clone()]
        })
        .await;
    let path = format!("/{}", row["id"].as_str().unwrap());
    server.api("DELETE", &path, "", 200).await;
    assert_eq!(server.api("GET", "", "", 200).await, json!([]));
}

#[tokio::test]
async fn a_create_that_finishes_after_a_crash_is_removed() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::serve(&dir);
    let server = start(&dir).await;
    *engine.hold_next.lock().unwrap() = true;
    tokio::select! {
        _ = engine.wait("create not sent", 5, |e| !e.held.lock().unwrap().is_empty()) => (),
        reply = server.create("crashed-create", "{}") => panic!("create returned early: {reply:?}"),
    }
    drop(server);
    // The server stayed down for longer than the window for a late create.
    database(&dir)
        .execute(
            "UPDATE sandboxes SET data = json_set(data, '$.creating', 1)",
            [],
        )
        .unwrap();
    let server = start(&dir).await;
    engine.release.notify_one();
    engine
        .wait("create never finished", 5, |e| {
            !e.names("containers").is_empty()
        })
        .await;
    engine
        .wait("late container leaked", 30, |e| {
            e.names("containers").is_empty() && e.names("networks").is_empty()
        })
        .await;
    drop(server);
}

#[tokio::test]
async fn unusable_templates_leave_no_container_or_reservation() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::serve(&dir);
    let templates = dir.path().join("data/templates");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&templates)
        .unwrap();
    for (name, entrypoint) in [("bad1", ""), ("bad2", "  "), ("f00d", "")] {
        let id = format!("tpl_{name:0>32}");
        let row = json!({"id":id,"name":name,"state":"ready","entrypoint":entrypoint,
            "created_at":"2026-01-01T00:00:00Z"});
        fs::write(templates.join(format!("{id}.json")), row.to_string()).unwrap();
    }
    let server = start(&dir).await;
    for name in ["bad1", "bad2"] {
        let body = json!({"template":name}).to_string();
        server.api("POST", "", &body, 503).await;
    }
    assert_eq!(engine.names("containers"), Vec::<String>::new());
    assert_eq!(engine.names("networks"), Vec::<String>::new());
    assert_eq!(server.api("GET", "", "", 200).await, json!([]));
    // A config of exactly 256 KiB is still accepted.
    server.api("POST", "", r#"{"template":"f00d"}"#, 201).await;
}

#[tokio::test]
async fn retrying_a_lost_spare_does_not_block_creates() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::serve(&dir);
    *engine.hold_next.lock().unwrap() = true;
    let server = start_with(&dir, &["--warm-pool", "1"]).await;
    engine
        .wait("spare not sent", 5, |e| !e.held.lock().unwrap().is_empty())
        .await;
    drop(server);
    let server = start_with(&dir, &["--warm-pool", "1"]).await;
    *engine.stalled.lock().unwrap() = engine.held.lock().unwrap().iter().next().cloned();
    engine
        .wait("spare not retried", 30, |e| *e.stall_seen.lock().unwrap())
        .await;
    timeout(
        Duration::from_secs(5),
        server.api("POST", "", r#"{"env":{"A":"b"}}"#, 201),
    )
    .await
    .expect("create waited for the spare");
}

#[tokio::test]
async fn a_lost_spare_is_replaced_at_once() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::serve(&dir);
    *engine.hold_next.lock().unwrap() = true;
    let pool = ["--warm-pool", "1", "--max-sandboxes", "1"];
    let server = start_with(&dir, &pool).await;
    engine
        .wait("spare not sent", 5, |e| !e.held.lock().unwrap().is_empty())
        .await;
    drop(server);
    let _server = start_with(&dir, &pool).await;
    engine
        .wait("no new spare", 5, |e| e.requests.lock().unwrap().len() > 1)
        .await;
}

#[tokio::test]
async fn image_health_checks_are_disabled() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::serve(&dir);
    let server = start(&dir).await;
    server.with_sandbox(async |_| {}).await;
    let requests = engine.requests.lock().unwrap();
    assert_eq!(requests[0]["Healthcheck"], json!({"Test":["NONE"]}));
}

// Passes requests to a real engine, but keeps one container create back until it is released.
struct Late {
    engine: PathBuf,
    asked: Notify,
    release: Notify,
    created: Mutex<Option<StatusCode>>,
}

impl Late {
    async fn send(&self, req: Request) -> Response {
        let stream = UnixStream::connect(&self.engine).await.unwrap();
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await.unwrap();
        tokio::spawn(connection);
        sender.send_request(req).await.unwrap().map(Body::new)
    }

    async fn status(&self, path: &str) -> StatusCode {
        let req = Request::get(path).header("host", "docker");
        self.send(req.body(Body::empty()).unwrap()).await.status()
    }
}

async fn relay(State(late): State<Arc<Late>>, req: Request) -> Response {
    if !req.uri().path().ends_with("/containers/create") {
        return late.send(req).await;
    }
    let (parts, body) = req.into_parts();
    let body = to_bytes(body, 1 << 20).await.unwrap();
    // The engine finishes a create even if its client is gone.
    let task = tokio::spawn(async move {
        late.asked.notify_one();
        late.release.notified().await;
        let reply = late.send(Request::from_parts(parts, body.into())).await;
        *late.created.lock().unwrap() = Some(reply.status());
        reply
    });
    task.await.unwrap()
}

async fn verify_late_create(dir: &TempDir, engine: PathBuf) {
    let late = Arc::new(Late {
        engine,
        asked: Notify::new(),
        release: Notify::new(),
        created: Mutex::new(None),
    });
    let socket = UnixListener::bind(dir.path().join("engine.sock")).unwrap();
    let app = Router::new().fallback(relay).with_state(late.clone());
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let server = start(dir).await;
    let request = server.request("POST", "").body(Body::from("{}")).unwrap();
    let (reply, ()) = tokio::join!(server.client.request(request), late.asked.notified());
    assert_eq!(reply.unwrap().status(), 503);
    let rows = server.api("GET", "", "", 200).await;
    assert_eq!(rows[0]["state"], "deleting", "{rows}");
    let name = format!("sandport-{}", rows[0]["id"].as_str().unwrap());
    let objects = [
        format!("/containers/{name}/json"),
        format!("/networks/{name}"),
    ];
    assert_eq!(late.status(&objects[0]).await, StatusCode::NOT_FOUND);
    late.release.notify_one();
    timeout(Duration::from_secs(40), async {
        while server.api("GET", "", "", 200).await != json!([]) {
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the late container was not found and removed");
    // Without this, the engine refused the create and there was nothing to remove.
    let created = *late.created.lock().unwrap();
    assert!(created.is_some_and(|s| s.is_success()), "{created:?}");
    for path in &objects {
        assert_eq!(late.status(path).await, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
#[ignore = "requires a static binary, Docker and alpine:3.22"]
async fn docker_finishes_a_create_late_and_sandport_removes_it() {
    let dir = TempDir::new().unwrap();
    verify_late_create(&dir, "/var/run/docker.sock".into()).await;
}
