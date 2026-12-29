use super::Server;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tempfile::TempDir;
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

async fn start(dir: &TempDir) -> Server {
    start_backend(dir, false).await
}

// The daemon's PATH contains only this fixture. Each test controls its own backend state.
async fn start_backend(dir: &TempDir, live: bool) -> Server {
    let docker = dir.path().join("docker");
    if !docker.exists() {
        fs::write(
            &docker,
            r#"#!/bin/sh
set -eu
for last do :; done
id=${last#sandport-}
case "$1" in
    exec)
        test "$4" = --mount-status
        if [ -f flood ]; then exec /usr/bin/head -c 67108864 /dev/zero; fi
        while [ -f exec.hold ]; do echo "$2" > exec.waiting; /bin/sleep 0.02; done
        path="data/live/${2#sandport-}/${5#/drives/}"
        if [ ! -e "$path" ]; then echo absent; exit 0; fi
        if [ "${5##*/}" = view ]; then mode=true; else mode=false; fi
        /usr/bin/stat -c "%d %i $mode" "$path" ;;
    inspect)
        if [ -f absent ]; then echo "No such object" >&2; exit 1; fi
        case "$5" in
            *State.Status*)
                read -r state < "$id.state"
                printf '%s %s 127.0.0.1\n' "$id" "$state" ;;
            *)
                if [ -f "$id.foreign" ]; then id=foreign; fi
                printf '%s %064d\n' "$id" 1 ;;
        esac ;;
    start|stop)
        if [ -f "$1.hold" ] || [ -f "$id.hold" ]; then
            echo "$id" > "$1.waiting"
            while [ -f "$1.hold" ] || [ -f "$id.hold" ]; do /bin/sleep 0.02; done
        fi
        if [ -f "$id.fail" ]; then
            echo "$1" >> "$id.attempts"
            exit 1
        fi
        if [ "$1" = start ]; then echo running; else echo exited; fi > "$id.state"
        if [ -f "$id.drop" ]; then
            echo "$1" >> "$id.dropped"
            exit 1
        fi ;;
    rm)
        echo "$last" >> removed
        if [ -d data/sandport.sqlite3-journal ]; then /bin/rmdir data/sandport.sqlite3-journal; fi ;;
    network) if [ "$2" = rm ]; then echo "$last" >> network-removed; fi ;;
    image|create) : ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
    }
    Server::start_with(dir, "docker", |cmd| {
        cmd.env("SANDPORT_DOCKER_CLI", "1")
            .env("PATH", dir.path())
            .args(["--max-sandboxes", "2"]);
        if live {
            cmd.arg("--live-mounts");
        }
    })
    .await
}

pub(super) async fn volume(
    server: &Server,
    method: &str,
    path: &str,
    body: &str,
    status: u16,
) -> Value {
    let base = server.base.strip_suffix("sandboxes").unwrap();
    let req = server
        .request(method, "")
        .uri(format!("{base}volumes/demo{path}"));
    let res = server.send(req, body.to_owned()).await;
    assert_eq!(res.status(), status, "{method} {path}: {:?}", res.body());
    super::decode(&res)
}

async fn inventory(server: &Server, id: &str, state: &str) {
    let list = volume(server, "GET", "/mounts", "", 200).await;
    let mounts = list["mounts"].as_array().unwrap();
    assert_eq!(mounts.len(), 2);
    for m in mounts {
        assert_eq!(m["sandbox_id"], id);
        assert_eq!(m["state"], state);
    }
}

// On panic, detach the fixture as one tree. Never recursively walk mount points.
struct Scratch(TempDir);
impl Drop for Scratch {
    fn drop(&mut self) {
        use rustix::mount::{UnmountFlags, unmount};
        let _ = unmount(self.0.path(), UnmountFlags::DETACH | UnmountFlags::NOFOLLOW);
        let _ = fs::remove_dir(self.0.path());
    }
}

fn scratch() -> Scratch {
    use rustix::mount::{MountFlags, mount};

    let map = fs::read_to_string("/proc/self/uid_map").unwrap();
    let fields = map.split_whitespace().collect::<Vec<_>>();
    assert!(
        matches!(fields.as_slice(), ["0", _, "1"]),
        "requires unshare"
    );
    assert!(
        !fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .contains(" shared:")
    );
    let tmp = Scratch(
        tempfile::Builder::new()
            .disable_cleanup(true)
            .tempdir()
            .unwrap(),
    );
    mount(
        "tmpfs",
        tmp.0.path(),
        "tmpfs",
        MountFlags::NODEV | MountFlags::NOSUID,
        c"mode=0700,size=16m",
    )
    .unwrap();
    tmp
}

