use super::backends::{IMAGE_CAP_MASK, PROFILE_STATUS, assert_profile};
use super::{Server, decode};
use axum::http::Request;
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use std::io::Write;
use tempfile::TempDir;
use tokio::{
    process::Command,
    time::{Duration, sleep},
};

async fn admin(s: &Server, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_sandport"))
        .env_clear()
        .env("SANDPORT_KEY", &s.key)
        .env("SANDPORT_URL", s.base.trim_end_matches("/v1/sandboxes"))
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(&s.key));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn diagnostics_and_offline_subcommands() {
    let dir = TempDir::new().unwrap();
    let s = Server::start_with(&dir, "docker", |c| {
        c.env("PATH", dir.path());
    })
    .await;
    assert_eq!(admin(&s, &["doctor"]).await["database"], "sqlite");
    assert_eq!(
        admin(&s, &["list", "--limit", "1"]).await,
        json!({"rows":[],"total":0,"limit":1,"offset":0,"has_more":false})
    );
    drop(s);
    for args in [
        vec!["backup", "archive.tar", "--data", "data"],
        vec!["verify-backup", "archive.tar"],
        vec!["restore", "archive.tar", "--data", "restored"],
    ] {
        assert!(
            Command::new(env!("CARGO_BIN_EXE_sandport"))
                .current_dir(dir.path())
                .env_clear()
                .args(args)
                .status()
                .await
                .unwrap()
                .success()
        );
    }
    assert!(dir.path().join("restored/sandport.sqlite3").exists());
}

async fn check_env(backend: &str) {
    let dir = TempDir::new().unwrap();
    let s = Server::start(&dir, backend).await;
    let row = s
        .api(
            "POST",
            "",
            r#"{"env":{"BEFORE":"first","SAME":"yes"},"ttl_seconds":300}"#,
            201,
        )
        .await;
    let id = row["id"].as_str().unwrap();
    let update = format!("/{id}/env");
    let changed = s
        .api(
            "PATCH",
            &update,
            r#"{"env":{"AFTER":"second","BEFORE":null}}"#,
            200,
        )
        .await;
    assert_eq!(changed["env_var_keys"], json!(["AFTER", "SAME"]));
    assert!(!changed.to_string().contains("second"));
    s.api(
        "PATCH",
        &update,
        r#"{"env":{"BAD KEY":"invalid","SAME":null}}"#,
        400,
    )
    .await;
    assert_eq!(admin(&s, &["inspect", id]).await["state"], "running");
    assert_eq!(admin(&s, &["stop", id]).await["state"], "stopped");
    assert!(admin(&s, &["metrics", id]).await["cpu_pct"].is_null());
    drop(s);
    let s = Server::start(&dir, backend).await;
    assert_eq!(admin(&s, &["start", id]).await["state"], "running");
    let v = s
        .api(
            "POST",
            &format!("/{id}/exec"),
            r#"{"cmd":"echo $BEFORE-$SAME-$AFTER"}"#,
            200,
        )
        .await;
    assert_eq!(v["result"]["stdout"], "-yes-second\n");
    let metrics = admin(&s, &["metrics", id]).await;
    assert!(metrics["ts"].is_string());
    if backend == "docker" {
        assert!(
            metrics["cpu_pct"].is_number()
                && metrics["mem_used_mb"].is_number()
                && metrics["disk_used_mb"].is_number(),
            "{metrics}"
        );
        let logs = admin(&s, &["logs", id, "--tail", "10"]).await;
        assert_eq!(logs["source"], "app");
        assert_eq!(logs["lines"], json!([]));
        s.api("GET", &format!("/{id}/logs?tail=0"), "", 400).await;
    }
    s.api("DELETE", &format!("/{id}"), "", 200).await;
}

#[tokio::test]
#[ignore = "requires unprivileged user namespaces"]
async fn local_environment_and_commands() {
    check_env("local").await;
}

#[tokio::test]
#[ignore = "requires Docker and cached alpine:3.22"]
async fn docker_environment_and_commands() {
    check_env("docker").await;
}

