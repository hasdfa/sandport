//! Opt-in integration with a real, operator-supplied Kortix agent and entrypoint.
mod harness;
mod model;

use harness::Server;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufRead, BufReader},
    process::Child,
    thread::sleep,
    time::Duration,
};
use uuid::Uuid;

struct Events(Child);

impl Drop for Events {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn turn(
    server: &Server,
    base: &str,
    headers: &str,
    session: &str,
    model: &str,
    prompt: &str,
) -> String {
    let mut stream = Events(server.events(&format!("{base}/global/event"), headers));
    let mut events = BufReader::new(stream.0.stdout.take().unwrap())
        .lines()
        .filter_map(|line| {
            let line = line.unwrap();
            let data = line.strip_prefix("data:")?;
            Some(serde_json::from_str::<Value>(data).unwrap())
        });
    assert_eq!(
        events.next().expect("event stream unavailable")["type"],
        "server.connected"
    );
    let body = json!({"parts":[{"type":"text","text":prompt}],
        "model":{"providerID":"kortix","modelID":model}});
    server.request(
        "POST",
        &format!("{base}/session/{session}/prompt_async"),
        headers,
        Some(&body),
        204,
    );
    let mut output = String::new();
    let mut tool = false;
    for event in events {
        let props = &event["properties"];
        if props["sessionID"] != session {
            continue;
        }
        match event["type"].as_str().unwrap() {
            "message.part.delta" if props["field"] == "text" => {
                output.push_str(props["delta"].as_str().unwrap())
            }
            "message.part.updated"
                if props["part"]["tool"] == "write"
                    && props["part"]["state"]["status"] == "completed" =>
            {
                tool = true
            }
            "session.error" => panic!("agent reported a turn error"),
            "session.idle" => {
                if model == model::FIXTURE {
                    assert!(tool, "agent did not complete its write tool");
                    assert_eq!(output, model::REPLY);
                }
                assert!(!output.trim().is_empty(), "missing assistant text deltas");
                return output;
            }
            _ => {}
        }
    }
    panic!("turn did not reach idle")
}

fn check_agent(server: &Server, id: &str, link: &Value, first: bool, real: &mut Option<String>) {
    let base = format!("/preview/{id}/8000");
    assert!(
        link["url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}{base}?t=", server.origin))
    );
    let headers = server.headers(id, link);
    let health = format!("{base}/kortix/health");
    server.request("GET", &health, "", None, 403);
    for attempt in 0..180 {
        let reply = server.request("GET", &health, &headers, None, 0);
        if reply["runtimeReady"] == true {
            break;
        }
        assert!(attempt < 179, "agent failed to reach runtimeReady");
        sleep(Duration::from_millis(250));
    }
    let sessions = server.request("GET", &format!("{base}/session"), &headers, None, 200);
    let session = sessions[0]["id"].as_str().unwrap();
    if first {
        turn(
            server,
            &base,
            &headers,
            session,
            model::FIXTURE,
            "Save a note to sandport.txt.",
        );
        eprintln!("Kortix received a streamed tool request, wrote the file and streamed the reply");
        if env::var_os("SANDPORT_TEST_MODEL_URL").is_some() {
            let name = env::var("SANDPORT_TEST_MODEL").unwrap();
            *real = Some(turn(
                server,
                &base,
                &headers,
                session,
                &name,
                "What is 4 + 3? Reply with only the answer.",
            ));
            eprintln!("Local model {name} streamed a reply through the agent");
        }
    }
    let transcript = server.request(
        "GET",
        &format!("{base}/session/{session}/message"),
        &headers,
        None,
        200,
    );
    for text in [Some(model::REPLY), real.as_deref()].into_iter().flatten() {
        assert!(
            transcript
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["info"]["role"] == "assistant"
                    && m["parts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|p| p["type"] == "text" && p["text"] == text)),
            "assistant reply missing from transcript"
        );
    }
    for (cmd, expected) in [
        (json!(["id", "-u"]), "1000"),
        (json!(["cat", model::FILE]), model::NOTE),
    ] {
        let result = server.api(
            "POST",
            &format!("/v1/sandboxes/{id}/exec"),
            Some(&json!({"cmd":cmd,"timeout_ms":10000})),
            200,
        );
        assert_eq!(result["result"]["exit_code"], 0);
        assert_eq!(
            result["result"]["stdout"].as_str().unwrap().trim(),
            expected
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires KORTIX_AGENT_BIN, KORTIX_ENTRYPOINT, Docker, redis:8, musl, openssl and curl"]
async fn isolated_agent() {
    let mut server = Server::start();
    let template = server.build();
    let socket = server.volume("test-model").join("model.sock");
    let (gateway, inference) = model::serve(&socket);
    server.volume("test-workspace");
    let session = Uuid::new_v4().to_string();
    let mut real = None;
    let expose = json!({"port":8000,"public":false,"ttl_seconds":86400});
    for attempt in 1..=2 {
        let row=server.create(&json!({
            "template":template,"name":format!("session-{attempt}"),"type":"ephemeral",
            "auto_stop_minutes":60,"auto_resume":false,"backup_interval_min":0,"expose":[expose],
            "metadata":{"kortix.managed":"test","kortix.sandbox_id":session,"kortix.workload":"session"},
            "volumes":{"/workspace":{"volume":"test-workspace","share":"private"},
                       "/fixture":{"volume":"test-model","share":"private","read_only":true}},
            "envVars":{"KORTIX_TOKEN":server.agent_key,"KORTIX_WORKSPACE_VOLUME":"1",
                "KORTIX_SESSION_ID":session, "KORTIX_PI_STATE_DIR":"/workspace/.pi",
                "KORTIX_MODEL":format!("kortix/{}",model::FIXTURE),
                "KORTIX_API_URL":"http://127.0.0.1:8008/v1","KORTIX_LLM_BASE_URL":"http://127.0.0.1:8009/v1"}
        }));
        let id = row["id"].as_str().unwrap();
        let path = format!("/v1/sandboxes/{id}");
        check_agent(&server, id, &row["exposed"][0], attempt == 1, &mut real);
        if attempt == 1 {
            if real.is_some() {
                inference
                    .try_recv()
                    .expect("local model did not receive the second turn");
            }
            server.api("POST", &format!("{path}/stop"), None, 200);
            assert_eq!(server.api("GET", &path, None, 200)["state"], "stopped");
            let headers = server.headers(id, &row["exposed"][0]);
            server.request(
                "GET",
                &format!("/preview/{id}/8000/kortix/health"),
                &headers,
                None,
                409,
            );
            server.api("POST", &format!("{path}/start"), None, 200);
            let link = server.api("POST", &format!("{path}/expose"), Some(&expose), 200);
            check_agent(&server, id, &link, false, &mut real);
            eprintln!("workspace and transcript survived stop and start");
        } else {
            eprintln!("workspace and transcript survived sandbox replacement");
        }
        server.remove(&path, 200);
    }
    gateway.abort();
    let _ = gateway.await;
    fs::remove_file(socket).unwrap();
    server.remove("/v1/volumes/test-model", 204);
    server.remove("/v1/volumes/test-workspace", 204);
    server.remove(&format!("/v1/templates/{template}"), 200);
}