#[tokio::test]
#[ignore = "run in unshare --user --map-root-user --mount --propagation private"]
async fn isolated_live_mounts_survive_restart_and_guard_attached_volumes() {
    use rustix::mount::{UnmountFlags, unmount};

    let tmp = scratch();
    let dir = &tmp.0;
    let server = start_backend(dir, true).await;
    let drive = volume(&server, "PUT", "", r#"{"type":"sharedfs"}"#, 201).await;
    let restore = json!({"to":drive["head_commit_id"]}).to_string();
    let row = server.api("POST", "", "{}", 201).await;
    let id = row["id"].as_str().unwrap();
    let path = |name| format!("/{id}/volumes/%2Fdrives%2F{name}");
    for (name, read_only) in [("edit", false), ("view", true)] {
        let body =
            json!({"volume":"demo","share":"node","subdir":"/users/alex","read_only":read_only});
        let added = server
            .api("POST", &path(name), &body.to_string(), 201)
            .await;
        assert_eq!(added["volume_id"], drive["id"]);
        assert_eq!(added["read_only"], read_only);
        assert_eq!(server.api("GET", &path(name), "", 200).await, added);
    }
    let base = dir.path().join("data/live").join(id);
    let edit = base.join("edit");
    let view = base.join("view");
    fs::write(edit.join("file"), b"through mount").unwrap();
    assert_eq!(fs::read(view.join("file")).unwrap(), b"through mount");
    assert_eq!(
        fs::write(view.join("file"), b"denied")
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EROFS)
    );
    inventory(&server, id, "mounted").await;
    server.api("POST", &format!("/{id}/stop"), "", 200).await;
    inventory(&server, id, "parked").await;
    for (method, tail, body) in [("DELETE", "", ""), ("POST", "/restore", restore.as_str())] {
        assert_eq!(
            volume(&server, method, tail, body, 409).await["code"],
            "volume_busy"
        );
    }
    drop(server);
    unmount(&edit, UnmountFlags::NOFOLLOW).unwrap();
    assert!(!edit.join("file").exists());
    let server = start_backend(dir, true).await;
    inventory(&server, id, "parked").await;
    server.api("POST", &format!("/{id}/resume"), "", 200).await;
    inventory(&server, id, "mounted").await;
    assert_eq!(fs::read(edit.join("file")).unwrap(), b"through mount");
    // A guest with the whole volume can move a folder that another sandbox mounts.
    let users = dir.path().join("data/volumes/demo");
    let users = users.join(drive["id"].as_str().unwrap()).join("users");
    fs::rename(users.join("alex"), users.join("moved")).unwrap();
    drop(server);
    let server = start_backend(dir, true).await;
    inventory(&server, id, "failed").await;
    fs::rename(users.join("moved"), users.join("alex")).unwrap();
    drop(server);
    let server = start_backend(dir, true).await;
    inventory(&server, id, "mounted").await;
    for name in ["edit", "view"] {
        let res = server.send(server.request("DELETE", &path(name)), "").await;
        assert_eq!(res.status(), 204);
        assert!(!base.join(name).exists());
    }
    assert_eq!(
        volume(&server, "GET", "/mounts", "", 200).await["mounts"],
        json!([])
    );
    volume(&server, "POST", "/restore", &restore, 200).await;
    server.api("DELETE", &format!("/{id}"), "", 200).await;
    assert!(!base.exists());
}

