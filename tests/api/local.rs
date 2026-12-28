use super::{Server, command, decode};
use axum::http::Request;
use futures_util::{StreamExt, future::join_all, stream};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

async fn startup_error(dir: &TempDir, key: &str, reason: &str) {
    let (cmd, _) = command(dir, key, "local");
    let output = timeout(
        Duration::from_secs(5),
        tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("invalid startup accepted")
    .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
}

#[tokio::test]
async fn startup_auth_and_local_settings() {
    let dir = TempDir::new().unwrap();
    startup_error(&dir, "short", "SANDPORT_KEY").await;
    if rustix::process::geteuid().is_root() {
        startup_error(&dir, &Uuid::new_v4().to_string(), "unprivileged").await;
        return;
    }
    let server = Server::start(&dir, "local").await;
    startup_error(&dir, &server.key, "locked").await;
    let missing = Request::post(&server.base);
    let wrong = Request::get(&server.base).header("authorization", "Bearer wrong");
    for req in [missing, wrong] {
        assert_eq!(server.send(req, "{}").await.status(), 401);
    }
    for body in [
        r#"{"image":"arbitrary"}"#,
        r#"{"allow_internet_access":true}"#,
        r#"{"backend":"docker"}"#,
        r#"{"name":"bad"}{}"#,
        r#"{"ttl_seconds":59}"#,
    ] {
        server.api("POST", "", body, 400).await;
    }
    server
        .api("POST", "", r#"{"expose":[{"port":8000}]}"#, 501)
        .await;
    assert_eq!(server.api("GET", "", "", 200).await, json!([]));
}

#[tokio::test]
#[ignore = "requires an unprivileged user with Linux user namespaces"]
async fn concurrent_retries_files_and_restart() {
    let dir = TempDir::new().unwrap();
    let server = Server::start(&dir, "local").await;
    let body = r#"{"name":"one","envVars":{"KEY":"guest-only-secret"},"auto_stop_minutes":1,"ttl_seconds":600}"#;
    let replies = join_all((0..5).map(|_| server.create("repeated-create", body))).await;
    assert_eq!(replies.iter().filter(|(code, _)| *code == 201).count(), 1);
    let id = replies[0].1["id"].as_str().unwrap();
    assert!(
        regex::Regex::new("^sbx_[a-f0-9]{32}$")
            .unwrap()
            .is_match(id)
    );
    for (status, row) in &replies {
        assert!(*status == 201 || (*status == 200 && row["replayed"] == true));
        assert_eq!(row["id"], id);
        assert!(!row.to_string().contains("guest-only-secret"));
    }
    assert_eq!(server.create("repeated-create", "{}").await.0, 409);
    server.api("POST", "", body, 409).await;
    let list = server
        .api("GET", "?state=running&paginated=true&limit=2", "", 200)
        .await;
    assert_eq!(list["total"], 1);
    assert_eq!(list["has_more"], false);
    assert_eq!(list["rows"][0]["id"], id);

    let path = format!("/{id}");
    let exec = format!("{path}/exec");
    let file = format!("{path}/files/atomic?path=/workspace/a");
    let write = server
        .send(server.request("PUT", &file), b"a\0\xffcde".to_vec())
        .await;
    assert_eq!(write.status(), 200);
    assert_eq!(decode(&write)["bytes"], 6);
    let range = format!("{path}/files?path=/workspace/a&offset=1&limit=2");
    let read = server.send(server.request("GET", &range), "").await;
    assert_eq!(read.status(), 200);
    assert_eq!(read.body().as_ref(), b"\0\xff");
    assert_eq!(read.headers()["x-total-bytes"], "6");
    assert_eq!(read.headers()["x-pt-eof"], "false");
    server
        .api(
            "PATCH",
            &path,
            r#"{"auto_resume":false,"name":"renamed"}"#,
            200,
        )
        .await;
    server.api("POST", &format!("{path}/stop"), "", 200).await;
    server.api("POST", &exec, r#"{"cmd":"true"}"#, 409).await;
    server.api("POST", &format!("{path}/start"), "", 200).await;
    drop(server);

    let server = Server::start(&dir, "local").await;
    let row = server.api("GET", &path, "", 200).await;
    assert_eq!(row["name"], "renamed");
    assert_eq!(row["autoResume"], false);
    let cmd = json!({"cmd": r#"printf %s "$KEY$SANDPORT_KEY$HOST_ONLY"; tail -c 3 /workspace/a"#});
    let restored = server.api("POST", &exec, &cmd.to_string(), 200).await;
    assert_eq!(restored["result"]["exit_code"], 0);
    assert_eq!(restored["result"]["stdout"], "guest-only-secretcde");
    server
        .api("POST", &format!("{path}/archive"), "", 200)
        .await;
    server
        .api(
            "POST",
            &format!("{exec}?resume=true"),
            r#"{"cmd":"true"}"#,
            200,
        )
        .await;
    server.api("DELETE", &path, "", 200).await;
    server.api("GET", &path, "", 404).await;
    assert_eq!(dir.path().join("data/boxes").read_dir().unwrap().count(), 0);
}

#[tokio::test]
#[ignore = "requires an unprivileged user with Linux user namespaces"]
async fn isolated_commands_and_limits() {
    let dir = TempDir::new().unwrap();
    let server = Server::start(&dir, "local").await;
    let row = server.api("POST", "", "{}", 201).await;
    let id = row["id"].as_str().unwrap();
    let exec = format!("/{id}/exec");
    let check = json!({"cmd": ["sh", "-ec", r#"
        test "$PWD" = /workspace
        test -z "$SANDPORT_KEY$SANDPORT_ENV$HOST_ONLY"
        test ! -e /home
        test ! -e /etc/passwd
        test ! -w /usr/bin
        test ! -w /usr/lib
        test "$(hostname)" = sandbox
        grep -Eq '^CapEff:[[:space:]]+0+$' /proc/self/status
        grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
        test "$(wc -l < /proc/self/net/dev)" = 3
        touch /tmp/ephemeral
    "#]});
    let reply = server.api("POST", &exec, &check.to_string(), 200).await;
    assert_eq!(reply["result"]["exit_code"], 0, "{reply}");
    let fresh = server
        .api("POST", &exec, r#"{"cmd":"test ! -e /tmp/ephemeral"}"#, 200)
        .await;
    assert_eq!(fresh["result"]["exit_code"], 0);
    server
        .api("POST", &exec, r#"{"cmd":["echo",4]}"#, 400)
        .await;
    server
        .api("POST", &exec, r#"{"cmd":["/proc/self/exe"]}"#, 400)
        .await;
    let overflow = server
        .api(
            "POST",
            &exec,
            r#"{"cmd":["head","-c","1048577","/dev/zero"]}"#,
            413,
        )
        .await;
    assert_eq!(overflow["code"], "output_too_large");
    let cmd = r#"{"cmd":"touch started; (sleep 0.6; touch survived) & wait","timeout_ms":200}"#;
    let reply = server.api("POST", &exec, cmd, 200).await;
    assert_eq!(reply["result"]["ok"], false);
    assert_eq!(reply["result"]["timed_out"], true);
    assert_eq!(reply["result"]["exit_code"], 124);
    let workspace = dir.path().join("data/boxes").join(id).join("workspace");
    assert!(workspace.join("started").exists());
    sleep(Duration::from_millis(700)).await;
    assert!(!workspace.join("survived").exists());
    server.api("DELETE", &format!("/{id}"), "", 200).await;
}

async fn check_pages(server: &Server, live: &HashMap<String, usize>) {
    let mut seen = HashSet::new();
    for offset in (0..64).step_by(16) {
        let path = format!("?paginated=true&limit=16&offset={offset}");
        let page = server.api("GET", &path, "", 200).await;
        assert_eq!(page["total"], 64);
        assert_eq!(page["offset"], offset);
        assert_eq!(page["limit"], 16);
        assert_eq!(page["has_more"], offset < 48);
        let rows = page["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 16);
        for row in rows {
            let id = row["id"].as_str().unwrap();
            assert_eq!(row["name"], format!("slot-{}", live[id]));
            assert_eq!(row["runtime"], "local");
            assert_eq!(row["state"], "running");
            assert!(seen.insert(id.to_owned()));
        }
    }
}

async fn create_slot(server: &Server, slot: usize) -> (u16, Value) {
    let body = json!({"name":format!("slot-{slot}"),"template":"default"});
    server
        .create(&format!("capacity-{slot}"), &body.to_string())
        .await
}

#[tokio::test]
#[ignore = "stress check requires an unprivileged user with Linux user namespaces"]
async fn capacity_retries_and_refill() {
    let dir = TempDir::new().unwrap();
    let server = &Server::start(&dir, "local").await;
    let mut all = HashSet::new();
    for attempts in [80, 64] {
        let mut live = HashMap::new();
        let mut requests = stream::iter(0..attempts)
            .map(|slot| async move { (slot, create_slot(server, slot).await) })
            .buffer_unordered(16);
        while let Some((slot, (status, row))) = requests.next().await {
            if status == 409 {
                assert_eq!(row["code"], "capacity");
                continue;
            }
            assert_eq!(status, 201, "{row}");
            let id = row["id"].as_str().unwrap().to_owned();
            assert!(all.insert(id.clone()), "reused ID");
            live.insert(id, slot);
        }
        assert_eq!(live.len(), 64);
        check_pages(server, &live).await;
        if attempts == 80 {
            let (id, slot) = live.iter().next().unwrap();
            for (status, reply) in join_all((0..32).map(|_| create_slot(server, *slot))).await {
                assert_eq!(status, 200);
                assert_eq!(reply["id"], *id);
                assert_eq!(reply["replayed"], true);
            }
            check_pages(server, &live).await;
        }
        stream::iter(live.keys())
            .for_each_concurrent(16, |id| async move {
                let reply = server.api("DELETE", &format!("/{id}"), "", 200).await;
                assert_eq!(reply["id"], *id);
                assert_eq!(reply["state"], "deleted");
            })
            .await;
        assert_eq!(server.api("GET", "", "", 200).await, json!([]));
    }
    assert_eq!(all.len(), 128);
    stream::iter(&all)
        .for_each_concurrent(16, |id| async move {
            let reply = server.api("GET", &format!("/{id}"), "", 404).await;
            assert_eq!(reply["code"], "sandbox_not_found");
        })
        .await;
}

#[test]
fn startup_refuses_a_host_without_openat2() {
    use std::os::unix::process::CommandExt;
    let rule = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    // An older kernel answers ENOSYS. An older container seccomp profile answers EPERM.
    for (backend, errno) in [("docker", libc::ENOSYS), ("local", libc::EPERM)] {
        let dir = TempDir::new().unwrap();
        let mut filter = [
            // Load the system call number, and fail only openat2.
            rule((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0, 0, 0),
            rule(
                (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
                0,
                1,
                libc::SYS_openat2 as u32,
            ),
            rule(
                (libc::BPF_RET | libc::BPF_K) as u16,
                0,
                0,
                libc::SECCOMP_RET_ERRNO | errno as u32,
            ),
            rule(
                (libc::BPF_RET | libc::BPF_K) as u16,
                0,
                0,
                libc::SECCOMP_RET_ALLOW,
            ),
        ];
        let (mut cmd, _) = command(&dir, "a key of at least 24 characters", backend);
        // SAFETY: the child only makes two prctl calls between fork and exec. The filter outlives them.
        unsafe {
            cmd.pre_exec(move || {
                let program = libc::sock_fprog {
                    len: filter.len() as u16,
                    filter: filter.as_mut_ptr(),
                };
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || libc::prctl(
                        libc::PR_SET_SECCOMP,
                        libc::SECCOMP_MODE_FILTER,
                        &program as *const _,
                    ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("requires Linux 5.6 or later"), "{error}");
        assert!(!dir.path().join("data").exists());
    }
}
