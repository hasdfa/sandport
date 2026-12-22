use super::{Server, command, database::diagnostics};
use futures_util::FutureExt;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use std::{panic::AssertUnwindSafe, time::Duration};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

#[tokio::test]
async fn pool_requires_default_shape_and_local_engine() {
    for flags in [
        &["--max-memory-mb", "4095"][..],
        &["--max-cpu", "1"],
        &["--template", "custom"],
        &["--live-mounts"],
        &[],
    ] {
        let dir = TempDir::new().unwrap();
        let (mut cmd, _) = command(&dir, &Uuid::new_v4().to_string(), "docker");
        cmd.args(["--warm-pool", "1"]).args(flags);
        if flags.is_empty() {
            cmd.env("SANDPORT_DOCKER_CLI", "1");
        }
        let output = timeout(
            Duration::from_secs(5),
            tokio::process::Command::from(cmd)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Warm pool"));
    }
}

async fn ready(server: &Server, dir: &TempDir) -> String {
    timeout(Duration::from_secs(20), async {
        loop {
            let status = diagnostics(server).await;
            if status["warm_pool"]["ready"] == 1 {
                assert_eq!(
                    status["reserved"],
                    json!({"sandboxes":1,"cpu":2,"memory_mb":4096})
                );
                assert_eq!(status["states"], json!({}));
                let id = dir
                    .path()
                    .join("data/boxes")
                    .read_dir()
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name()
                    .into_string()
                    .unwrap();
                server.api("GET", &format!("/{id}"), "", 404).await;
                assert_eq!(server.api("GET", "", "", 200).await, json!([]));
                return id;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("warm pool did not refill")
}

#[tokio::test]
#[ignore = "requires a static binary, Docker and alpine:3.22"]
async fn single_use_hidden_spares_respect_admission_and_recover_after_crash() {
    let dir = TempDir::new().unwrap();
    let start = || {
        Server::start_with(&dir, "docker", |cmd| {
            cmd.args(["--warm-pool", "1", "--max-sandboxes", "1"]);
        })
    };
    let server = start().await;
    let before = ready(&server, &dir).await;
    drop(server);
    let mut server = start().await;
    let result = AssertUnwindSafe(async {
        let spare = ready(&server, &dir).await;
        assert_ne!(before, spare);
        assert!(!dir.path().join("data/boxes").join(&before).exists());
        let (a, b) = tokio::join!(
            server.create("same-warm-request", "{}"),
            server.create("same-warm-request", "{}")
        );
        assert!(matches!((a.0, b.0), (200, 201) | (201, 200)));
        assert_eq!(a.1["id"], spare);
        assert_eq!(b.1["id"], spare);
        server.api("POST", "", "{}", 409).await;
        let path = format!("/{spare}");
        server
            .api(
                "POST",
                &format!("{path}/exec"),
                r#"{"cmd":"touch /workspace/marker"}"#,
                200,
            )
            .await;
        server.api("DELETE", &path, "", 200).await;
        let idle = ready(&server, &dir).await;
        assert_ne!(idle, spare);
        let row = server
            .api("POST", "", r#"{"cpu":1,"env":{"HELLO":"yes"}}"#, 201)
            .await;
        assert_ne!(row["id"], idle);
        let path = format!("/{}", row["id"].as_str().unwrap());
        let output = server
            .api(
                "POST",
                &format!("{path}/exec"),
                r#"{"cmd":"test ! -f /workspace/marker && echo $HELLO"}"#,
                200,
            )
            .await;
        assert_eq!(output["result"]["stdout"], "yes\n");
        server.api("DELETE", &path, "", 200).await;
        ready(&server, &dir).await;
    })
    .catch_unwind()
    .await;
    for row in server.api("GET", "", "", 200).await.as_array().unwrap() {
        server
            .api(
                "DELETE",
                &format!("/{}", row["id"].as_str().unwrap()),
                "",
                200,
            )
            .await;
    }
    kill_process(Pid::from_child(&server.child), Signal::TERM).unwrap();
    timeout(Duration::from_secs(20), async {
        while server.child.try_wait().unwrap().is_none() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(server.child.wait().unwrap().success());
    assert_eq!(dir.path().join("data/boxes").read_dir().unwrap().count(), 0);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
#[ignore = "requires a static binary, Docker and alpine:3.22"]
async fn metrics_are_coalesced_refreshed_and_invalidated_on_stop() {
    let dir = TempDir::new().unwrap();
    let server = Server::start(&dir, "docker").await;
    server
        .with_sandbox(async |id| {
            let path = format!("/{id}/metrics");
            let read = || server.api("GET", &path, "", 200);
            let (a, b) = tokio::join!(read(), read());
            assert_eq!(a["ts"], b["ts"]);
            assert!(a["cpu_pct"].is_number() && a["mem_used_mb"].is_number());
            assert_eq!(a["mem_limit_mb"].as_f64(), Some(4096.));
            sleep(Duration::from_secs(6)).await;
            let refreshed = read().await;
            assert_ne!(refreshed["ts"], a["ts"]);
            server.api("POST", &format!("/{id}/stop"), "", 200).await;
            let stopped = read().await;
            assert_eq!(stopped["ts"], read().await["ts"]);
            assert_eq!(stopped["state"], "stopped");
            assert!(stopped["cpu_pct"].is_null() && stopped["mem_used_mb"].is_null());
            server.api("POST", &format!("/{id}/start"), "", 200).await;
            assert_ne!(read().await["ts"], refreshed["ts"]);
        })
        .await;
}

#[tokio::test]
#[ignore = "requires a static binary, Docker and alpine:3.22"]
async fn docker_events_update_inventory_without_inspection_requests() {
    let dir = TempDir::new().unwrap();
    let server = Server::start(&dir, "docker").await;
    server
        .with_sandbox(async |id| {
            for (command, state, paused) in
                [("pause", "stopped", true), ("unpause", "running", false)]
            {
                let result = tokio::process::Command::new("docker")
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", dir.path())
                    .args([command, &format!("sandport-{id}")])
                    .output()
                    .await
                    .unwrap();
                assert!(result.status.success());
                // Inventory never inspects Docker on demand. The periodic sweep runs every ten seconds.
                timeout(Duration::from_secs(4), async {
                    loop {
                        let list = server.api("GET", "", "", 200).await;
                        if list[0]["state"] == state && list[0]["memory_saved"] == paused {
                            break;
                        }
                        sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("Docker event did not reach inventory");
            }
        })
        .await;
}
