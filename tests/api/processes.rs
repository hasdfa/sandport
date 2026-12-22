use super::{
    Server,
    backends::{IMAGE_CAP_MASK, PROFILE_STATUS, assert_profile},
};
use axum::{body::Body, http::Request};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

async fn launch(server: &Server, root: &str, body: Value) -> String {
    let v = server.api("POST", root, &body.to_string(), 201).await;
    assert!(v["pid"].as_u64().unwrap() > 1);
    format!("{root}/{}", v["handle"].as_str().unwrap())
}

async fn wait(server: &Server, path: &str) -> Value {
    let v = server
        .api("GET", &format!("{path}?wait_ms=5000"), "", 200)
        .await;
    assert_eq!(v["running"], false, "{v}");
    v
}

pub(super) async fn verify_process_profile(server: &Server, id: &str) {
    let root = format!("/{id}/processes");
    for pty in [false, true] {
        let path = launch(server, &root, json!({"cmd":PROFILE_STATUS,"pty":pty})).await;
        assert_eq!(wait(server, &path).await["exit_code"], 0);
        let logs = server.api("GET", &format!("{path}/logs"), "", 200).await;
        assert_profile(
            logs["stdout"].as_str().unwrap(),
            IMAGE_CAP_MASK,
            IMAGE_CAP_MASK,
            "1",
        );
    }
}

async fn terminal(server: &Server, id: &str) {
    let url = format!(
        "{}/{id}/terminal?cols=91&rows=35",
        server.base.replace("http://", "ws://")
    );
    let mut req = url.into_client_request().unwrap();
    req.headers_mut().insert(
        "authorization",
        format!("Bearer {}", server.key).parse().unwrap(),
    );
    let (mut socket, _) = connect_async(req).await.unwrap();
    socket
        .send(Message::Text(
            r#"{"type":"resize","cols":121,"rows":48}"#.into(),
        ))
        .await
        .unwrap();
    socket
        .send(Message::Binary(
            b"echo $$ >/workspace/ptypid; stty size; tty\n"
                .to_vec()
                .into(),
        ))
        .await
        .unwrap();
    let mut text = String::new();
    while !text.contains("48 121") || !text.contains("/dev/pts/") {
        let msg = socket.next().await.unwrap().unwrap();
        assert!(msg.is_binary(), "{msg:?}, output {text}");
        text.push_str(&String::from_utf8_lossy(&msg.into_data()));
    }
    socket.close(None).await.unwrap();
    let list = server
        .api("GET", &format!("/{id}/processes"), "", 200)
        .await;
    let handle = list["procs"].as_array().unwrap().last().unwrap()["handle"]
        .as_str()
        .unwrap();
    let info = wait(server, &format!("/{id}/processes/{handle}")).await;
    assert_eq!(info["pty"], true);
}

