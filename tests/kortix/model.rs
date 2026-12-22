use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use serde_json::{Value, json};
use std::{env, fs, os::unix::fs::PermissionsExt, path::Path, sync::mpsc};
use tokio::{net::UnixListener, task::JoinHandle};

pub const FILE: &str = "/workspace/sandport.txt";
pub const NOTE: &str = "Written by the Kortix agent";
pub const REPLY: &str = "Workspace saved.";
pub const FIXTURE: &str = "sandport-fixture";

fn scripted(body: &Value) -> Response {
    let tools = body["tools"].as_array().expect("agent tools");
    assert!(tools.iter().any(|t| t["function"]["name"] == "write"));
    let done = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_sandport");
    let (deltas, finish) = if done {
        (
            vec![json!({"content":"Workspace "}), json!({"content":"saved."})],
            "stop",
        )
    } else {
        let args = json!({"path":FILE, "content":NOTE}).to_string();
        (
            vec![
                json!({"tool_calls":[{"index":0,"id":"call_sandport","type":"function",
            "function":{"name":"write","arguments":args}}]}),
            ],
            "tool_calls",
        )
    };
    let mut stream = String::new();
    for delta in [json!({"role":"assistant"})]
        .into_iter()
        .chain(deltas)
        .chain([json!({})])
    {
        let chunk = json!({"id":"chatcmpl-sandport","object":"chat.completion.chunk","created":1,
            "model":FIXTURE,"choices":[{"index":0,"delta":delta,
                "finish_reason":delta.as_object().unwrap().is_empty().then_some(finish)}]});
        stream.push_str(&format!("data: {chunk}\n\n"));
    }
    stream.push_str("data: [DONE]\n\n");
    ([("content-type", "text/event-stream")], stream).into_response()
}

async fn chat(State(ack): State<mpsc::Sender<()>>, Json(body): Json<Value>) -> Response {
    assert_eq!(body["stream"], true);
    if body["model"] == FIXTURE {
        return scripted(&body);
    }
    let Ok(base) = env::var("SANDPORT_TEST_MODEL_URL") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    assert_eq!(body["model"], env::var("SANDPORT_TEST_MODEL").unwrap());
    // The local inference process gets the agent's messages, never its credentials or tools.
    let request = Request::post(format!("{base}/chat/completions"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"model":body["model"], "messages":body["messages"],
            "stream":true, "max_tokens":128, "temperature":0.1})
            .to_string(),
        ))
        .unwrap();
    let client = Client::builder(TokioExecutor::new()).build_http::<Body>();
    let reply = client
        .request(request)
        .await
        .expect("test model unavailable");
    assert_eq!(reply.status(), 200);
    ack.send(()).unwrap();
    reply.map(Body::new)
}

pub fn serve(path: &Path) -> (JoinHandle<()>, mpsc::Receiver<()>) {
    let socket = UnixListener::bind(path).unwrap();
    // The guest runs as UID 1000. Only this private test volume exposes the socket.
    fs::set_permissions(path, fs::Permissions::from_mode(0o666)).unwrap();
    let mut models = json!({ (FIXTURE): {"name":"Fixture"} });
    if let Ok(base) = env::var("SANDPORT_TEST_MODEL_URL") {
        let port = base.parse::<axum::http::Uri>().unwrap().port_u16().unwrap();
        assert_eq!(
            base,
            format!("http://127.0.0.1:{port}/v1"),
            "use a dedicated loopback model"
        );
        let name = env::var("SANDPORT_TEST_MODEL").expect("set SANDPORT_TEST_MODEL");
        assert_ne!(name, FIXTURE);
        models[&name] = json!({"name":name, "limit":{"context":32768,"output":128}});
    }
    let (ack, received) = mpsc::channel();
    let app = Router::new()
        .route(
            "/v1/models",
            get(move || async move { Json(json!({"models":models})) }),
        )
        .route("/v1/chat/completions", post(chat))
        .with_state(ack);
    (
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() }),
        received,
    )
}