pub(super) async fn template(
    s: &Server,
    method: &str,
    path: &str,
    input: &Value,
    status: u16,
) -> Value {
    let url = s.base.replace("/sandboxes", "/templates") + path;
    let req = Request::builder()
        .method(method)
        .uri(url)
        .header("authorization", format!("Bearer {}", s.key));
    let res = s.send(req, input.to_string()).await;
    assert_eq!(res.status(), status, "{:?}", res.body());
    decode(&res)
}

pub(super) async fn upload(s: &Server, content: Vec<u8>) -> Value {
    let grant = template(s, "POST", "/from-build/presign", &json!({}), 200).await;
    assert_eq!(
        s.send(Request::put(grant["upload_url"].as_str().unwrap()), content)
            .await
            .status(),
        200
    );
    grant["context_s3_key"].clone()
}

pub(super) async fn ready(s: &Server, tpl: &Value) {
    let path = format!("/{}", tpl["id"].as_str().unwrap());
    // An isolated build downloads its base image each time.
    for _ in 0..720 {
        let row = template(s, "GET", &path, &Value::Null, 200).await;
        if row["state"] == "ready" {
            return;
        }
        assert_eq!(row["state"], "building", "{row}");
        sleep(Duration::from_millis(250)).await;
    }
    panic!("build timed out")
}

#[tokio::test]
#[ignore = "requires a static binary, Docker BuildKit and cached alpine:3.22"]
async fn docker_incremental_template() {
    let dir = TempDir::new().unwrap();
    let s = Server::start_with(&dir, "docker", |cmd| {
        cmd.arg("--builds");
    })
    .await;
    let gzip = || GzEncoder::new(Vec::new(), Compression::fast());
    let mut tar = tar::Builder::new(gzip());
    let file = b"FROM alpine:3.22\nRUN echo base > /original\nWORKDIR /workspace\n";
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(file.len() as u64);
    tar.append_data(&mut header, "Dockerfile", file.as_slice())
        .unwrap();
    let context = upload(&s, tar.into_inner().unwrap().finish().unwrap()).await;
    let base=template(&s,"POST","/from-build",&json!({"name":"base","context_s3_key":context,"entrypoint":"/.sandport --idle","default_cpu":1}),200).await;
    ready(&s, &base).await;
    let mut data = gzip();
    data.write_all(b"#!/bin/sh\ncat /original\necho patched\n")
        .unwrap();
    let key = upload(&s, data.finish().unwrap()).await;
    let make = |path: &str| json!({"name":"patched","source_template_name":"base","files":[{"s3_key":key,"guest_path":path,"mode":0o100755}]});
    for path in [
        "../bad",
        "/../../bad",
        "/etc/test\nRUN true",
        "/.sandport",
        "/",
        "/x y",
    ] {
        template(&s, "POST", "/from-patch", &make(path), 400).await;
    }
    let patch = make("/usr/local/bin/kortix-agent");
    let next = template(&s, "POST", "/from-patch", &patch, 200).await;
    assert_eq!(next["source_template_id"], base["id"]);
    assert_eq!(next["default_cpu"], 1);
    template(&s, "POST", "/from-patch", &patch, 400).await;
    ready(&s, &next).await;
    for (tpl, cmd, expected) in [
        (&next, "/usr/local/bin/kortix-agent", "base\npatched\n"),
        (
            &base,
            "test ! -e /usr/local/bin/kortix-agent && cat /original",
            "base\n",
        ),
    ] {
        let b = s
            .api(
                "POST",
                "",
                &json!({"template":tpl["id"],"ttl_seconds":300}).to_string(),
                201,
            )
            .await;
        let path = format!("/{}", b["id"].as_str().unwrap());
        let res = s
            .api(
                "POST",
                &format!("{path}/exec"),
                &json!({"cmd":format!("{cmd} && {PROFILE_STATUS}")}).to_string(),
                200,
            )
            .await;
        s.api("DELETE", &path, "", 200).await;
        template(
            &s,
            "DELETE",
            &format!("/{}", tpl["id"].as_str().unwrap()),
            &Value::Null,
            200,
        )
        .await;
        assert_eq!(res["result"]["exit_code"], 0, "{res}");
        let stdout = res["result"]["stdout"].as_str().unwrap();
        let status = stdout
            .strip_prefix(expected)
            .unwrap_or_else(|| panic!("{stdout}"));
        assert_profile(status, IMAGE_CAP_MASK, IMAGE_CAP_MASK, "1");
    }
}
