use super::{
    Server, command,
    isolation::{failed, start_build},
    operator::{template, upload},
};
use axum::http::Request;
use futures_util::FutureExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    panic::AssertUnwindSafe,
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

fn fixture(dir: &TempDir, backend: &str) {
    let path = dir.path().join(if backend == "podman" {
        "podman"
    } else {
        "docker"
    });
    fs::write(&path, r#"#!/bin/sh
set -eu
test -z "${SANDPORT_KEY-}${SANDPORT_DATABASE_URL-}"
case "$MODE" in
    podman) test "$1" = --remote=false; shift ;;
    docker-remote)
        if [ "$1" = context ]; then
            test "$2" = inspect && test "$5" = dedicated
            /bin/cat endpoint
            exit 0
        fi
        test "$1" = --host
        test "$2" = ssh://user@host.example:2222
        shift 2 ;;
esac
echo "$*" >> calls
for last do :; done
id=${last#sandport-}
if [ -e "$1-error" ] && [ "$2" != rm ]; then
    /bin/cat "$1-error" >&2
    if [ -e killed ]; then kill -9 $$; fi
    exit 1
fi
if [ "$1" = inspect ] && [ -e absent ]; then echo "No such container: $last" >&2; exit 1; fi
case "$1" in
    info)
        if [ -e info ]; then /bin/cat info; exit 0; fi
        case "$MODE" in
            podman) echo '{"host":{"security":{"rootless":true},"serviceIsRemote":false,"cgroupVersion":"v2","cgroupControllers":["cpu","memory","pids"]}}' ;;
            gvisor) echo '{"runsc":{"path":"/usr/local/bin/runsc"}}' ;;
            kata) echo '{}' ;;
            docker-remote) /bin/cat daemon ;;
        esac ;;
    image)
        if [ "$2" = rm ] && [ -e slow_image ]; then
            : > removing
            while [ -e slow_image ]; do /bin/sleep 0.1; done
        fi
        if [ -e no_image ] && [ "$2" = rm ]; then echo "No such image: $last" >&2; exit 1; fi
        if [ -e image_in_use ]; then
            test "$2" != rm
            echo 0123456789ab
        fi ;;
    network)
        if [ -e leftover_network ]; then
            case "$2" in
                ls) /bin/cat leftover_network ;;
                rm) /bin/rm leftover_network ;;
            esac
        fi ;;
    ps)
        case "$*" in
            *label=sandport.cleanup=*) if [ -e helper ]; then /bin/cat helper; fi ;;
            *ancestor=*)
                if [ -e used ]; then
                    : > checking
                    while [ -e slow_check ]; do /bin/sleep 0.1; done
                    echo 0123456789ab
                fi ;;
            *) if [ -e leftover ]; then /bin/cat leftover; fi ;;
        esac ;;
    rm)
        test ! -e stuck
        if [ -e helper ] && [ "$last" = "$(/bin/cat helper)" ]; then /bin/rm helper; exit 0; fi
        if [ "$MODE" = gvisor ]; then /bin/rm -f leftover; fi
        if [ "$MODE" = kata ] && [ "$last" = 0000000000000000000000000000000000000000000000000000000000000002 ]; then
            /bin/rm probe
        fi ;;
    create)
        test ! -e late
        if [ "$MODE" = kata ] && [ "$last" = --kernel-release ]; then
            test "$2" = --name && test "$4" = --label
            case " $* " in *' --cap-drop=ALL --security-opt=no-new-privileges '*) : ;; *) exit 1 ;; esac
            test ! -e probe
            if [ -e late_probe_reply ]; then
                printf '%s\n%s\n' "$3" "${5#sandport.probe=}" > pending_probe
                exit 1
            fi
            printf '%s\n%s\n' "$3" "${5#sandport.probe=}" > probe
            test ! -e lost_probe_reply || exit 1
            printf '%064d\n' 2
        elif [ "$last" = --empty-trash ]; then
            printf '%064d\n' 3 > helper
            /bin/cat helper
        else
            /bin/cat > env
            if [ "$(/usr/bin/wc -L < env)" -gt 65535 ]; then
                echo "docker: --env-file: invalid env file (/dev/stdin): bufio.Scanner: token too long" >&2
                exit 125
            fi
            echo created > state
        fi ;;
    inspect)
        if [ -e late ]; then echo "No such object: $last" >&2; exit 1; fi
        case "$5" in
            *sandport.probe*)
                if [ ! -e probe ]; then echo "No such container: $last" >&2; exit 1; fi
                { read -r name; read -r marker; } < probe
                test "$last" = "$name"
                if [ -e foreign_probe ]; then marker=other; fi
                printf '%s %064d io.containerd.kata.v2\n' "$marker" 2 ;;
            *State.Status*)
                read -r state < state
                case "$MODE" in
                    podman) echo "$id $state" ;;
                    gvisor|kata)
                        runtime=runsc
                        if [ "$MODE" = kata ]; then runtime=io.containerd.kata.v2; fi
                        if [ -e mismatch ]; then runtime=runc; fi
                        echo "$id $state $runtime 172.30.0.2" ;;
                    docker-remote) echo "$id $state 172.30.0.2" ;;
                esac ;;
            *HostConfig.Runtime*)
                runtime=runsc
                if [ "$MODE" = kata ]; then runtime=io.containerd.kata.v2; fi
                if [ -e mismatch ]; then runtime=runc; fi
                printf '%s %064d %s\n' "$id" 1 "$runtime" ;;
            *) printf '%s %064d\n' "$id" 1 ;;
        esac ;;
    start)
        if [ "$2" = -a ]; then
            test ! -e broken_probe
            echo kata-guest-kernel
        elif [ "$2" = --attach ]; then
            # Stands in for the rights of root.
            /bin/chmod 700 data/volumes
        else
            echo running > state
        fi ;;
    stop) echo exited > state ;;
    exec)
        test "$2" = -i
        test "$4" = /.sandport
        test "$5" = --guest
        /bin/cat > input
        while [ -e hold ]; do /bin/sleep 0.2; done
        if [ -e reply ]; then /bin/cat reply; exit 0; fi
        echo '{"Status":200,"Body":{"result":{"stdout":"ok"}},"Total":0}' ;;
    *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.path().join("endpoint"), "ssh://user@host.example:2222").unwrap();
    fs::write(dir.path().join("daemon"), Uuid::new_v4().to_string()).unwrap();
}

fn configure(cmd: &mut Command, dir: &TempDir, backend: &str) {
    cmd.env("PATH", dir.path()).env("MODE", backend);
    if backend == "docker-remote" {
        cmd.args(["--docker-context", "dedicated"]);
    }
}

async fn refused(dir: &TempDir, backend: &str, reason: &str, setup: impl FnOnce(&mut Command)) {
    let (mut cmd, _) = command(dir, &Uuid::new_v4().to_string(), backend);
    configure(&mut cmd, dir, backend);
    setup(&mut cmd);
    let output = timeout(
        Duration::from_secs(8),
        tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains(reason), "{text}");
    assert!(!text.contains("secret-value"));
}

