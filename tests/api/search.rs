use super::Server;
use axum::body::{Body, Bytes};
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;

async fn events_until<E: std::fmt::Debug>(
    stream: &mut (impl Stream<Item = Result<Bytes, E>> + Unpin),
    event: &str,
) -> String {
    timeout(Duration::from_secs(5), async {
        let mut events = String::new();
        loop {
            let frame = stream.next().await.expect("early EOF").unwrap();
            events.push_str(std::str::from_utf8(&frame).unwrap());
            if events.split("\n\n").any(|part| part.starts_with(event)) && events.ends_with("\n\n")
            {
                return events;
            }
        }
    })
    .await
    .expect("watch stalled")
}

async fn check(backend: &str) {
    let dir = TempDir::new().unwrap();
    let server = Server::start(&dir, backend).await;
    server
        .with_sandbox(async |id| check_files(&server, id).await)
        .await;
}

async fn check_files(server: &Server, id: &str) {
    let files = format!("/{id}/files");
    let setup = json!({"cmd": ["sh", "-ec", r#"
            cd /workspace
            mkdir -p d/sub
            printf 'old1 old2\nmore\nold3\n' >d/sub/a.txt
            chmod 751 d/sub/a.txt
            printf 'old4' >d/b.md
            printf 'old5\000' >d/binary
            ln -s sub d/link
            ln -s b.md d/symlink.txt
            mkfifo d/fifo
        "#]});
    let output = server
        .api("POST", &format!("/{id}/exec"), &setup.to_string(), 200)
        .await;
    assert_eq!(output["result"]["exit_code"], 0, "{output}");
    let find = format!("{files}/find?path=/workspace/d&pattern=*.txt");
    let grep = format!("{files}/grep?path=/workspace/d&pattern=old[0-9]");
    assert_eq!(
        server.api("GET", &find, "", 200).await["matches"],
        json!(["/workspace/d/sub/a.txt"])
    );
    assert_eq!(
        server.api("GET", &format!("{grep}&max=1"), "", 200).await["lines"],
        json!(["/workspace/d/b.md:1:old4"])
    );
    let replace =
        json!({"path":"/workspace/d","glob":"*.txt","find":"old([0-9])","replace":r"new\1-&"});
    assert_eq!(
        server
            .api(
                "POST",
                &format!("{files}/replace"),
                &replace.to_string(),
                200
            )
            .await,
        json!({"ok":true, "stdout":"", "stderr":""})
    );
    assert_eq!(
        server.api("GET", &grep, "", 200).await["lines"],
        json!([
            "/workspace/d/b.md:1:old4",
            "/workspace/d/sub/a.txt:1:new1-old1 new2-old2",
            "/workspace/d/sub/a.txt:3:new3-old3"
        ])
    );
    assert_eq!(
        server
            .api(
                "GET",
                &format!("{files}/stat?path=/workspace/d/sub/a.txt"),
                "",
                200
            )
            .await["mode"],
        0o751
    );
    for bad in [
        "grep?path=/workspace/d&pattern=[",
        "find?max=0",
        "find?path=../",
        "find?path=/workspace/d/link",
        "watch?interval_ms=10",
        "watch?max_seconds=0",
    ] {
        server.api("GET", &format!("{files}/{bad}"), "", 400).await;
    }
    check_watch(server, id, &files).await;
}

async fn check_watch(server: &Server, id: &str, files: &str) {
    let watch = format!("{files}/watch?path=/workspace/d&interval_ms=100");
    server
        .api(
            "GET",
            &format!("{files}/watch?path=/workspace/missing"),
            "",
            404,
        )
        .await;
    let finite = server
        .send(server.request("GET", &format!("{watch}&max_seconds=1")), "")
        .await;
    assert_eq!(finite.status(), 200);
    let events = std::str::from_utf8(finite.body()).unwrap();
    assert!(events.starts_with("event: ready"));
    assert!(events.contains("event: heartbeat"));
    let req = server
        .request("GET", &format!("{watch}&max_seconds=30"))
        .body(Body::empty())
        .unwrap();
    let response = timeout(Duration::from_secs(5), server.client.request(req))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut stream = Body::new(response.into_body()).into_data_stream();
    let initial = events_until(&mut stream, "event: ready").await;
    assert!(!initial.contains("event: change"));
    server
        .api(
            "PUT",
            &format!("{files}?path=/workspace/d/new"),
            "watch",
            200,
        )
        .await;
    let changes = events_until(&mut stream, "event: change").await;
    let data = changes
        .split("\n\n")
        .find_map(|s| s.strip_prefix("event: change\ndata: "))
        .unwrap();
    let change: Value = serde_json::from_str(data).unwrap();
    assert_eq!(change["path"], "/workspace/d/new");
    assert_eq!(change["type"], "file");
    assert!(change["ts"].is_number());
    events_until(&mut stream, "event: heartbeat").await;
    server.api("POST", &format!("/{id}/stop"), "", 200).await;
    timeout(Duration::from_secs(3), async {
        while let Some(frame) = stream.next().await {
            frame.unwrap();
        }
    })
    .await
    .expect("stop did not cancel watch");
}

#[tokio::test]
#[ignore = "requires unprivileged user namespaces"]
async fn local_search_replace_and_watch() {
    check("local").await;
}

#[tokio::test]
#[ignore = "requires static binary, Docker and alpine:3.22"]
async fn docker_search_replace_and_watch() {
    check("docker").await;
}
