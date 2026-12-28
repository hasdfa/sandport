use super::{Server, command, decode};
use axum::http::Request;
use std::{fs, time::Duration};
use tempfile::TempDir;
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

const URL: &str = "SANDPORT_DATABASE_URL";

async fn refused(dir: &TempDir, url: &str, reason: &str) {
    let (mut cmd, _) = command(dir, &Uuid::new_v4().to_string(), "docker");
    cmd.env(URL, url);
    let output = timeout(
        Duration::from_secs(8),
        Command::from(cmd).kill_on_drop(true).output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!output.status.success());
    let msg = String::from_utf8_lossy(&output.stderr);
    assert!(!msg.contains("fake-password"));
    assert!(msg.contains(reason), "{msg}");
}

#[tokio::test]
async fn bad_configuration_cannot_print_secrets_or_silently_select_sqlite() {
    let dir = TempDir::new().unwrap();
    refused(&dir, "", "SANDPORT_DATABASE_URL").await;
    refused(
        &dir,
        "mysql://user:fake-password@localhost",
        "SANDPORT_DATABASE_URL",
    )
    .await;
    refused(
        &dir,
        "postgres://user:fake-password@localhost/db?sslmode=nope",
        "Invalid PostgreSQL",
    )
    .await;
    let server = Server::start_with(&dir, "docker", |cmd| {
        cmd.env("PATH", dir.path());
    })
    .await;
    assert_eq!(diagnostics(&server).await["database"], "sqlite");
}

pub(super) async fn diagnostics(server: &Server) -> serde_json::Value {
    let url = server.base.replace("/sandboxes", "/diagnostics");
    assert_eq!(server.send(Request::get(&url), "").await.status(), 401);
    let res = server
        .send(
            Request::get(&url).header("authorization", format!("Bearer {}", server.key)),
            "",
        )
        .await;
    assert_eq!(res.status(), 200);
    let value = decode(&res);
    assert!(!value.to_string().contains(&server.key));
    value
}

#[tokio::test]
async fn rejects_reservations_before_trying_to_allocate_any_docker_resources() {
    let dir = TempDir::new().unwrap();
    let server = Server::start_with(&dir, "docker", |cmd| {
        cmd.env("SANDPORT_DOCKER_CLI", "1")
            .env("PATH", dir.path())
            .args([
                "--max-cpu",
                "1",
                "--max-memory-mb",
                "512",
                "--disk-quota-gb",
                "2",
            ]);
    })
    .await;
    for body in [
        r#"{"cpu":2,"ram_mb":256}"#,
        r#"{"cpu":1,"ram_mb":513}"#,
        r#"{"cpu":1,"ram_mb":256,"disk_gb":3}"#,
    ] {
        assert_eq!(server.api("POST", "", body, 409).await["code"], "capacity");
    }
    use std::os::unix::fs::PermissionsExt;
    let cli = dir.path().join("docker");
    fs::write(&cli,r#"#!/bin/sh
set -eu
case "$1" in
    info) if [ -e xfs ]; then echo 'overlay2 [["Backing Filesystem","xfs"]]'; else echo 'overlayfs [["driver-type","io.containerd.snapshotter.v1"]]'; fi ;;
    create) echo "$@" > create-args; echo "Error response from daemon: storage-opt size rejected by driver" >&2; exit 1 ;;
    inspect) echo "No such object" >&2; exit 1 ;;
    network) : ;;
    *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let valid = r#"{"cpu":1,"ram_mb":256,"disk_gb":1}"#;
    assert_eq!(
        server.api("POST", "", valid, 503).await["code"],
        "quota_unavailable"
    );
    assert!(!dir.path().join("create-args").exists());
    fs::write(dir.path().join("xfs"), "").unwrap();
    assert_eq!(
        server.api("POST", "", valid, 503).await["code"],
        "quota_unavailable"
    );
    assert!(
        fs::read_to_string(dir.path().join("create-args"))
            .unwrap()
            .contains("--storage-opt size=1G")
    );
    let status = diagnostics(&server).await;
    assert_eq!(status["database"], "sqlite");
    assert_eq!(status["reserved"]["sandboxes"], 0);
    assert_eq!(status["limits"]["memory_mb"], 512);
    assert_eq!(status["limits"]["cpu"], 1);
    assert_eq!(status["limits"]["disk_gb"], 2);
}

#[tokio::test]
#[ignore = "requires a dedicated empty SANDPORT_TEST_DATABASE_URL and user namespaces"]
async fn sqlite_to_postgres_and_offline_restore_to_sqlite() {
    let url = std::env::var("SANDPORT_TEST_DATABASE_URL")
        .expect("Use a new empty PostgreSQL database for each run");
    let dir = TempDir::new().unwrap();
    let server = Server::start(&dir, "local").await;
    let (status, first) = server.create("pre-migration", "{}").await;
    assert_eq!(status, 201);
    let id = first["id"].as_str().unwrap();
    let path = format!("/{id}");
    let exec = format!("{path}/exec");
    server
        .api(
            "POST",
            &exec,
            r#"{"cmd":"echo before > /workspace/file"}"#,
            200,
        )
        .await;
    drop(server);
    let start = || {
        Server::start_with(&dir, "local", |cmd| {
            cmd.env(URL, &url);
        })
    };
    let server = start().await;
    assert_eq!(diagnostics(&server).await["database"], "postgres");
    assert_eq!(server.create("pre-migration", "{}").await.1["id"], id);
    let reply = server
        .api(
            "POST",
            &exec,
            r#"{"cmd":"test -z \"$SANDPORT_DATABASE_URL\" && echo after >> /workspace/file"}"#,
            200,
        )
        .await;
    assert_eq!(reply["result"]["exit_code"], 0);
    server
        .api("PATCH", &path, r#"{"name":"from-postgres"}"#, 200)
        .await;
    server.api("POST", &format!("{path}/stop"), "", 200).await;
    drop(server);
    refused(&dir, "sqlite", "original SANDPORT_DATABASE_URL").await;
    let server = start().await;
    assert_eq!(server.api("GET", &path, "", 200).await["state"], "stopped");
    let (code, extra) = server.create("post-migration", "{}").await;
    assert_eq!(code, 201);
    server
        .api(
            "DELETE",
            &format!("/{}", extra["id"].as_str().unwrap()),
            "",
            200,
        )
        .await;
    drop(server);

    for flag in ["--backup", "--verify-backup", "--restore"] {
        if flag == "--restore" {
            fs::rename(dir.path().join("data"), dir.path().join("source")).unwrap();
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sandport"));
        cmd.current_dir(&dir)
            .env_clear()
            .args(["--data", "data", flag, "portable.tar"]);
        if flag == "--backup" {
            cmd.env(URL, &url);
        }
        let output = timeout(Duration::from_secs(10), cmd.kill_on_drop(true).output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{flag}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let server = Server::start(&dir, "local").await;
    assert_eq!(diagnostics(&server).await["database"], "sqlite");
    let list = server.api("GET", "", "", 200).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["name"], "from-postgres");
    assert_eq!(list[0]["state"], "stopped");
    let file = server
        .api(
            "POST",
            &format!("{exec}?resume=true"),
            r#"{"cmd":"cat /workspace/file"}"#,
            200,
        )
        .await;
    assert_eq!(file["result"]["stdout"], "before\nafter\n");
    server.api("DELETE", &path, "", 200).await;
}