#[tokio::test]
async fn unavailable_runtime_never_falls_back_to_another_backend() {
    let dir = TempDir::new().unwrap();
    refused(&dir, "podman", "rootless", |_| {}).await;
    refused(&dir, "gvisor", "runsc", |_| {}).await;
    refused(&dir, "kata", "runtime configuration for Kata", |_| {}).await;
    refused(&dir, "docker-remote", "SSH context", |_| {}).await;
    fixture(&dir, "gvisor");
    fs::write(dir.path().join("info"), r#"{"runsc":{"path":"runc"}}"#).unwrap();
    refused(&dir, "gvisor", "runsc", |_| {}).await;
    fixture(&dir, "podman");
    for (rootless, remote, controllers) in [
        (false, false, vec!["cpu", "memory", "pids"]),
        (true, true, vec!["cpu", "memory", "pids"]),
        (true, false, vec!["memory", "pids"]),
    ] {
        let info = serde_json::json!({"host":{"security":{"rootless":rootless},"serviceIsRemote":remote,
            "cgroupVersion":"v2","cgroupControllers":controllers}});
        fs::write(dir.path().join("info"), info.to_string()).unwrap();
        refused(&dir, "podman", "rootless", |_| {}).await;
    }
    assert!(!dir.path().join("data/sandport.sqlite3").exists());
    for (backend, arg, reason) in [
        ("podman", "--disk-quota-gb=1", "disk-quota"),
        ("gvisor", "--live-mounts", "Live mounts"),
        ("kata", "--live-mounts", "Live mounts"),
        ("kata", "--warm-pool=1", "Warm pools"),
        ("kata", "--disk-quota-gb=1", "disk-quota"),
        ("docker-remote", "--builds", "builds"),
    ] {
        refused(&dir, backend, reason, |cmd| {
            cmd.arg(arg);
        })
        .await;
    }
}

#[tokio::test]
async fn local_docker_refuses_remote_overrides_and_unsafe_ssh_contexts() {
    let dir = TempDir::new().unwrap();
    for (key, value) in [
        ("DOCKER_CONTEXT", "other"),
        ("DOCKER_HOST", "tcp://host:2375"),
    ] {
        refused(&dir, "docker", "docker-remote", |cmd| {
            cmd.env(key, value);
        })
        .await;
    }
    fixture(&dir, "docker-remote");
    for endpoint in [
        "tcp://host:2375",
        "unix:///var/run/docker.sock",
        "ssh://user:secret-value@host",
    ] {
        fs::write(dir.path().join("endpoint"), endpoint).unwrap();
        refused(&dir, "docker-remote", "SSH context", |_| {}).await;
    }
    assert!(!dir.path().join("calls").exists());
}

#[tokio::test]
async fn volume_inventory_is_authenticated_and_backend_specific() {
    for (backend, expected) in [("gvisor", 200), ("docker-remote", 501)] {
        let dir = TempDir::new().unwrap();
        fixture(&dir, backend);
        let server = Server::start_with(&dir, backend, |cmd| configure(cmd, &dir, backend)).await;
        let url = server.base.replace("/sandboxes", "/volumes");
        let request = || axum::http::Request::get(&url);
        assert_eq!(server.send(request(), "").await.status(), 401);
        let reply = server
            .send(
                request().header("authorization", format!("Bearer {}", server.key)),
                "",
            )
            .await;
        assert_eq!(reply.status(), expected);
        assert_eq!(reply.headers()["cache-control"], "no-store");
        if expected == 200 {
            assert_eq!(
                super::decode(&reply),
                serde_json::json!({"volumes":[],"next_cursor":null})
            );
        }
    }
}

async fn server_with_template(dir: &TempDir, state: &str) -> (Server, String) {
    fixture(dir, "gvisor");
    let hex = Uuid::new_v4().simple().to_string();
    let row = json!({"id":format!("tpl_{hex}"),"name":"saved","state":state,
        "created_at":"2026-01-01T00:00:00Z"});
    let data = dir.path().join("data");
    fs::create_dir_all(data.join("templates")).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        data.join(format!("templates/tpl_{hex}.json")),
        row.to_string(),
    )
    .unwrap();
    let server = Server::start_with(dir, "gvisor", |cmd| {
        configure(cmd, dir, "gvisor");
        cmd.args(["--builds", "--internet", "--sandbox-dns", "1.1.1.1"]);
    })
    .await;
    (server, hex)
}

