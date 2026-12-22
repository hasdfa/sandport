use super::{Server, decode};
use axum::body::Bytes;
use futures_util::{StreamExt, stream};
use std::time::Instant;
use tempfile::TempDir;

async fn operation(server: &Server, id: &str, i: usize, payload: &Bytes) {
    match i % 4 {
        0 => {
            let list = server.api("GET", "", "", 200).await;
            assert_eq!(list[0]["id"], id);
        }
        1 => {
            let detail = server.api("GET", &format!("/{id}"), "", 200).await;
            assert_eq!(detail["state"], "running");
            assert_eq!(detail["id"], id);
        }
        2 => {
            let result = server
                .api(
                    "POST",
                    &format!("/{id}/exec"),
                    r#"{"cmd":"printf ok"}"#,
                    200,
                )
                .await;
            assert_eq!(result["result"]["exit_code"], 0);
            assert_eq!(result["result"]["stdout"], "ok");
        }
        _ => {
            let path = format!("?path=/workspace/check-{i}");
            let put = server.request("PUT", &format!("/{id}/files/atomic{path}"));
            let reply = server.send(put, payload.clone()).await;
            assert_eq!(reply.status(), 200);
            assert_eq!(decode(&reply)["bytes"], payload.len());
            let get = server.request("GET", &format!("/{id}/files{path}"));
            let reply = server.send(get, "").await;
            assert_eq!(reply.status(), 200);
            assert_eq!(reply.body(), payload);
        }
    }
}

#[tokio::test]
#[ignore = "benchmark requires unprivileged user namespaces, a static binary, Docker and alpine:3.22"]
async fn mixed() {
    let payload: Bytes = (0..=255u8).cycle().take(65536).collect::<Vec<_>>().into();
    println!("backend,round,operations,elapsed_ms,ops_per_sec,p50_ms,p95_ms,peak_rss_kib");
    for round in 1..=6 {
        for backend in ["docker", "local"] {
            let dir = TempDir::new().unwrap();
            let server = Server::start(&dir, backend).await;
            server
                .with_sandbox(async |id| {
                    for i in 0..4 {
                        operation(&server, id, i, &payload).await;
                    }
                    let count = if backend == "docker" { 80 } else { 240 };
                    let begin = Instant::now();
                    let mut times: Vec<_> = stream::iter(0..count)
                        .map(|i| {
                            let task = operation(&server, id, i, &payload);
                            async move {
                                let start = Instant::now();
                                task.await;
                                start.elapsed().as_secs_f64() * 1000.0
                            }
                        })
                        .buffer_unordered(4)
                        .collect()
                        .await;
                    let seconds = begin.elapsed().as_secs_f64();
                    times.sort_by(f64::total_cmp);
                    let percentile = |p: usize| times[(count * p).div_ceil(100) - 1];
                    let status =
                        std::fs::read_to_string(format!("/proc/{}/status", server.child.id()))
                            .unwrap();
                    let peak: usize = status
                        .lines()
                        .find(|line| line.starts_with("VmHWM:"))
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .parse()
                        .unwrap();
                    println!(
                        "{backend},{round},{count},{:.3},{:.3},{:.3},{:.3},{peak}",
                        seconds * 1000.0,
                        count as f64 / seconds,
                        percentile(50),
                        percentile(95)
                    );
                })
                .await;
        }
    }
}
