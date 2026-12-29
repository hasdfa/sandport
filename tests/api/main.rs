mod backends;
mod cleanup;
mod database;
mod engine;
mod isolation;
mod local;
mod operator;
mod performance;
mod processes;
mod recovery;
mod search;
mod workload;

use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Request, Response, request::Builder},
};
use futures_util::FutureExt;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use serde_json::{Value, json};
use std::{
    net::{SocketAddr, TcpListener},
    panic::AssertUnwindSafe,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

struct Server {
    child: Child,
    client: Client<HttpConnector, Body>,
    base: String,
    key: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(dir: &TempDir, key: &str, backend: &str) -> (Command, SocketAddr) {
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sandport"));
    cmd.args([
        "--backend",
        backend,
        "--listen",
        &addr.to_string(),
        "--data",
        "data",
    ])
    .current_dir(dir)
    .env_clear()
    .env("SANDPORT_KEY", key)
    .env("HOME", dir.path())
    .env("HOST_ONLY", "private")
    .env("PATH", "/usr/bin:/bin")
    .stdout(Stdio::null());
    (cmd, addr)
}

impl Server {
    async fn start(dir: &TempDir, backend: &str) -> Self {
        Self::start_with(dir, backend, |_| {}).await
    }

    async fn start_with(
        dir: &TempDir,
        backend: &str,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        // Keep peers from probing a test port between reservation and the child binding it.
        static START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _starting = START.lock().await;
        let key = Uuid::new_v4().to_string();
        let (mut cmd, addr) = command(dir, &key, backend);
        configure(&mut cmd);
        let mut server = Self {
            child: cmd.spawn().unwrap(),
            client: Client::builder(TokioExecutor::new()).build_http(),
            base: format!("http://{addr}/v1/sandboxes"),
            key,
        };
        // Startup removes an interrupted Kata build, which can take Docker several tries.
        timeout(Duration::from_secs(60), async {
            loop {
                assert_eq!(server.child.try_wait().unwrap(), None, "server exited");
                if tokio::net::TcpStream::connect(addr).await.is_ok() {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("server startup timed out");
        let health = server
            .send(Request::get(format!("http://{addr}/healthz")), "")
            .await;
        assert_eq!(health.status(), 200);
        assert_eq!(decode(&health), json!({"status":"ok","backend":backend}));
        server
    }

    fn request(&self, method: &str, path: &str) -> Builder {
        Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .header("authorization", format!("Bearer {}", self.key))
    }

    async fn send(&self, req: Builder, body: impl Into<Body>) -> Response<Bytes> {
        timeout(Duration::from_secs(15), async {
            let res = self
                .client
                .request(req.body(body.into()).unwrap())
                .await
                .unwrap();
            let (parts, stream) = res.into_parts();
            let bytes = to_bytes(Body::new(stream), 2 << 20).await.unwrap();
            Response::from_parts(parts, bytes)
        })
        .await
        .expect("API request timed out")
    }

    async fn api(&self, method: &str, path: &str, body: &str, expected: u16) -> Value {
        let res = self.send(self.request(method, path), body.to_owned()).await;
        assert_eq!(res.status(), expected, "{method} {path}: {:?}", res.body());
        decode(&res)
    }

    async fn create(&self, key: &str, body: &str) -> (u16, Value) {
        let req = self
            .request("POST", "?wait_for_state=running")
            .header("idempotency-key", key);
        let res = self.send(req, body.to_owned()).await;
        (res.status().as_u16(), decode(&res))
    }

    async fn with_sandbox(&self, check: impl AsyncFnOnce(&str)) {
        let row = self.api("POST", "", r#"{"ttl_seconds":300}"#, 201).await;
        let id = row["id"].as_str().unwrap();
        let result = AssertUnwindSafe(check(id)).catch_unwind().await;
        self.api("DELETE", &format!("/{id}"), "", 200).await;
        assert_eq!(self.api("GET", "", "", 200).await, json!([]));
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}

fn decode(res: &Response<Bytes>) -> Value {
    serde_json::from_slice(res.body()).unwrap()
}

#[tokio::test]
#[ignore = "requires a static binary, Docker and alpine:3.22"]
async fn docker_recovers_existing_workspace_and_out_of_band_state() {
    let dir = TempDir::new().unwrap();
    let server = Server::start(&dir, "docker").await;
    let (status, row) = server.create("workspace-after-crash", "{}").await;
    assert_eq!(status, 201);
    let id = row["id"].as_str().unwrap();
    let path = format!("/{id}");
    let exec = format!("{path}/exec");
    let output = server
        .api(
            "POST",
            &exec,
            r#"{"cmd":"echo saved > /workspace/marker"}"#,
            200,
        )
        .await;
    assert_eq!(output["result"]["exit_code"], 0);
    drop(server);
    let server = Server::start(&dir, "docker").await;
    let result = AssertUnwindSafe(async {
        assert_eq!(
            server.create("workspace-after-crash", "{}").await.1["id"],
            id
        );
        for (command, state) in [("stop", "stopped"), ("start", "running")] {
            let output = Command::new("docker")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", dir.path())
                .args([command, &format!("sandport-{id}")])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(server.api("GET", &path, "", 200).await["state"], state);
        }
        for _ in 0..3 {
            server
                .api("POST", &format!("{path}/restart"), "", 200)
                .await;
            let output = server
                .api("POST", &exec, r#"{"cmd":"cat /workspace/marker"}"#, 200)
                .await;
            assert_eq!(output["result"]["stdout"], "saved\n");
        }
    })
    .catch_unwind()
    .await;
    server.api("DELETE", &path, "", 200).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
#[ignore = "requires a static binary, Docker and alpine:3.22"]
async fn docker_lifecycle() {
    let dir = TempDir::new().unwrap();
    let server = Server::start(&dir, "docker").await;
    server
        .with_sandbox(async |id| {
            let exec = format!("/{id}/exec");
            let result = server
                .api(
                    "POST",
                    &exec,
                    r#"{"cmd":"echo saved > /workspace/name"}"#,
                    200,
                )
                .await;
            assert_eq!(result["result"]["exit_code"], 0);
            for action in ["pause", "resume", "stop", "start"] {
                let res = server
                    .api("POST", &format!("/{id}/{action}"), "", 200)
                    .await;
                assert_eq!(
                    res["state"],
                    if matches!(action, "pause" | "stop") {
                        "stopped"
                    } else {
                        "running"
                    }
                );
            }
            let file = server
                .send(
                    server.request("GET", &format!("/{id}/files?path=/workspace/name")),
                    "",
                )
                .await;
            assert_eq!(file.status(), 200);
            assert_eq!(file.body().as_ref(), b"saved\n");
        })
        .await;
}