async fn wait_until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    timeout(Duration::from_secs(20), async {
        while !done().await {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting: {what}"));
}

#[tokio::test]
async fn an_interrupted_build_that_cannot_be_removed_does_not_stop_startup() {
    let dir = TempDir::new().unwrap();
    let leftover = dir.path().join("leftover");
    let stuck = dir.path().join("stuck");
    fs::write(&leftover, "build-0123456789abcdef0123456789abcdef\n").unwrap();
    fs::write(&stuck, "").unwrap();
    let (server, _) = server_with_template(&dir, "building").await;
    let url = server.base.replace("/sandboxes", "/diagnostics");
    let reserved = async || {
        let key = format!("Bearer {}", server.key);
        let request = axum::http::Request::get(&url).header("authorization", key);
        let reply = super::decode(&server.send(request, "").await);
        reply["reserved"]["cpu"].as_u64().unwrap()
    };
    // Both guests may still run, so their capacity stays reserved.
    assert_eq!(reserved().await, 4);
    fs::remove_file(stuck).unwrap();
    wait_until("builders removed", async || reserved().await == 0).await;
    assert!(!leftover.exists());
}

#[tokio::test]
async fn a_builder_created_after_a_lost_reply_is_removed() {
    let dir = TempDir::new().unwrap();
    let (server, _) = server_with_template(&dir, "ready").await;
    let late = dir.path().join("late");
    fs::write(&late, "").unwrap();
    let build = start_build(&server, "late", "FROM scratch\n", 200).await;
    failed(&server, &build).await;
    let calls = || fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(!calls().contains("rm -fv "), "{}", calls());
    // Docker finishes the create after the build has already failed.
    fs::remove_file(late).unwrap();
    wait_until("late builder removed", async || calls().contains("rm -fv ")).await;
}

#[tokio::test]
async fn a_build_network_created_late_is_removed_at_the_next_start() {
    let dir = TempDir::new().unwrap();
    let network = dir.path().join("leftover_network");
    fs::write(&network, "build-0123456789abcdef0123456789abcdef\n").unwrap();
    let (server, _) = server_with_template(&dir, "failed").await;
    assert!(!network.exists());
    let build = start_build(&server, "labels", "FROM scratch\n", 200).await;
    failed(&server, &build).await;
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    let owner = |prefix: &str| {
        let line = calls.lines().find(|line| line.starts_with(prefix)).unwrap();
        let (_, label) = line.split_once("sandport.build=").unwrap();
        label.split_whitespace().next().unwrap().to_owned()
    };
    assert_eq!(owner("network create "), owner("network ls "));
}

#[tokio::test]
async fn a_build_that_never_started_needs_no_cleanup() {
    let dir = TempDir::new().unwrap();
    let (server, _) = server_with_template(&dir, "ready").await;
    let context = upload(&server, vec![0x1f, 0x8b]).await;
    let body = json!({"name":"broken","context_s3_key":context});
    let build = template(&server, "POST", "/from-build", &body, 200).await;
    failed(&server, &build).await;
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(!calls.contains("sandport-build-"), "{calls}");
}

#[tokio::test]
async fn a_refused_delete_leaves_the_template_usable() {
    let dir = TempDir::new().unwrap();
    let (server, hex) = server_with_template(&dir, "ready").await;
    let path = format!("/tpl_{hex}");
    let slow = dir.path().join("slow_check");
    fs::write(&slow, "").unwrap();
    fs::write(dir.path().join("used"), "").unwrap();
    let delete = template(&server, "DELETE", &path, &Value::Null, 409);
    let create = async {
        wait_until("usage check started", async || {
            dir.path().join("checking").exists()
        })
        .await;
        let from_template = json!({"template":format!("tpl_{hex}")}).to_string();
        let reply = server.create("during-the-check", &from_template).await;
        fs::remove_file(&slow).unwrap();
        assert_eq!(reply.0, 201, "{}", reply.1);
    };
    let (refusal, ()) = tokio::join!(delete, create);
    assert_eq!(refusal["in_use"], 1);
}

#[tokio::test]
async fn deleting_a_template_does_not_block_other_requests() {
    let dir = TempDir::new().unwrap();
    let (server, hex) = server_with_template(&dir, "ready").await;
    let path = format!("/tpl_{hex}");
    let slow = dir.path().join("slow_image");
    fs::write(&slow, "").unwrap();
    let delete = template(&server, "DELETE", &path, &Value::Null, 200);
    let others = async {
        wait_until("removal started", async || {
            dir.path().join("removing").exists()
        })
        .await;
        let from_template = json!({"template":format!("tpl_{hex}")}).to_string();
        let result = timeout(Duration::from_secs(5), async {
            server.api("POST", "", "{}", 201).await;
            server.api("POST", "", &from_template, 404).await;
            template(&server, "DELETE", &path, &Value::Null, 409).await;
        })
        .await;
        fs::remove_file(&slow).unwrap();
        result.expect("other requests waited for the delete");
    };
    tokio::join!(delete, others);
    template(&server, "GET", &path, &Value::Null, 404).await;
}

#[tokio::test]
async fn a_template_without_its_image_can_be_deleted() {
    let dir = TempDir::new().unwrap();
    let (server, hex) = server_with_template(&dir, "ready").await;
    let path = format!("/tpl_{hex}");
    let in_use = dir.path().join("image_in_use");
    fs::write(&in_use, "").unwrap();
    template(&server, "DELETE", &path, &Value::Null, 502).await;
    template(&server, "GET", &path, &Value::Null, 200).await;
    fs::remove_file(in_use).unwrap();
    // An earlier delete removed the image, then timed out or lost its client.
    fs::write(dir.path().join("no_image"), "").unwrap();
    template(&server, "DELETE", &path, &Value::Null, 200).await;
    template(&server, "GET", &path, &Value::Null, 404).await;
}

#[tokio::test]
async fn deleting_an_interrupted_build_removes_an_image_it_already_loaded() {
    let dir = TempDir::new().unwrap();
    let (server, hex) = server_with_template(&dir, "building").await;
    let path = format!("/tpl_{hex}");
    let row = template(&server, "GET", &path, &Value::Null, 200).await;
    assert_eq!(row["state"], "failed");
    template(&server, "DELETE", &path, &Value::Null, 200).await;
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    let removal = format!("image rm --no-prune sandport-template:{hex}");
    assert!(calls.lines().any(|line| line == removal), "{calls}");
}

#[tokio::test]
async fn isolated_backends_refuse_a_mismatched_runtime_before_start() {
    for (backend, runtime) in [("gvisor", "runsc"), ("kata", "io.containerd.kata.v2")] {
        let dir = TempDir::new().unwrap();
        fixture(&dir, backend);
        fs::write(dir.path().join("mismatch"), "").unwrap();
        let server = Server::start_with(&dir, backend, |cmd| configure(cmd, &dir, backend)).await;
        server.api("POST", "", "{}", 503).await;
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.contains(&format!("--runtime={runtime}")));
        assert!(
            !calls
                .lines()
                .any(|line| line.starts_with("start ") && !line.starts_with("start -a "))
        );
        assert!(calls.contains("rm -fv ") && calls.contains("network rm "));
    }
}

#[tokio::test]
async fn only_an_engine_answer_settles_a_failed_create() {
    const LOST: &str = "error during connect: Post \"http://%2Fvar%2Frun%2Fdocker.sock/v1.48/containers/create\": EOF";
    const REFUSED: &str = "Error response from daemon: No such image: alpine:3.22";
    for (backend, step, message, killed, code) in [
        ("gvisor", "create", LOST, false, "unavailable"),
        ("gvisor", "network", LOST, false, "unavailable"),
        ("gvisor", "create", "", true, "unavailable"),
        (
            "gvisor",
            "create",
            "docker: error during connect: EOF",
            false,
            "unavailable",
        ),
        (
            "gvisor",
            "create",
            "docker: Error response from daemon: No such image: alpine:3.22",
            false,
            "container_create_failed",
        ),
        (
            "gvisor",
            "create",
            REFUSED,
            false,
            "container_create_failed",
        ),
        ("gvisor", "network", REFUSED, false, "network_create_failed"),
        ("podman", "create", "unexpected EOF", false, "unavailable"),
        (
            "podman",
            "create",
            "Error: alpine:3.22: image not known",
            false,
            "container_create_failed",
        ),
    ] {
        if backend == "podman" && rustix::process::geteuid().is_root() {
            continue;
        }
        let dir = TempDir::new().unwrap();
        fixture(&dir, backend);
        let server = Server::start_with(&dir, backend, |cmd| configure(cmd, &dir, backend)).await;
        fs::write(dir.path().join("absent"), "").unwrap();
        fs::write(dir.path().join(format!("{step}-error")), message).unwrap();
        if killed {
            fs::write(dir.path().join("killed"), "").unwrap();
        }
        let reply = server.api("POST", "", "{}", 503).await;
        assert_eq!(reply["code"], code, "{backend} {step}: {message}");
        let kept = server.api("GET", "", "", 200).await;
        let kept = kept.as_array().unwrap().len();
        assert_eq!(kept, usize::from(code == "unavailable"), "{message}");
    }
}

#[tokio::test]
async fn a_create_that_finishes_after_the_cli_lost_the_daemon_is_removed() {
    let dir = TempDir::new().unwrap();
    fixture(&dir, "gvisor");
    let server = Server::start_with(&dir, "gvisor", |cmd| configure(cmd, &dir, "gvisor")).await;
    let absent = dir.path().join("absent");
    fs::write(&absent, "").unwrap();
    fs::write(
        dir.path().join("create-error"),
        "error during connect: EOF\n",
    )
    .unwrap();
    server.api("POST", "", "{}", 503).await;
    // The daemon finishes the create, so the container and its network now exist.
    fs::remove_file(absent).unwrap();
    timeout(Duration::from_secs(30), async {
        loop {
            let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
            if calls.contains("rm -fv ") && calls.contains("network rm ") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("late container leaked");
}

#[tokio::test]
async fn kata_refuses_a_runtime_that_cannot_boot() {
    let dir = TempDir::new().unwrap();
    fixture(&dir, "kata");
    fs::write(dir.path().join("broken_probe"), "").unwrap();
    refused(&dir, "kata", "could not boot", |_| {}).await;
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(calls.contains("start -a ") && calls.contains("rm -fv "));
}

#[tokio::test]
async fn kata_cleans_up_a_lost_create_reply_by_name_and_label() {
    for foreign in [false, true] {
        let dir = TempDir::new().unwrap();
        fixture(&dir, "kata");
        fs::write(dir.path().join("lost_probe_reply"), "").unwrap();
        if foreign {
            fs::write(dir.path().join("foreign_probe"), "").unwrap();
        }
        refused(&dir, "kata", "could not boot", |_| {}).await;
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        let name = calls
            .lines()
            .find(|line| line.starts_with("create "))
            .unwrap()
            .split_whitespace()
            .nth(2)
            .unwrap();
        assert!(name.starts_with("sandport-kata-probe-"));
        assert!(
            calls
                .lines()
                .any(|line| line.starts_with("inspect ") && line.ends_with(name))
        );
        assert!(!calls.lines().any(|line| line.starts_with("start ")));
        assert_eq!(calls.contains("rm -fv "), !foreign, "{calls}");
        assert_eq!(dir.path().join("probe").exists(), foreign);
    }
}

#[tokio::test]
async fn kata_recovers_a_probe_that_appears_after_failed_startup() {
    let dir = TempDir::new().unwrap();
    fixture(&dir, "kata");
    let late = dir.path().join("late_probe_reply");
    let probe = dir.path().join("probe");
    let calls = dir.path().join("calls");
    fs::write(&late, "").unwrap();
    refused(&dir, "kata", "could not boot", |_| {}).await;
    assert!(!probe.exists());
    // The fixture's daemon completes create only after the first server has exited.
    fs::rename(dir.path().join("pending_probe"), &probe).unwrap();
    let previous = fs::read_to_string(&probe).unwrap();
    let (name, marker) = previous.trim().split_once('\n').unwrap();
    fs::remove_file(late).unwrap();
    fs::write(&calls, "").unwrap();
    let server = Server::start_with(&dir, "kata", |cmd| configure(cmd, &dir, "kata")).await;
    let log = fs::read_to_string(&calls).unwrap();
    assert!(
        log.find("rm -fv ").unwrap() < log.find("create ").unwrap(),
        "{log}"
    );
    assert!(
        log.lines().any(|line| line.starts_with(&format!(
            "create --name {name} --label sandport.probe={marker} "
        ))),
        "{log}"
    );
    assert!(!probe.exists());
    drop(server);

    let other = TempDir::new().unwrap();
    fixture(&other, "kata");
    let _server = Server::start_with(&other, "kata", |cmd| configure(cmd, &other, "kata")).await;
    assert!(
        !fs::read_to_string(other.path().join("calls"))
            .unwrap()
            .contains(marker)
    );
}

#[tokio::test]
async fn kata_checks_configured_runtime_overrides_before_probing() {
    for entry in [
        r#"{"path":"runc"}"#,
        r#"{"runtimeType":"io.containerd.runc.v2"}"#,
    ] {
        let dir = TempDir::new().unwrap();
        fixture(&dir, "kata");
        fs::write(
            dir.path().join("info"),
            format!(r#"{{"io.containerd.kata.v2":{entry}}}"#),
        )
        .unwrap();
        refused(
            &dir,
            "kata",
            "Docker has an unverified runtime override for io.containerd.kata.v2",
            |_| {},
        )
        .await;
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(!calls.contains("create "));
    }
    let dir = TempDir::new().unwrap();
    fixture(&dir, "kata");
    fs::write(
        dir.path().join("info"),
        r#"{"io.containerd.kata.v2":{"runtimeType":"/opt/kata/bin/containerd-shim-kata-v2"}}"#,
    )
    .unwrap();
    let _server = Server::start_with(&dir, "kata", |cmd| configure(cmd, &dir, "kata")).await;
}

#[tokio::test]
async fn isolated_backends_mount_explicit_resolvers_for_online_sandboxes_only() {
    for backend in ["gvisor", "kata"] {
        let dir = TempDir::new().unwrap();
        fixture(&dir, backend);
        let server = Server::start_with(&dir, backend, |cmd| {
            configure(cmd, &dir, backend);
            cmd.args([
                "--internet",
                "--sandbox-dns",
                "1.1.1.1",
                "--sandbox-dns",
                "9.9.9.9",
            ]);
        })
        .await;
        for internet in [false, true] {
            let row = server
                .api(
                    "POST",
                    "",
                    &format!(r#"{{"allow_internet_access":{internet}}}"#),
                    201,
                )
                .await;
            let id = row["id"].as_str().unwrap();
            let resolver = dir.path().join("data/boxes").join(id).join("resolv.conf");
            let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
            let mount = format!(
                "type=bind,src={},target=/etc/resolv.conf",
                resolver.display()
            );
            assert_eq!(calls.contains(&mount), internet, "{calls}");
            if internet {
                assert_eq!(
                    fs::read_to_string(&resolver).unwrap(),
                    "nameserver 1.1.1.1\nnameserver 9.9.9.9\n"
                );
            } else {
                assert!(!resolver.exists());
            }
            server.api("DELETE", &format!("/{id}"), "", 200).await;
        }
    }
}

#[tokio::test]
async fn lifecycle_uses_selected_engine_and_pins_remote_daemon_identity() {
    for backend in ["podman", "gvisor", "kata", "docker-remote"] {
        if backend == "podman" && rustix::process::geteuid().is_root() {
            continue;
        }
        let dir = TempDir::new().unwrap();
        fixture(&dir, backend);
        let start = || Server::start_with(&dir, backend, |cmd| configure(cmd, &dir, backend));
        let server = start().await;
        if matches!(backend, "podman" | "docker-remote") {
            server
                .api("POST", "", r#"{"expose":[{"port":8080}]}"#, 501)
                .await;
            server
                .api(
                    "POST",
                    "",
                    r#"{"volumes":{"/work":{"volume":"demo","subdir":"/user"}}}"#,
                    501,
                )
                .await;
        }
        let row = server
            .api("POST", "", r#"{"env":{"VAR":"guest value"}}"#, 201)
            .await;
        assert_eq!(row["runtime"], backend);
        assert_eq!(row["state"], "running");
        let path = format!("/{}", row["id"].as_str().unwrap());
        assert_eq!(
            fs::read_to_string(dir.path().join("env")).unwrap(),
            "VAR=guest value\n"
        );
        drop(server);
        let server = start().await;
        let result = server
            .api("POST", &format!("{path}/exec"), r#"{"cmd":"echo ok"}"#, 200)
            .await;
        assert_eq!(result["result"]["stdout"], "ok");
        server
            .api("POST", &format!("{path}/restart"), "", 200)
            .await;
        server.api("DELETE", &path, "", 200).await;
        drop(server);
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.contains("rm -fv ") && !calls.contains("guest value"));
        assert!(calls.contains("--pull=never") && calls.contains("target=/.sandport,readonly"));
        let create = calls
            .lines()
            .find(|line| line.starts_with("create ") && line.contains("--label sandport.id="))
            .unwrap();
        assert!(create.contains("--cap-drop=ALL"));
        assert!(create.contains("--security-opt no-new-privileges"));
        assert!(!create.contains("--cap-add"));
        if backend == "podman" {
            assert!(calls.contains("--network none"));
            assert!(!calls.lines().any(|s| s.starts_with("network ")));
            assert!(calls.contains("target=/workspace"));
        } else {
            assert!(calls.contains("--internal") && calls.contains("network rm "));
        }
        if backend == "gvisor" {
            assert!(calls.contains("--runtime=runsc") && calls.contains(".HostConfig.Runtime"));
        }
        if backend == "docker-remote" {
            fs::write(dir.path().join("daemon"), Uuid::new_v4().to_string()).unwrap();
            refused(&dir, backend, "identity missing or changed", |_| {}).await;
            fs::remove_file(dir.path().join("data/templates/.docker-remote")).unwrap();
            refused(&dir, backend, "identity missing or changed", |_| {}).await;
        }
    }
}

#[tokio::test]
async fn cli_backends_apply_the_image_template_profile() {
    for backend in ["podman", "gvisor", "kata", "docker-remote"] {
        if backend == "podman" && rustix::process::geteuid().is_root() {
            continue;
        }
        let dir = TempDir::new().unwrap();
        fixture(&dir, backend);
        let server = Server::start_with(&dir, backend, |cmd| {
            configure(cmd, &dir, backend);
            cmd.args(["--template", "custom"]);
        })
        .await;
        server.with_sandbox(async |_| {}).await;
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        let create = calls
            .lines()
            .find(|line| line.starts_with("create ") && line.contains("--label sandport.id="))
            .unwrap();
        assert!(create.contains("--security-opt no-new-privileges"));
        assert!(!create.contains("unconfined"));
        assert!(create.contains("--no-healthcheck"));
        let args: Vec<_> = create.split_whitespace().collect();
        let caps = |flag| {
            args.windows(2)
                .filter_map(|pair| (pair[0] == flag).then_some(pair[1]))
                .collect::<BTreeSet<_>>()
        };
        let allowed = BTreeSet::from([
            "CHOWN",
            "DAC_OVERRIDE",
            "FOWNER",
            "FSETID",
            "KILL",
            "SETGID",
            "SETUID",
            "NET_BIND_SERVICE",
        ]);
        if backend == "podman" {
            assert!(!create.contains("--cap-add") && !create.contains("--cap-drop=ALL"));
            let dropped = caps("--cap-drop");
            let last: usize = fs::read_to_string("/proc/sys/kernel/cap_last_cap")
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(dropped.len(), last + 1 - allowed.len());
            assert!(dropped.is_disjoint(&allowed));
            for cap in [
                "NET_RAW",
                "MKNOD",
                "SYS_CHROOT",
                "AUDIT_WRITE",
                "SETFCAP",
                "SETPCAP",
                "SYS_ADMIN",
            ] {
                assert!(dropped.contains(cap), "{cap} missing from {create}");
            }
        } else {
            assert!(create.contains("--cap-drop=ALL"));
            assert_eq!(caps("--cap-add"), allowed);
        }
    }
}

pub(super) const IMAGE_CAP_MASK: &str = "00000000000004fb";
pub(super) const NO_CAPS: &str = "0000000000000000";
pub(super) const PROFILE_STATUS: &str =
    "awk '/^(CapEff|CapBnd|CapAmb|NoNewPrivs):/ {print $1, $2}' /proc/self/status";

pub(super) fn assert_profile(output: &str, effective: &str, bounding: &str, nnp: &str) {
    assert_eq!(
        output.replace('\r', ""),
        format!("CapEff: {effective}\nCapBnd: {bounding}\nCapAmb: {NO_CAPS}\nNoNewPrivs: {nnp}\n")
    );
}

async fn verify_profile(server: &Server, id: &str, effective: &str, bounding: &str, nnp: &str) {
    let result = server
        .api(
            "POST",
            &format!("/{id}/exec"),
            &json!({"cmd": PROFILE_STATUS}).to_string(),
            200,
        )
        .await;
    assert_eq!(result["result"]["exit_code"], 0, "{result}");
    assert_profile(
        result["result"]["stdout"].as_str().unwrap(),
        effective,
        bounding,
        nnp,
    );
}

pub(super) async fn verify_root_work(server: &Server, id: &str) {
    let cmd = json!({"cmd": ["sh", "-ec", r#"
            test "$(id -u)" = 0
            addgroup -g 1234 worker
            adduser -D -H -u 1234 -G worker worker
            mkdir /tmp/work
            chown worker:worker /tmp/work
            install -m 755 /bin/busybox /usr/local/bin/busybox
            su -s /bin/sh -c 'test "$(id -u):$(id -g)" = 1234:1234 &&
                /usr/local/bin/busybox touch /tmp/work/ready' worker
            test "$(stat -c '%u:%g' /tmp/work/ready)" = 1234:1234
        "#]});
    let result = server
        .api("POST", &format!("/{id}/exec"), &cmd.to_string(), 200)
        .await;
    assert_eq!(result["result"]["exit_code"], 0, "{result}");
}

pub(super) fn test_engine(backend: &str, dir: &TempDir) -> Command {
    let mut cmd = Command::new(backend);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.path());
    if backend == "podman" {
        podman_environment(&mut cmd);
        cmd.arg("--remote=false");
    }
    cmd
}

pub(super) async fn with_test_image(
    backend: &str,
    base: &str,
    image_config: &str,
    check: impl AsyncFnOnce(&str, &TempDir),
) {
    let dir = TempDir::new().unwrap();
    let image = format!(
        "localhost/sandport-security-test:{}",
        Uuid::new_v4().simple()
    );
    fs::write(
        dir.path().join("Dockerfile"),
        format!("FROM {base}\n{image_config}\nCMD [\"sleep\",\"infinity\"]\n"),
    )
    .unwrap();
    let build = test_engine(backend, &dir)
        .current_dir(&dir)
        .args(["build", "--network=none", "-t", &image, "."])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let result = AssertUnwindSafe(check(&image, &dir)).catch_unwind().await;
    let remove = test_engine(backend, &dir)
        .args(["image", "rm", "--no-prune", &image])
        .output()
        .unwrap();
    assert!(
        remove.status.success(),
        "{}",
        String::from_utf8_lossy(&remove.stderr)
    );
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
#[ignore = "requires a static binary, Docker BuildKit and cached alpine:3.22"]
async fn docker_template_security() {
    with_test_image(
        "docker",
        "docker.io/library/alpine:3.22",
        "",
        async |image, _| {
            for cli in [false, true] {
                for (custom, allow_setuid) in [(true, false), (true, true), (false, true)] {
                    let state = TempDir::new().unwrap();
                    let server = Server::start_with(&state, "docker", |cmd| {
                        if cli {
                            cmd.env("SANDPORT_DOCKER_CLI", "1");
                        }
                        if custom {
                            cmd.args(["--template", "custom", "--image", image]);
                        }
                        if allow_setuid {
                            cmd.arg("--allow-setuid");
                        }
                    })
                    .await;
                    server
                        .api("POST", "", r#"{"allow_setuid":true}"#, 400)
                        .await;
                    server
                        .with_sandbox(async |id| {
                            let mask = if custom { IMAGE_CAP_MASK } else { NO_CAPS };
                            let nnp = if custom && allow_setuid { "0" } else { "1" };
                            verify_profile(&server, id, mask, mask, nnp).await;
                            if custom {
                                verify_root_work(&server, id).await;
                                if !allow_setuid {
                                    super::processes::verify_process_profile(&server, id).await;
                                }
                            }
                        })
                        .await;
                }
            }
        },
    )
    .await;

    with_test_image(
        "docker",
        "docker.io/library/alpine:3.22",
        "USER 1234:1234",
        async |image, _| {
            for cli in [false, true] {
                let state = TempDir::new().unwrap();
                let server = Server::start_with(&state, "docker", |cmd| {
                    if cli {
                        cmd.env("SANDPORT_DOCKER_CLI", "1");
                    }
                    cmd.args(["--template", "custom", "--image", image]);
                })
                .await;
                server
                    .with_sandbox(async |id| {
                        verify_profile(&server, id, NO_CAPS, IMAGE_CAP_MASK, "1").await;
                    })
                    .await;
            }
        },
    )
    .await;
}

#[tokio::test]
#[ignore = "requires a static binary, Docker BuildKit and cached alpine:3.22"]
async fn docker_replacement_preserves_anonymous_volumes() {
    verify_volume_replacement("docker").await;
}

#[tokio::test]
#[ignore = "requires a static binary, rootless Podman with delegated cgroups and alpine:3.22"]
async fn optional_runtime_podman_replacement_preserves_anonymous_volumes() {
    verify_volume_replacement("podman").await;
}

// Runs the export and restore commands documented in docs/operations.md.
async fn verify_volume_replacement(backend: &str) {
    const STATE: &str = "cd /image-data && stat -c '%a %u:%g %N' key link 'a dir' 'a dir/file' && cat key 'a dir/file'";
    let config = "RUN mkdir /image-data && touch /image-data/seed\nVOLUME /image-data";
    with_test_image(backend, "docker.io/library/alpine:3.22", config, async |image, dir| {
        let state = TempDir::new().unwrap();
        let server = Server::start_with(&state, backend, |cmd| {
            if backend == "podman" {
                podman_environment(cmd);
            }
            cmd.args(["--template", "custom", "--image", image]);
        })
        .await;
        let exec = async |id: &str, cmd: &str| {
            let body = json!({"cmd": cmd}).to_string();
            let result = server
                .api("POST", &format!("/{id}/exec"), &body, 200)
                .await;
            assert_eq!(result["result"]["exit_code"], 0, "{result}");
            result["result"]["stdout"].as_str().unwrap().to_owned()
        };
        let engine = |args: &[&str], input: Stdio| {
            let output = test_engine(backend, dir)
                .args(args)
                .stdin(input)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            output.stdout
        };
        let archive = dir.path().join("image-data.tar");
        let mut volume = String::new();
        let mut before = String::new();
        server
            .with_sandbox(async |id| {
                let mounts = server.api("GET", &format!("/{id}/volumes"), "", 200).await;
                assert_eq!(mounts["mounts"], json!([]));
                let name = format!("sandport-{id}");
                let args = ["inspect", "--type", "container", "--format", "{{json .Mounts}}", &name];
                let mounts: Vec<Value> =
                    serde_json::from_slice(&engine(&args, Stdio::null())).unwrap();
                let mount = mounts
                    .iter()
                    .find(|m| m["Type"] == "volume" && m["Destination"] == "/image-data")
                    .unwrap();
                volume = mount["Name"].as_str().unwrap().to_owned();
                exec(
                    id,
                    "cd /image-data && rm seed && echo secret > key && ln -s key link && mkdir 'a dir' \
                     && echo nested > 'a dir/file' && chmod 750 'a dir' && chmod 600 key \
                     && chown 55:66 'a dir' && chown 1234:1234 key",
                )
                .await;
                before = exec(id, STATE).await;
                assert!(before.contains("600 1234:1234 key"), "{before}");
                server.api("POST", &format!("/{id}/stop"), "", 200).await;
                let tar = engine(
                    &[
                        "run", "--rm", "--network", "none", "--volumes-from", &format!("{name}:ro"),
                        "docker.io/library/alpine:3.22", "tar", "-C", "/image-data", "-cf", "-", ".",
                    ],
                    Stdio::null(),
                );
                fs::write(&archive, tar).unwrap();
            })
            .await;
        let inspect = test_engine(backend, dir)
            .args(["volume", "inspect", &volume])
            .output()
            .unwrap();
        assert!(!inspect.status.success(), "deletion kept {volume}");
        server
            .with_sandbox(async |id| {
                server.api("POST", &format!("/{id}/stop"), "", 200).await;
                engine(
                    &[
                        "run", "--rm", "-i", "--network", "none", "--volumes-from",
                        &format!("sandport-{id}"), "docker.io/library/alpine:3.22", "sh", "-ec",
                        "find /image-data -mindepth 1 -delete; tar -C /image-data -xpf -",
                    ],
                    fs::File::open(&archive).unwrap().into(),
                );
                server.api("POST", &format!("/{id}/start"), "", 200).await;
                assert_eq!(exec(id, STATE).await, before);
                exec(id, "test ! -e /image-data/seed").await;
            })
            .await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a static binary, local Docker and alpine:3.22"]
async fn docker_ssh_transport() {
    let dir = TempDir::new().unwrap();
    let ssh = dir.path().join("ssh");
    // Exercise Docker's real SSH transport without opening a socket or needing SSH keys.
    fs::write(
        &ssh,
        r#"#!/bin/sh
set -eu
case "$*" in
    *"sandport.invalid docker system dial-stdio")
        exec docker --host unix:///var/run/docker.sock system dial-stdio ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let created = Command::new("docker")
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", "/usr/bin:/bin")
        .args([
            "context",
            "create",
            "dedicated",
            "--docker",
            "host=ssh://sandport.invalid",
        ])
        .output()
        .unwrap();
    assert!(created.status.success());
    let server = Server::start_with(&dir, "docker-remote", |cmd| {
        cmd.env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .args(["--docker-context", "dedicated"]);
    })
    .await;
    verify_workspace(&server).await;
}

#[tokio::test]
#[ignore = "requires a static binary, rootless Podman with delegated cgroups and alpine:3.22"]
async fn optional_runtime_podman() {
    let dir = TempDir::new().unwrap();
    let server = Server::start_with(&dir, "podman", podman_environment).await;
    verify_workspace(&server).await;
}

pub(super) fn podman_environment(cmd: &mut Command) {
    for key in [
        "HOME",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
}

#[tokio::test]
#[ignore = "requires a static binary, rootless Podman with delegated cgroups and alpine:3.22"]
async fn optional_runtime_podman_template_security() {
    for (user, effective) in [("", IMAGE_CAP_MASK), ("USER 1234:1234", NO_CAPS)] {
        with_test_image(
            "podman",
            "docker.io/library/alpine:3.22",
            user,
            async |image, dir| {
                let server = Server::start_with(dir, "podman", |cmd| {
                    podman_environment(cmd);
                    cmd.args(["--template", "custom", "--image", image]);
                })
                .await;
                server
                    .with_sandbox(async |id| {
                        verify_profile(&server, id, effective, IMAGE_CAP_MASK, "1").await;
                    })
                    .await;
            },
        )
        .await;
    }
}

#[tokio::test]
async fn startup_retries_leftovers_of_another_user_in_a_confined_helper() {
    for backend in ["podman", "gvisor"] {
        let dir = TempDir::new().unwrap();
        fixture(&dir, backend);
        let start = async || {
            fs::write(dir.path().join("calls"), "").unwrap();
            Server::start_with(&dir, backend, |cmd| configure(cmd, &dir, backend)).await
        };
        let calls = || fs::read_to_string(dir.path().join("calls")).unwrap();
        drop(start().await);
        let volumes = dir.path().join("data/volumes");
        let lost = volumes.join(".tmpLost");
        fs::create_dir_all(lost.join("deleted")).unwrap();
        // Only the owner's missing rights can stand in for another owner here.
        fs::set_permissions(&volumes, fs::Permissions::from_mode(0o500)).unwrap();
        let refusal = dir.path().join("create-error");
        fs::write(&refusal, "No such image: alpine:3.22").unwrap();
        let old = "a".repeat(64);
        fs::write(dir.path().join("helper"), &old).unwrap();
        let server = start().await;
        wait_until("helper refused", async || calls().contains("create ")).await;
        assert!(lost.exists());
        drop(server);

        let log = calls();
        let marker = hex::encode(Sha256::digest(
            fs::canonicalize(dir.path().join("data"))
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        ));
        let search = format!(
            "ps -aq --no-trunc --filter label=sandport.cleanup={marker} --filter name=sandport-cleanup-"
        );
        let mut searches = log.lines().filter(|s| s.contains("label=sandport.cleanup"));
        assert!(searches.all(|s| s.starts_with(&search)), "{log}");
        let removed = log.find(&format!("rm -fv {old}")).expect("old helper kept");
        assert!(removed < log.find("create ").unwrap(), "{log}");
        assert!(!log.contains("start "), "{log}");

        fs::remove_file(refusal).unwrap();
        let _server = start().await;
        wait_until("leftover removed", async || !lost.exists()).await;
        let log = calls();
        let create = log.lines().find(|s| s.starts_with("create ")).unwrap();
        let data = fs::canonicalize(dir.path().join("data")).unwrap();
        let runtime = if backend == "podman" {
            ""
        } else {
            "--runtime=runc "
        };
        assert_eq!(
            create,
            format!(
                "create --name sandport-cleanup-tmpLost --label sandport.cleanup={marker} \
                 --pull=never --user=0:0 --userns=host --cap-drop=ALL --cap-add=DAC_OVERRIDE \
                 --cap-add=FOWNER --security-opt=no-new-privileges --network=none --read-only \
                 --log-driver=none --no-healthcheck --cpus=1 --memory=128m --pids-limit=64 \
                 --workdir=/ --mount type=bind,src={},target=/.sandport,readonly \
                 --mount type=bind,src={}/volumes/.tmpLost,target=/trash \
                 --entrypoint=/.sandport {runtime}alpine:3.22 --empty-trash",
                env!("CARGO_BIN_EXE_sandport"),
                data.display(),
            )
        );
        assert!(!dir.path().join("helper").exists(), "{log}");
    }
}

async fn verify_workspace(server: &Server) {
    server
        .with_sandbox(async |id| {
            let exec = format!("/{id}/exec");
            let result = server
                .api(
                    "POST",
                    &exec,
                    r#"{"cmd":"echo saved > /workspace/name"}"#,
                    200,
                )
                .await;
            assert_eq!(result["result"]["exit_code"], 0);
            server.api("POST", &format!("/{id}/restart"), "", 200).await;
            let result = server
                .api("POST", &exec, r#"{"cmd":"cat /workspace/name"}"#, 200)
                .await;
            assert_eq!(result["result"]["stdout"], "saved\n");
        })
        .await;
}

async fn sandbox() -> (TempDir, Server, String) {
    let dir = TempDir::new().unwrap();
    fixture(&dir, "gvisor");
    let server = Server::start_with(&dir, "gvisor", |cmd| configure(cmd, &dir, "gvisor")).await;
    let row = server.api("POST", "", "{}", 201).await;
    let path = format!("/{}", row["id"].as_str().unwrap());
    (dir, server, path)
}

// The fixture's guest reads its input to the end. A process launch keeps that input open, so it stalls.
#[tokio::test]
async fn a_stalled_launch_does_not_hold_the_sandbox() {
    let (dir, server, path) = sandbox().await;
    let processes = format!("{path}/processes");
    let inspect = async {
        timeout(Duration::from_secs(5), async {
            while !dir.path().join("input").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        timeout(Duration::from_secs(2), server.api("GET", &path, "", 200))
            .await
            .expect("a stalled guest blocked its sandbox")
    };
    let launch = server.api("POST", &processes, r#"{"cmd":"true"}"#, 502);
    let (error, _) = tokio::join!(launch, inspect);
    assert_eq!(error["code"], "guest_failed");
}

#[tokio::test]
async fn a_hostile_guest_reply_does_not_multiply_in_server_memory() {
    let (dir, server, path) = sandbox().await;
    let exec = format!("{path}/exec");
    let body = format!("[{}0]", r#"{"":0},"#.repeat(200_000));
    let reply = format!(r#"{{"Status":200,"Body":{body},"Data":null,"Total":0}}"#);
    fs::write(dir.path().join("reply"), reply).unwrap();
    let peak = || {
        let status = fs::read_to_string(format!("/proc/{}/status", server.child.id())).unwrap();
        let line = status.lines().find(|s| s.starts_with("VmHWM:")).unwrap();
        line.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap()
            >> 10
    };
    let before = peak();
    let res = server
        .send(server.request("POST", &exec), r#"{"cmd":"true"}"#)
        .await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.body(), body.as_bytes());
    let used = peak() - before;
    assert!(used < 32, "a 1.4 MB reply took {used} MiB");
}

#[tokio::test]
async fn one_sandbox_cannot_fill_the_host_with_helper_processes() {
    let (dir, server, path) = sandbox().await;
    let exec = format!("{path}/exec");
    let hold = dir.path().join("hold");
    fs::write(&hold, "").unwrap();
    let requests = (0..40).map(|_| server.api("POST", &exec, r#"{"cmd":"true"}"#, 200));
    let count = async {
        let started = || {
            let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
            calls.lines().filter(|s| s.starts_with("exec ")).count()
        };
        timeout(Duration::from_secs(10), async {
            while started() < 32 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the sandbox never reached its limit");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let helpers = started();
        fs::remove_file(hold).unwrap();
        helpers
    };
    // The remaining requests wait for a free helper and then succeed.
    let (_, helpers) = tokio::join!(futures_util::future::join_all(requests), count);
    assert_eq!(helpers, 32);
}

#[tokio::test]
async fn a_deeply_nested_guest_reply_is_refused() {
    let (dir, server, path) = sandbox().await;
    let exec = format!("{path}/exec");
    // The reply object adds one level to its body.
    for (depth, status) in [(126, 200), (127, 502)] {
        let body = format!("{}\"]\\\"[\"{}", "[".repeat(depth), "]".repeat(depth));
        let reply = format!(r#"{{"Status":200,"Body":{body},"Data":null,"Total":0}}"#);
        fs::write(dir.path().join("reply"), reply).unwrap();
        server.api("POST", &exec, r#"{"cmd":"true"}"#, status).await;
    }
}

#[tokio::test]
async fn one_sandbox_cannot_reserve_the_memory_of_others() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (_dir, server, path) = sandbox().await;
    let uri = server.base.parse::<axum::http::Uri>().unwrap();
    let address = uri.authority().unwrap().as_str();
    // Announce twelve 16 MiB uploads and send none of the data.
    let uploads = (0..12).map(|_| async {
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let head = format!(
            "PUT /v1/sandboxes{path}/files?path=/a HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\nContent-Length: 16777216\r\n\r\n",
            server.key
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        let mut reply = vec![0; 1024];
        let read = timeout(Duration::from_secs(8), socket.read(&mut reply)).await;
        read.ok().map(|n| String::from_utf8_lossy(&reply[..n.unwrap()]).to_lowercase())
    });
    let other = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let row = server.api("POST", "", "{}", 201).await;
        let exec = format!("/{}/exec", row["id"].as_str().unwrap());
        server.api("POST", &exec, r#"{"cmd":"true"}"#, 200).await;
    };
    let (replies, ()) = tokio::join!(futures_util::future::join_all(uploads), other);
    let refused: Vec<_> = replies.into_iter().flatten().collect();
    assert_eq!(refused.len(), 4, "{refused:?}");
    for reply in refused {
        assert!(reply.starts_with("http/1.1 429"), "{reply}");
        assert!(reply.contains("\r\nretry-after: 5\r\n"), "{reply}");
    }
}

#[tokio::test]
async fn small_requests_reserve_only_the_size_they_announce() {
    use tokio::io::AsyncWriteExt;
    let (_dir, server, path) = sandbox().await;
    let uri = server.base.parse::<axum::http::Uri>().unwrap();
    let address = uri.authority().unwrap().as_str();
    let mut stalled = Vec::new();
    for _ in 0..8 {
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let head = format!(
            "POST /v1/sandboxes{path}/exec HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\nContent-Length: 20\r\n\r\n{{",
            server.key
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        stalled.push(socket);
    }
    sleep(Duration::from_millis(300)).await;
    server
        .api("POST", &format!("{path}/exec"), r#"{"cmd":"true"}"#, 200)
        .await;
}

#[tokio::test]
async fn a_lost_create_keeps_neither_its_volume_nor_its_key() {
    let dir = TempDir::new().unwrap();
    fixture(&dir, "gvisor");
    let server = Server::start_with(&dir, "gvisor", |cmd| configure(cmd, &dir, "gvisor")).await;
    let volume = Request::put(server.base.replace("/sandboxes", "/volumes/demo"))
        .header("authorization", format!("Bearer {}", server.key));
    assert_eq!(server.send(volume, "{}").await.status(), 201);
    let lost = dir.path().join("create-error");
    fs::write(&lost, "error during connect: EOF\n").unwrap();
    let absent = dir.path().join("absent");
    fs::write(&absent, "").unwrap();
    let body = r#"{"name":"mine","volumes":{"/data":{"volume":"demo"}}}"#;
    assert_eq!(server.create("same-request", body).await.0, 503);
    fs::remove_file(lost).unwrap();
    fs::remove_file(absent).unwrap();
    let (status, row) = server.create("same-request", body).await;
    assert_eq!(status, 201, "{row}");
    assert_eq!(row["name"], "mine");
}

async fn two_slots(dir: &TempDir) -> Server {
    fixture(dir, "gvisor");
    Server::start_with(dir, "gvisor", |cmd| {
        configure(cmd, dir, "gvisor");
        cmd.args(["--max-sandboxes", "2"]);
    })
    .await
}

fn large_variable() -> String {
    json!({"env":{"LARGE":"x".repeat(70 << 10)}}).to_string()
}

#[tokio::test]
async fn a_variable_the_cli_cannot_read_takes_no_slot() {
    let dir = TempDir::new().unwrap();
    let server = two_slots(&dir).await;
    let absent = dir.path().join("absent");
    fs::write(&absent, "").unwrap();
    let mut refusals = Vec::new();
    for _ in 0..2 {
        let request = server.request("POST", "");
        refusals.push(server.send(request, large_variable()).await.status());
    }
    fs::remove_file(absent).unwrap();
    server.api("POST", "", "{}", 201).await;
    assert_eq!(refusals, [413, 413]);
    // The longest line that fits the CLI's buffer together with its line break.
    let longest = json!({"env":{"A":"x".repeat(65_533)}}).to_string();
    server.api("POST", "", &longest, 201).await;
}

#[tokio::test]
async fn lost_creates_do_not_use_up_the_sandbox_limit() {
    let dir = TempDir::new().unwrap();
    let server = two_slots(&dir).await;
    let (lost, absent) = (dir.path().join("create-error"), dir.path().join("absent"));
    fs::write(&lost, "error during connect: EOF\n").unwrap();
    fs::write(&absent, "").unwrap();
    for _ in 0..3 {
        let reply = server.api("POST", "", "{}", 503).await;
        assert_eq!(reply["code"], "unavailable");
    }
    fs::remove_file(lost).unwrap();
    fs::remove_file(absent).unwrap();
    let key = format!("Bearer {}", server.key);
    let request = Request::get(server.base.replace("/sandboxes", "/diagnostics"));
    let status = server.send(request.header("authorization", key), "").await;
    assert_eq!(super::decode(&status)["reserved"]["sandboxes"], 0);
    server.api("POST", "", "{}", 201).await;
    server.api("POST", "", "{}", 201).await;
    server.api("POST", "", "{}", 409).await;
}

#[tokio::test]
#[ignore = "requires a static binary, Docker and alpine:3.22"]
async fn docker_reads_or_refuses_a_large_variable() {
    // The Engine API has no line limit. The CLI does.
    for (cli, status) in [("0", 201), ("1", 413)] {
        let dir = TempDir::new().unwrap();
        let server = Server::start_with(&dir, "docker", |cmd| {
            cmd.env("SANDPORT_DOCKER_CLI", cli);
        })
        .await;
        let row = server.api("POST", "", &large_variable(), status).await;
        if status == 413 {
            assert_eq!(row["code"], "invalid_env");
            // One byte less than the limit, on the real CLI.
            let fits = json!({"env":{"A":"x".repeat(65_533)}}).to_string();
            let row = server.api("POST", "", &fits, 201).await;
            server
                .api(
                    "DELETE",
                    &format!("/{}", row["id"].as_str().unwrap()),
                    "",
                    200,
                )
                .await;
            continue;
        }
        let path = format!("/{}", row["id"].as_str().unwrap());
        let body = r#"{"cmd":"printenv LARGE | wc -c"}"#;
        let output = server.api("POST", &format!("{path}/exec"), body, 200).await;
        server.api("DELETE", &path, "", 200).await;
        assert_eq!(output["result"]["stdout"], "71681\n", "{output}");
    }
}

// Sandport tells a refusal from a lost daemon by the engine's own words, so check them on a real one.
async fn verify_refusal(backend: &str, configure: impl FnOnce(&mut Command)) {
    let dir = TempDir::new().unwrap();
    let server = Server::start_with(&dir, backend, |cmd| {
        configure(cmd);
        cmd.args(["--image", "localhost/sandport-missing:none"]);
    })
    .await;
    let reply = server.api("POST", "", "{}", 503).await;
    assert_eq!(reply["code"], "container_create_failed", "{reply}");
    assert_eq!(server.api("GET", "", "", 200).await, json!([]));
}

#[tokio::test]
#[ignore = "requires a static binary and Docker"]
async fn docker_refusals_leave_no_record() {
    verify_refusal("docker", |cmd| {
        cmd.env("SANDPORT_DOCKER_CLI", "1");
    })
    .await;
    let name = format!("sandport-test-{}", Uuid::new_v4().simple());
    let network = |action| {
        let args = ["network", action, &name];
        Command::new("docker").args(args).output().unwrap()
    };
    assert!(network("create").status.success());
    let repeated = network("create");
    assert!(network("rm").status.success());
    let error = String::from_utf8_lossy(&repeated.stderr);
    assert!(!repeated.status.success());
    assert!(
        error
            .lines()
            .any(|line| line.starts_with("Error response from daemon: ")),
        "{error}"
    );
}

#[tokio::test]
#[ignore = "requires a static binary and rootless Podman with delegated cgroups"]
async fn optional_runtime_podman_refusals_leave_no_record() {
    verify_refusal("podman", podman_environment).await;
}
