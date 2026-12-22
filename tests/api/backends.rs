use super::{Server, command};
use futures_util::FutureExt;
use serde_json::json;
use std::{
    fs, os::unix::fs::PermissionsExt, panic::AssertUnwindSafe, process::Command, time::Duration,
};
use tempfile::TempDir;
use tokio::time::timeout;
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
case "$1" in
    info)
        if [ -e info ]; then /bin/cat info; exit 0; fi
        case "$MODE" in
            podman) echo '{"host":{"security":{"rootless":true},"serviceIsRemote":false,"cgroupVersion":"v2","cgroupControllers":["cpu","memory","pids"]}}' ;;
            gvisor) echo '{"runsc":{"path":"/usr/local/bin/runsc"}}' ;;
            docker-remote) /bin/cat daemon ;;
        esac ;;
    image|network|rm) : ;;
    create) /bin/cat > env; echo created > state ;;
    inspect)
        case "$5" in
            *State.Status*)
                read -r state < state
                case "$MODE" in
                    podman) echo "$id $state" ;;
                    gvisor)
                        if [ -e mismatch ]; then runtime=runc; else runtime=runsc; fi
                        echo "$id $state $runtime 172.30.0.2" ;;
                    docker-remote) echo "$id $state 172.30.0.2" ;;
                esac ;;
            *) printf '%s %064d\n' "$id" 1 ;;
        esac ;;
    start) echo running > state ;;
    stop) echo exited > state ;;
    exec)
        test "$2" = -i
        test "$4" = /.sandport
        test "$5" = --guest
        /bin/cat > input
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

#[tokio::test]
async fn gvisor_refuses_a_mismatched_runtime_before_start() {
    let dir = TempDir::new().unwrap();
    fixture(&dir, "gvisor");
    fs::write(dir.path().join("mismatch"), "").unwrap();
    let server = Server::start_with(&dir, "gvisor", |cmd| configure(cmd, &dir, "gvisor")).await;
    server.api("POST", "", "{}", 503).await;
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(calls.contains("--runtime=runsc"));
    assert!(!calls.lines().any(|line| line.starts_with("start ")));
    assert!(calls.contains("rm -fv ") && calls.contains("network rm "));
}

#[tokio::test]
async fn lifecycle_uses_selected_engine_and_pins_remote_daemon_identity() {
    for backend in ["podman", "gvisor", "docker-remote"] {
        if backend == "podman" && rustix::process::geteuid().is_root() {
            continue;
        }
        let dir = TempDir::new().unwrap();
        fixture(&dir, backend);
        let start = || Server::start_with(&dir, backend, |cmd| configure(cmd, &dir, backend));
        let server = start().await;
        if backend != "gvisor" {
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
            .find(|line| line.starts_with("create "))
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
    for backend in ["podman", "gvisor", "docker-remote"] {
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
            .find(|line| line.starts_with("create "))
            .unwrap();
        assert!(create.contains("--cap-drop=ALL"));
        assert!(create.contains("--security-opt no-new-privileges"));
        assert!(!create.contains("unconfined"));
        let caps: Vec<_> = create
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .filter_map(|pair| (pair[0] == "--cap-add").then_some(pair[1]))
            .collect();
        assert_eq!(
            caps,
            [
                "CHOWN",
                "DAC_OVERRIDE",
                "FOWNER",
                "FSETID",
                "KILL",
                "SETGID",
                "SETUID",
                "NET_BIND_SERVICE"
            ]
        );
    }
}

pub(super) const IMAGE_CAP_MASK: &str = "00000000000004fb";
pub(super) const PROFILE_STATUS: &str =
    "awk '/^(CapEff|CapBnd|NoNewPrivs):/ {print $1, $2}' /proc/self/status";

pub(super) fn assert_profile(output: &str, mask: &str, nnp: &str) {
    assert_eq!(
        output,
        format!("CapEff: {mask}\nCapBnd: {mask}\nNoNewPrivs: {nnp}\n")
    );
}

async fn verify_profile(server: &Server, id: &str, custom: bool, allow_setuid: bool) {
    let mask = if custom {
        IMAGE_CAP_MASK
    } else {
        "0000000000000000"
    };
    let nnp = if custom && allow_setuid { "0" } else { "1" };
    let exec = format!("/{id}/exec");
    let result = server
        .api(
            "POST",
            &exec,
            &json!({"cmd": PROFILE_STATUS}).to_string(),
            200,
        )
        .await;
    assert_eq!(result["result"]["exit_code"], 0, "{result}");
    assert_profile(result["result"]["stdout"].as_str().unwrap(), mask, nnp);
    if custom {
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
        let result = server.api("POST", &exec, &cmd.to_string(), 200).await;
        assert_eq!(result["result"]["exit_code"], 0, "{result}");
    }
}

#[tokio::test]
#[ignore = "requires a static binary, Docker BuildKit and cached alpine:3.22"]
async fn docker_template_security() {
    let dir = TempDir::new().unwrap();
    let image = format!("sandport-security-test:{}", Uuid::new_v4().simple());
    let docker = || {
        let mut cmd = Command::new("docker");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.path());
        cmd
    };
    fs::write(
        dir.path().join("Dockerfile"),
        "FROM alpine:3.22\nCMD [\"sleep\",\"infinity\"]\n",
    )
    .unwrap();
    let build = docker()
        .current_dir(&dir)
        .args(["build", "--network=none", "-t", &image, "."])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let result = AssertUnwindSafe(async {
        for cli in [false, true] {
            for (custom, allow_setuid) in [(true, false), (true, true), (false, true)] {
                let state = TempDir::new().unwrap();
                let server = Server::start_with(&state, "docker", |cmd| {
                    if cli {
                        cmd.env("SANDPORT_DOCKER_CLI", "1");
                    }
                    if custom {
                        cmd.args(["--template", "custom", "--image", &image]);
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
                        verify_profile(&server, id, custom, allow_setuid).await;
                    })
                    .await;
            }
        }
    })
    .catch_unwind()
    .await;
    let remove = docker()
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
#[ignore = "requires a static binary, Docker with runsc and alpine:3.22"]
async fn optional_runtime_gvisor() {
    let dir = TempDir::new().unwrap();
    verify_workspace(&Server::start(&dir, "gvisor").await).await;
}

#[tokio::test]
#[ignore = "requires a static binary, rootless Podman with delegated cgroups and alpine:3.22"]
async fn optional_runtime_podman() {
    let dir = TempDir::new().unwrap();
    let server = Server::start_with(&dir, "podman", |cmd| {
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
    })
    .await;
    verify_workspace(&server).await;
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