async fn live_stream(s: &Server, root: &str) {
    let path = launch(s, root, json!({"cmd":"printf ready; read line; echo done"})).await;
    let req = s
        .request("GET", &format!("{path}/stream"))
        .body(Body::empty())
        .unwrap();
    let mut frames = Body::new(s.client.request(req).await.unwrap()).into_data_stream();
    let first = frames.next().await.unwrap().unwrap();
    assert!(std::str::from_utf8(&first).unwrap().contains("ready"));
    s.api("POST", &format!("{path}/stdin"), r#"{"data":"go\n"}"#, 200)
        .await;
    let mut tail = Vec::new();
    while let Some(frame) = frames.next().await {
        tail.extend(frame.unwrap());
    }
    let tail = String::from_utf8(tail).unwrap();
    assert!(
        tail.contains("done") && tail.contains("event: exit"),
        "{tail}"
    );
}

async fn pty_close(s: &Server, root: &str) {
    for (mode, reader) in [("-echo", "cat"), ("raw -echo", "head -c 1")] {
        let cmd = format!("stty {mode} && printf ready && exec {reader}");
        let path = launch(s, root, json!({"cmd":cmd,"pty":true})).await;
        let logs = format!("{path}/logs");
        timeout(Duration::from_secs(5), async {
            while s.api("GET", &logs, "", 200).await["stdout"] != "ready" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let stdin = format!("{path}/stdin");
        let close = r#"{"data":"pending","close":true}"#;
        let output = if mode == "-echo" {
            let ack = s.api("POST", &stdin, close, 200).await;
            assert_eq!(ack, json!({"written":7,"closed":true}));
            "readypending"
        } else {
            let error = s.api("POST", &stdin, close, 409).await;
            assert_eq!(error["code"], "pty_eof_unsupported");
            s.api("POST", &stdin, r#"{"data":"x"}"#, 200).await;
            "readyx"
        };
        assert_eq!(wait(s, &path).await["exit_code"], 0);
        assert_eq!(s.api("GET", &logs, "", 200).await["stdout"], output);
    }
}

async fn retain_until_started(s: &Server, root: &str) {
    let rows = s.api("GET", root, "", 200).await;
    let first = format!("{root}/{}", rows["procs"][0]["handle"].as_str().unwrap());
    for _ in rows["procs"].as_array().unwrap().len()..16 {
        let path = launch(s, root, json!({"cmd":"true"})).await;
        wait(s, &path).await;
    }
    s.api("POST", root, r#"{"cmd":["/does-not-exist"]}"#, 400)
        .await;
    s.api("GET", &first, "", 200).await;
    let path = launch(s, root, json!({"cmd":"true"})).await;
    wait(s, &path).await;
    s.api("GET", &first, "", 404).await;
}

async fn exercise(backend: &str) {
    let dir = TempDir::new().unwrap();
    let s = Server::start(&dir, backend).await;
    s.with_sandbox(async |id| {
        let root = format!("/{id}/processes");
        let unauthorized = Request::get(format!("{}/{id}/terminal", s.base));
        assert_eq!(s.send(unauthorized, "").await.status(), 401);
        s.api("GET", &format!("/{id}/terminal"), "", 400).await;
        s.api("POST", &root, r#"{"cmd":[]}"#, 400).await;
        s.api("POST", &root, r#"{"cmd":"true","cols":0}"#, 400)
            .await;
        s.api("POST", &root, r#"{"cmd":["/does-not-exist"]}"#, 400)
            .await;
        s.api("GET", &format!("{root}/missing"), "", 404).await;

        let path = launch(
            &s,
            &root,
            json!({"cmd":r#"cat; printf '%s:%s' "$PWD" "$MSG" >&2; exit 7"#,
            "cwd":"/workspace","env":{"MSG":"ok"}}),
        )
        .await;
        let info = s.api("GET", &format!("{path}?wait_ms=10"), "", 200).await;
        assert_eq!(info["wait_timed_out"], true);
        assert_eq!(info["timed_out"], false);
        s.api(
            "POST",
            &format!("{path}/resize"),
            r#"{"cols":100,"rows":40}"#,
            409,
        )
        .await;
        s.api("POST", &format!("{path}/signal"), r#"{"signal":0}"#, 400)
            .await;
        let ack = s
            .api(
                "POST",
                &format!("{path}/stdin"),
                r#"{"data":"AP8B","encoding":"base64","close":true}"#,
                200,
            )
            .await;
        assert_eq!(ack, json!({"written":3,"closed":true}));
        assert_eq!(wait(&s, &path).await["exit_code"], 7);
        let logs = s
            .api("GET", &format!("{path}/logs?encoding=base64"), "", 200)
            .await;
        assert_eq!(logs["stdout"], "AP8B");
        assert_eq!(logs["stdout_offset"], 3);
        assert_eq!(logs["drained"], true);
        let logs = s
            .api("GET", &format!("{path}/logs?stdout_offset=3"), "", 200)
            .await;
        assert_eq!(logs["stdout"], "");
        assert_eq!(logs["stderr"], "/workspace:ok");
        let res = s
            .send(
                s.request("GET", &format!("{path}/stream?encoding=base64")),
                "",
            )
            .await;
        assert_eq!(res.headers()["content-type"], "text/event-stream");
        let stream = std::str::from_utf8(res.body()).unwrap();
        for expected in ["event: stdout", "AP8B", "event: stderr", "event: exit"] {
            assert!(stream.contains(expected), "{stream}");
        }

        let path = launch(&s, &root, json!({"cmd":["sleep","60"],"timeout_ms":100})).await;
        let info = wait(&s, &path).await;
        assert_eq!(info["timed_out"], true);
        assert_eq!(info["signal"], 9);
        let path = launch(&s, &root, json!({"cmd":["sleep","60"]})).await;
        let ack = s
            .api(
                "POST",
                &format!("{path}/signal"),
                r#"{"signal":"SIGTERM"}"#,
                200,
            )
            .await;
        assert_eq!(ack["signal"], 15);
        assert_eq!(wait(&s, &path).await["exit_code"], 143);
        let path = launch(&s, &root, json!({"cmd":"sleep 60 & wait"})).await;
        s.api("DELETE", &path, "", 200).await;
        assert_eq!(wait(&s, &path).await["exit_code"], 137);

        let path = launch(
            &s,
            &root,
            json!({"cmd":"test -t 0 && read line && stty size >&2","pty":true}),
        )
        .await;
        s.api(
            "POST",
            &format!("{path}/resize"),
            r#"{"cols":112,"rows":39}"#,
            200,
        )
        .await;
        s.api(
            "POST",
            &format!("{path}/stdin"),
            r#"{"data":"hello\n"}"#,
            200,
        )
        .await;
        assert_eq!(wait(&s, &path).await["exit_code"], 0);
        let logs = s.api("GET", &format!("{path}/logs"), "", 200).await;
        assert_eq!(logs["stderr"], "");
        assert!(
            logs["stdout"].as_str().unwrap().contains("39 112"),
            "{logs}"
        );
        timeout(Duration::from_secs(8), terminal(&s, id))
            .await
            .unwrap();
        if backend == "docker" {
            let res = s.api("POST",&format!("/{id}/exec"),
                r#"{"cmd":"pid=$(cat /workspace/ptypid); while kill -0 $pid 2>/dev/null; do sleep 0.1; done","timeout_ms":3000}"#,200).await;
            assert_eq!(res["result"]["exit_code"],0);
        }
        timeout(Duration::from_secs(8), live_stream(&s, &root)).await.unwrap();
        pty_close(&s, &root).await;
        retain_until_started(&s, &root).await;

        let path = launch(&s, &root, json!({"cmd":"head -c 270000 /dev/zero"})).await;
        assert_eq!(wait(&s, &path).await["stdout_len"], 270000);
        let logs = s.api("GET", &format!("{path}/logs?limit=1"), "", 200).await;
        assert_eq!(logs["stdout_dropped"], 270000 - 262144);
        assert_eq!(logs["stdout_offset"], 270001 - 262144);
        let path = launch(&s, &root, json!({"cmd":"sleep 60"})).await;
        s.api("POST", &format!("/{id}/stop"), "", 200).await;
        s.api("GET", &path, "", 409).await;
        s.api("POST", &format!("/{id}/start"), "", 200).await;
        s.api("GET", &path, "", 404).await;
        assert_eq!(s.api("GET", &root, "", 200).await, json!({"procs":[]}));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires unprivileged user namespaces and devpts"]
async fn local_processes() {
    exercise("local").await;
}

#[tokio::test]
#[ignore = "requires a static binary, Docker and alpine:3.22"]
async fn docker_processes() {
    exercise("docker").await;
}
