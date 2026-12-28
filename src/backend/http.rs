use super::{runtime::object_id, unavailable};
use crate::Result;
use axum::{
    body::{Body, to_bytes},
    http::{Request, Response, StatusCode, Uri},
};
use futures_util::future::BoxFuture;
use hyper_util::{
    client::legacy::Client,
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io,
    path::PathBuf,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{net::UnixStream, time::timeout};
use tower_service::Service;

const TIMEOUT: Duration = Duration::from_secs(20);
static CLIENT: OnceLock<(Client<UnixSocket, Body>, bool)> = OnceLock::new();

#[derive(Clone)]
struct UnixSocket(Arc<PathBuf>);

impl Service<Uri> for UnixSocket {
    type Response = TokioIo<UnixStream>;
    type Error = io::Error;
    type Future = BoxFuture<'static, io::Result<Self::Response>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Uri) -> Self::Future {
        let path = self.0.clone();
        Box::pin(async move { UnixStream::connect(&*path).await.map(TokioIo::new) })
    }
}

fn client(path: &OsStr) -> Client<UnixSocket, Body> {
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(32)
        .build(UnixSocket(Arc::new(path.into())))
}

pub(super) fn configure(path: &OsStr, direct: bool) -> io::Result<()> {
    CLIENT
        .set((client(path), direct))
        .map_err(|_| io::Error::other("Docker socket already configured"))
}

pub(crate) fn direct() -> bool {
    CLIENT.get().is_some_and(|(_, direct)| *direct)
}

async fn send(
    method: &str,
    path: &str,
    body: Option<&Value>,
    upgrade: bool,
) -> Result<Response<Body>> {
    let mut req = Request::builder()
        .method(method)
        .uri(format!("http://docker{path}"));
    if upgrade {
        req = req.header("connection", "Upgrade").header("upgrade", "tcp");
    }
    let data = if let Some(value) = body {
        req = req.header("content-type", "application/json");
        Body::from(serde_json::to_vec(value)?)
    } else {
        Body::empty()
    };
    let request = req.body(data).map_err(|_| unavailable())?;
    CLIENT
        .get()
        .ok_or_else(unavailable)?
        .0
        .request(request)
        .await
        .map(|r| r.map(Body::new))
        .map_err(|_| unavailable())
}

pub(crate) async fn stream(path: &str) -> Result<Body> {
    let response = timeout(TIMEOUT, send("GET", path, None, false))
        .await
        .map_err(|_| unavailable())??;
    if !response.status().is_success() {
        return Err(unavailable());
    }
    Ok(response.into_body())
}

pub(super) async fn request(
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, Value)> {
    request_limited(method, path, body, 8 << 20).await
}

pub(super) async fn request_limited(
    method: &str,
    path: &str,
    body: Option<&Value>,
    limit: usize,
) -> Result<(StatusCode, Value)> {
    timeout(TIMEOUT, async {
        let response = send(method, path, body, false).await?;
        let status = response.status();
        let data = to_bytes(response.into_body(), limit)
            .await
            .map_err(|_| unavailable())?;
        let json = if data.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&data).map_err(|_| unavailable())?
        };
        Ok((status, json))
    })
    .await
    .map_err(|_| unavailable())?
}

pub(crate) async fn exec(
    target: &str,
    program: &[&str],
) -> Result<TokioIo<hyper::upgrade::Upgraded>> {
    let path = format!("/containers/{target}/exec");
    let options = json!({
        "AttachStdin":true, "AttachStdout":true, "AttachStderr":false,
        "Tty":false, "Cmd":program
    });
    let (status, data) = request("POST", &path, Some(&options)).await?;
    if !status.is_success() {
        return Err(unavailable());
    }
    let path = format!("/exec/{}/start", object_id(&data)?);
    let start = json!({"Detach":false,"Tty":false});
    timeout(TIMEOUT, async {
        let response = send("POST", &path, Some(&start), true).await?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(unavailable());
        }
        hyper::upgrade::on(response)
            .await
            .map(TokioIo::new)
            .map_err(|_| unavailable())
    })
    .await
    .map_err(|_| unavailable())?
}

pub(crate) async fn get(path: &str) -> Result<Value> {
    let (status, data) = request("GET", path, None).await?;
    if !status.is_success() {
        return Err(unavailable());
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };

    #[tokio::test]
    async fn sequential_calls_reuse_the_configured_unix_socket() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("engine.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let client = client(path.as_os_str());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(stream);
            for _ in 0..2 {
                let mut line = String::new();
                loop {
                    line.clear();
                    assert!(socket.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                socket
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .await
                    .unwrap();
            }
        });
        timeout(Duration::from_secs(5), async {
            for _ in 0..2 {
                let reply = client
                    .get("http://docker/info".parse().unwrap())
                    .await
                    .unwrap();
                assert_eq!(
                    to_bytes(Body::new(reply.into_body()), 2).await.unwrap(),
                    "{}"
                );
            }
            server.await.unwrap();
        })
        .await
        .unwrap();
    }
}
