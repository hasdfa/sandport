// A private Engine API socket, so these tests never reach the host's Docker daemon.
use super::Server;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{net::UnixListener, sync::Notify, time::sleep};

#[derive(Default)]
struct Engine {
    objects: Mutex<HashMap<(String, String), Value>>,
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
        (Method::GET, ["images", _, "json"]) => Json(json!({})).into_response(),
        (Method::POST, ["networks", "create"]) => {
            let name = body["Name"].as_str().unwrap().to_owned();
            Json(engine.insert("networks", &name, body)).into_response()
        }
        (Method::POST, ["containers", "create"]) => {
            let name = parts.uri.query().unwrap().strip_prefix("name=").unwrap();
            let name = name.to_owned();
            let labels = body["Labels"].clone();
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
    let socket = format!("unix://{}", dir.path().join("engine.sock").display());
    Server::start_with(dir, "docker", |cmd| {
        cmd.env("DOCKER_HOST", socket);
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
        .wait("late container leaked", 15, |e| {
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
    let server = start(&dir).await;
    engine.release.notify_one();
    engine
        .wait("create never finished", 5, |e| {
            !e.names("containers").is_empty()
        })
        .await;
    engine
        .wait("late container leaked", 15, |e| {
            e.names("containers").is_empty() && e.names("networks").is_empty()
        })
        .await;
    drop(server);
}