#[tokio::test]
#[ignore = "run in unshare --user --map-root-user --mount --propagation private"]
async fn isolated_live_mounts_with_a_removed_folder_do_not_block_startup() {
    use rustix::mount::{UnmountFlags, unmount};

    let tmp = scratch();
    let dir = &tmp.0;
    let server = start_backend(dir, true).await;
    volume(&server, "PUT", "", r#"{"type":"sharedfs"}"#, 201).await;
    let row = server.api("POST", "", "{}", 201).await;
    let id = row["id"].as_str().unwrap();
    let base = dir.path().join("data/live").join(id);
    let path = |name| format!("/{id}/volumes/%2Fdrives%2F{name}");
    for name in ["gone", "kept"] {
        let body = json!({"volume":"demo","share":"node","subdir":format!("/{name}")});
        server
            .api("POST", &path(name), &body.to_string(), 201)
            .await;
    }
    fs::write(base.join("kept/file"), b"kept").unwrap();
    volume(&server, "DELETE", "/files?path=/gone", "", 200).await;
    drop(server);
    for name in ["gone", "kept"] {
        unmount(base.join(name), UnmountFlags::NOFOLLOW).unwrap();
    }
    let server = start_backend(dir, true).await;
    assert_eq!(fs::read(base.join("kept/file")).unwrap(), b"kept");
    let res = server
        .send(server.request("DELETE", &path("gone")), "")
        .await;
    assert_eq!(res.status(), 204);
    server.api("DELETE", &format!("/{id}"), "", 200).await;
}

#[tokio::test]
#[ignore = "run in unshare --user --map-root-user --mount --propagation private"]
async fn isolated_live_mounts_bound_guest_status_output() {
    let tmp = scratch();
    let dir = &tmp.0;
    let server = start_backend(dir, true).await;
    volume(&server, "PUT", "", r#"{"type":"sharedfs"}"#, 201).await;
    let row = server.api("POST", "", "{}", 201).await;
    let path = format!("/{}/volumes/%2Fdrives%2Fa", row["id"].as_str().unwrap());
    let body = r#"{"volume":"demo","share":"node"}"#;

    let peak = || {
        let status = fs::read_to_string(format!("/proc/{}/status", server.child.id())).unwrap();
        let line = status.lines().find(|s| s.starts_with("VmHWM")).unwrap();
        let kib = line.split_whitespace().nth(1).unwrap();
        kib.parse::<u64>().unwrap()
    };
    let before = peak();
    fs::write(dir.path().join("flood"), b"").unwrap();
    server.api("POST", &path, body, 503).await;
    assert!(peak() - before < 32 << 10, "guest output was buffered");
}

#[tokio::test]
#[ignore = "run in unshare --user --map-root-user --mount --propagation private"]
async fn isolated_live_mounts_do_not_block_other_tenants_on_a_stalled_guest() {
    let tmp = scratch();
    let dir = &tmp.0;
    let server = start_backend(dir, true).await;
    volume(&server, "PUT", "", r#"{"type":"sharedfs"}"#, 201).await;
    let row = server.api("POST", "", "{}", 201).await;
    let path = format!("/{}/volumes/%2Fdrives%2Fa", row["id"].as_str().unwrap());
    let body = r#"{"volume":"demo","share":"node"}"#;
    let hold = dir.path().join("exec.hold");
    fs::write(&hold, b"").unwrap();
    let unrelated = async {
        wait_for(&dir.path().join("exec.waiting")).await;
        timeout(Duration::from_secs(5), server.api("POST", "", "{}", 201))
            .await
            .expect("unrelated creation blocked");
        fs::remove_file(&hold).unwrap();
    };
    tokio::join!(server.api("POST", &path, body, 201), unrelated);
}

async fn wait_for(path: &Path) {
    timeout(Duration::from_secs(5), async {
        while !path.metadata().is_ok_and(|m| m.len() > 0) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("backend command did not reach the barrier");
}

async fn cli(dir: &TempDir, flag: &str, archive: &str, success: bool) -> String {
    let out = timeout(
        Duration::from_secs(5),
        Command::new(env!("CARGO_BIN_EXE_sandport"))
            .args(["--data", "data", flag, archive])
            .current_dir(dir)
            .env_clear()
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let message = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.success(), success, "{flag} {archive}: {message}");
    message.into_owned()
}

#[tokio::test]
async fn offline_cli_checks_lock_integrity_and_restores_to_empty_data_only() {
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let (status, before) = server
        .create("original-create", r#"{"name":"saved"}"#)
        .await;
    assert_eq!(status, 201);
    let id = before["id"].as_str().unwrap();
    let file = dir.path().join(format!("data/boxes/{id}/workspace/file"));
    fs::write(&file, b"saved file").unwrap();
    for flag in ["--backup", "--restore"] {
        assert!(
            cli(&dir, flag, "snapshot.tar", false)
                .await
                .contains("locked")
        );
    }
    assert!(!dir.path().join("snapshot.tar").exists());
    drop(server);
    cli(&dir, "--backup", "snapshot.tar", true).await;
    cli(&dir, "--verify-backup", "snapshot.tar", true).await;
    cli(&dir, "--backup", "snapshot.tar", false).await;
    cli(&dir, "--restore", "snapshot.tar", false).await;
    assert_eq!(fs::read(&file).unwrap(), b"saved file");
    let data = dir.path().join("data");
    fs::rename(&data, dir.path().join("original")).unwrap();
    let mut broken = fs::read(dir.path().join("snapshot.tar")).unwrap();
    broken[512] ^= 1;
    fs::write(dir.path().join("broken.tar"), broken).unwrap();
    cli(&dir, "--verify-backup", "broken.tar", false).await;
    cli(&dir, "--restore", "broken.tar", false).await;
    assert!(data.read_dir().unwrap().next().is_none());
    cli(&dir, "--restore", "snapshot.tar", true).await;
    let restored = start(&dir).await;
    let (status, after) = restored
        .create("original-create", r#"{"name":"saved"}"#)
        .await;
    assert_eq!(status, 200);
    assert_eq!(after["id"], id);
    assert_eq!(after["replayed"], true);
    assert_eq!(fs::read(file).unwrap(), b"saved file");
}

#[tokio::test]
async fn concurrent_admission_and_independent_lifecycle_operations_drain_on_sigterm() {
    let dir = TempDir::new().unwrap();
    let mut server = start(&dir).await;
    let created = futures_util::future::join_all(
        ["request-one", "request-two", "request-three"].map(|key| server.create(key, "{}")),
    )
    .await;
    let ids = created
        .iter()
        .filter(|(status, _)| *status == 201)
        .map(|(_, b)| b["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    assert!(
        created
            .iter()
            .any(|(status, b)| *status == 409 && b["code"] == "capacity")
    );

    let hold = dir.path().join(format!("{}.hold", ids[0]));
    fs::write(&hold, b"").unwrap();
    let slow = format!("/{}/stop", ids[0]);
    let concurrent = async {
        wait_for(&dir.path().join("stop.waiting")).await;
        let fast = format!("/{}/stop", ids[1]);
        let reply = timeout(Duration::from_secs(5), server.api("POST", &fast, "", 200))
            .await
            .expect("unrelated sandbox blocked");
        assert_eq!(reply["state"], "stopped");
        assert_eq!(server.api("POST", "", "{}", 409).await["code"], "capacity");
        kill_process(Pid::from_child(&server.child), Signal::TERM).unwrap();
        let uri = server.base.parse::<axum::http::Uri>().unwrap();
        let address = uri.authority().unwrap().as_str();
        timeout(Duration::from_secs(5), async {
            while tokio::net::TcpStream::connect(address).await.is_ok() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("SIGTERM did not stop admission");
        fs::remove_file(hold).unwrap();
    };
    let (reply, ()) = tokio::join!(server.api("POST", &slow, "", 200), concurrent);
    assert_eq!(reply["state"], "stopped");
    timeout(Duration::from_secs(5), async {
        while server.child.try_wait().unwrap().is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SIGTERM did not drain");
    assert!(server.child.wait().unwrap().success());
    let reopened = start(&dir).await;
    let list = reopened.api("GET", "?state=stopped", "", 200).await;
    assert_eq!(list.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn client_disconnect_during_provisioning_preserves_the_claim_for_retry() {
    use tokio::io::AsyncWriteExt;
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let hold = dir.path().join("start.hold");
    let waiting = dir.path().join("start.waiting");
    fs::write(&hold, b"").unwrap();
    let uri = server.base.parse::<axum::http::Uri>().unwrap();
    let address = uri.authority().unwrap().as_str();
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!(
        "POST /v1/sandboxes HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\nIdempotency-Key: dropped-request\r\nContent-Length: 2\r\n\r\n{{}}",
        server.key
    );
    client.write_all(request.as_bytes()).await.unwrap();
    wait_for(&waiting).await;
    drop(client);
    let id = fs::read_to_string(waiting).unwrap();
    fs::remove_file(hold).unwrap();
    let (status, replay) = server.create("dropped-request", "{}").await;
    assert_eq!(status, 200);
    assert_eq!(replay["id"], id.trim());
    assert_eq!(replay["state"], "running");
    assert_eq!(replay["replayed"], true);
}

#[tokio::test]
async fn interrupted_provisioning_is_reconciled_before_accepting_requests() {
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let hold = dir.path().join("start.hold");
    let waiting = dir.path().join("start.waiting");
    fs::write(&hold, b"").unwrap();
    tokio::select! {
        _ = wait_for(&waiting) => (),
        response = server.create("interrupted", "{}") => panic!("create returned early: {response:?}"),
    }
    let id = fs::read_to_string(waiting).unwrap();
    let path = dir.path().join("data/boxes").join(id.trim());
    assert!(path.join("workspace").exists());
    drop(server);
    fs::remove_file(hold).unwrap();
    let reopened = start(&dir).await;
    assert_eq!(reopened.api("GET", "", "", 200).await, json!([]));
    assert!(!path.exists());
    for log in ["removed", "network-removed"] {
        assert_eq!(
            fs::read_to_string(dir.path().join(log)).unwrap().trim(),
            format!("{:064}", 1)
        );
    }
    assert_eq!(reopened.create("interrupted", "{}").await.0, 201);
}

#[tokio::test]
async fn restart_retries_unfinished_deletion_only_after_ownership_is_confirmed() {
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let sandbox = server.api("POST", "", "{}", 201).await;
    let id = sandbox["id"].as_str().unwrap();
    let foreign = dir.path().join(format!("{id}.foreign"));
    let workspace = dir.path().join("data/boxes").join(id);
    fs::write(&foreign, b"").unwrap();
    server.api("DELETE", &format!("/{id}"), "", 503).await;
    drop(server);
    assert!(workspace.exists());
    assert!(!dir.path().join("removed").exists());
    assert!(!dir.path().join("network-removed").exists());
    fs::remove_file(foreign).unwrap();
    let reopened = start(&dir).await;
    assert_eq!(reopened.api("GET", "", "", 200).await, json!([]));
    assert!(!workspace.exists());
    assert!(dir.path().join("removed").is_file());
    assert!(dir.path().join("network-removed").is_file());
}

#[tokio::test]
async fn deletion_removes_folders_the_guest_made_read_only() {
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let sandbox = server.api("POST", "", "{}", 201).await;
    let id = sandbox["id"].as_str().unwrap();
    let path = dir.path().join("data/boxes").join(id);
    // Go writes its module cache with read-only folders.
    let module = path.join("workspace/go/pkg/mod/example");
    fs::create_dir_all(&module).unwrap();
    fs::write(module.join("go.mod"), b"module example").unwrap();
    for (folder, mode) in [(module.as_path(), 0o555), (module.parent().unwrap(), 0)] {
        fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
    }
    server.api("DELETE", &format!("/{id}"), "", 200).await;
    assert!(!path.exists());
    assert_eq!(server.api("GET", "", "", 200).await, json!([]));
}

#[tokio::test]
async fn deletion_survives_deeply_nested_guest_folders() {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    // TempDir also deletes recursively, which would abort every test here if this one fails.
    let dir = tempfile::Builder::new()
        .disable_cleanup(true)
        .tempdir()
        .unwrap();
    let server = start(&dir).await;
    let sandbox = server.api("POST", "", "{}", 201).await;
    let id = sandbox["id"].as_str().unwrap();
    let path = dir.path().join("data/boxes").join(id);
    let mut parent = std::os::fd::OwnedFd::from(fs::File::open(path.join("workspace")).unwrap());
    // Recursive deletion at this depth overflows the 2 MiB stack of a server thread.
    for _ in 0..12_000 {
        mkdirat(&parent, "d", Mode::RWXU).unwrap();
        parent = openat(&parent, "d", OFlags::DIRECTORY, Mode::empty()).unwrap();
    }
    server.api("DELETE", &format!("/{id}"), "", 200).await;
    assert!(!path.exists());
    drop(server);
    fs::remove_dir_all(dir.path()).unwrap();
}

#[tokio::test]
async fn dropped_backend_replies_are_reconciled_and_failed_retries_are_bounded() {
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let sandbox = server.api("POST", "", "{}", 201).await;
    let id = sandbox["id"].as_str().unwrap();
    let marker = |ext: &str| dir.path().join(format!("{id}.{ext}"));
    fs::write(marker("drop"), b"").unwrap();
    for (action, state) in [("stop", "stopped"), ("start", "running")] {
        let res = server
            .api("POST", &format!("/{id}/{action}"), "", 200)
            .await;
        assert_eq!(res["state"], state);
    }
    assert_eq!(
        fs::read_to_string(marker("dropped")).unwrap(),
        "stop\nstart\n"
    );
    fs::remove_file(marker("drop")).unwrap();
    server.api("POST", &format!("/{id}/stop"), "", 200).await;
    fs::write(marker("fail"), b"").unwrap();
    server.api("POST", &format!("/{id}/start"), "", 503).await;
    assert_eq!(
        fs::read_to_string(marker("attempts")).unwrap(),
        "start\nstart\n"
    );
    assert_eq!(
        server.api("GET", &format!("/{id}"), "", 200).await["state"],
        "stopped"
    );
}

#[tokio::test]
async fn startup_names_the_sandbox_whose_record_is_corrupt() {
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let broken = server.api("POST", "", "{}", 201).await;
    let kept = server.api("POST", "", "{}", 201).await;
    drop(server);
    let db = rusqlite::Connection::open(dir.path().join("data/sandport.sqlite3")).unwrap();
    let id = broken["id"].as_str().unwrap();
    db.execute("UPDATE sandboxes SET data = '{' WHERE id = ?1", [id])
        .unwrap();
    drop(db);
    let log = dir.path().join("log");
    let server = Server::start_with(&dir, "docker", |cmd| {
        cmd.env("SANDPORT_DOCKER_CLI", "1")
            .env("PATH", dir.path())
            .stderr(fs::File::create(&log).unwrap());
    })
    .await;
    let list = server.api("GET", "", "", 200).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], kept["id"]);
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains(&format!("retained. Sandbox ID: {id}\n")));
}

#[tokio::test]
async fn deletion_frees_a_full_disk_that_rejects_new_records() {
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let sandbox = server.api("POST", "", "{}", 201).await;
    let path = format!("/{}", sandbox["id"].as_str().unwrap());
    // SQLite cannot open its journal, as on a full disk. Removing the container makes room.
    fs::create_dir(dir.path().join("data/sandport.sqlite3-journal")).unwrap();
    server.api("PATCH", &path, "{}", 500).await;
    server.api("DELETE", &path, "", 200).await;
    assert!(dir.path().join("removed").is_file());
    drop(server);
    let reopened = start(&dir).await;
    assert_eq!(reopened.api("GET", "", "", 200).await, json!([]));
}

#[tokio::test]
async fn stalled_volume_request_does_not_block_other_sandboxes() {
    use tokio::io::AsyncWriteExt;
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    volume(&server, "PUT", "", r#"{"type":"sharedfs"}"#, 201).await;
    let row = server.api("POST", "", "{}", 201).await;
    let uri = server.base.parse::<axum::http::Uri>().unwrap();
    let address = uri.authority().unwrap().as_str();
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!(
        "POST /v1/volumes/demo/restore HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\nContent-Length: 64\r\n\r\n{{",
        server.key
    );
    client.write_all(request.as_bytes()).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    let id = row["id"].as_str().unwrap();
    let others = async {
        server.api("POST", "", "{}", 201).await;
        server
            .api("PATCH", &format!("/{id}"), r#"{"name":"renamed"}"#, 200)
            .await;
    };
    timeout(Duration::from_secs(5), others)
        .await
        .expect("one stalled request blocked unrelated sandboxes");
    drop(client);
}

#[tokio::test]
async fn deletion_removes_read_only_guest_directories() {
    let dir = TempDir::new().unwrap();
    let server = start(&dir).await;
    let sandbox = server.api("POST", "", "{}", 201).await;
    let id = sandbox["id"].as_str().unwrap();
    let workspace = dir.path().join(format!("data/boxes/{id}/workspace"));
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let cache = workspace.join("go/pkg/mod");
    let locked = workspace.join("locked");
    for path in [&cache, &locked] {
        fs::create_dir_all(path.join("nested")).unwrap();
        fs::write(path.join("nested/file"), b"data").unwrap();
    }
    std::os::unix::fs::symlink(&outside, cache.join("link")).unwrap();
    for (path, mode) in [
        (cache.join("nested"), 0o555),
        (cache, 0o555),
        (locked, 0),
        (outside.clone(), 0o555),
    ] {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    server.api("DELETE", &format!("/{id}"), "", 200).await;
    assert_eq!(server.api("GET", "", "", 200).await, json!([]));
    assert!(!workspace.parent().unwrap().exists());
    assert_eq!(
        outside.metadata().unwrap().permissions().mode() & 0o777,
        0o555
    );
}

#[tokio::test]
async fn a_create_that_never_asked_the_engine_frees_its_slot() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("absent"), "").unwrap();
    // Staging live mounts fails without mount privileges, before any request to the engine.
    let server = start_backend(&dir, true).await;
    let reply = server.api("POST", "", "{}", 503).await;
    assert_eq!(reply["code"], "mount_unavailable");
    assert_eq!(server.api("GET", "", "", 200).await, json!([]));
}
