// Guests own what they write under another UID than the server, which must then run as an ordinary
// user. As root, it would need no help to delete these files.
use super::{
    Server,
    backends::{podman_environment, test_engine, with_test_image},
    recovery::volume,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::sleep;
use uuid::Uuid;

pub(super) async fn wait_empty(dir: &Path, prefix: &str) {
    let mut left = vec![];
    for _ in 0..300 {
        left = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(prefix))
            .collect();
        if left.is_empty() {
            return;
        }
        sleep(Duration::from_millis(200)).await;
    }
    panic!("{left:?} still in {}", dir.display());
}

async fn write_private_folders(server: &Server, id: &str, dir: &str, host: &Path) {
    // The locked and the sticky folder need the FOWNER capability.
    let cmd = format!(
        "cd {dir} && mkdir -p a/b a/locked a/sticky && for d in b locked sticky; do echo x > a/$d/file; done \
         && chmod 1777 a/sticky && chmod 0 a/locked && chmod 700 a/b a"
    );
    let path = format!("/{id}/exec");
    let output = server
        .api("POST", &path, &json!({"cmd":cmd}).to_string(), 200)
        .await;
    assert_eq!(output["result"]["exit_code"], 0, "{output}");
    let error = fs::read_dir(host.join("a")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
}

async fn write_to_volume(server: &Server, host: &Path) {
    let body = json!({"ttl_seconds":300,"volumes":{"/data":{"volume":"demo","share":"node"}}});
    let row = server.api("POST", "", &body.to_string(), 201).await;
    let id = row["id"].as_str().unwrap();
    write_private_folders(server, id, "/data", host).await;
    server.api("DELETE", &format!("/{id}"), "", 200).await;
}

async fn verify(dir: &TempDir, backend: &str, image: &str, configure: impl Fn(&mut Command)) {
    let volumes = dir.path().join("data/volumes");
    let demo = volumes.join("demo");
    let create = r#"{"type":"sharedfs"}"#;
    let server = Server::start_with(dir, backend, &configure).await;

    let row = volume(&server, "PUT", "", create, 201).await;
    let root = demo.join(row["id"].as_str().unwrap());
    write_to_volume(&server, &root).await;
    let restore = json!({"to":row["head_commit_id"]}).to_string();
    volume(&server, "POST", "/restore", &restore, 200).await;
    wait_empty(&demo, ".tmp").await;
    wait_empty(&root, "").await;

    write_to_volume(&server, &root).await;
    let url = format!(
        "{}/volumes/demo",
        server.base.strip_suffix("/sandboxes").unwrap()
    );
    let reply = server.send(server.request("DELETE", "").uri(url), "").await;
    assert_eq!(reply.status(), 204, "{:?}", reply.body());
    wait_empty(&volumes, "").await;

    // What v1.5.0 left behind, and the helpers of two servers that crashed.
    let row = volume(&server, "PUT", "", create, 201).await;
    write_to_volume(&server, &demo.join(row["id"].as_str().unwrap())).await;
    drop(server);
    let trash = volumes.join(".tmpOld");
    fs::create_dir(&trash).unwrap();
    fs::rename(&demo, trash.join("deleted")).unwrap();
    let engine = |args: &[&str]| {
        let mut cmd = test_engine(backend, dir);
        cmd.args(args)
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let data = fs::canonicalize(dir.path().join("data")).unwrap();
    let own = hex::encode(Sha256::digest(data.as_os_str().as_encoded_bytes()));
    let [ours, other] = [own, "0".repeat(64)].map(|marker| {
        let name = format!("sandport-cleanup-{}", Uuid::new_v4().simple());
        let label = format!("sandport.cleanup={marker}");
        assert!(engine(&[
            "create", "--name", &name, "--label", &label, image, "true"
        ]));
        name
    });
    let _server = Server::start_with(dir, backend, &configure).await;
    wait_empty(&volumes, "").await;
    let ours_left = engine(&["container", "inspect", &ours]);
    assert!(
        engine(&["rm", "-f", &other]),
        "removed the helper of another server"
    );
    assert!(!ours_left, "kept the helper of a crashed server");
}

#[tokio::test]
#[ignore = "requires an ordinary user, a static binary, Docker and alpine:3.22"]
async fn docker_deletes_volume_files_of_a_root_guest() {
    for cli in ["0", "1"] {
        let dir = TempDir::new().unwrap();
        verify(&dir, "docker", "alpine:3.22", |cmd| {
            cmd.env("SANDPORT_DOCKER_CLI", cli);
        })
        .await;
    }
}

// Root in a rootless container is the user that runs Podman, so these guests use another UID.
#[tokio::test]
#[ignore = "requires a static binary, rootless Podman with delegated cgroups and alpine:3.22"]
async fn optional_runtime_podman_deletes_volume_files_of_another_uid() {
    with_test_image(
        "podman",
        "docker.io/library/alpine:3.22",
        "USER 1234:1234",
        async |image, dir| {
            verify(dir, "podman", image, |cmd| {
                podman_environment(cmd);
                cmd.args(["--template", "custom", "--image", image]);
            })
            .await;
        },
    )
    .await;
}

#[tokio::test]
#[ignore = "requires a static binary, rootless Podman with delegated cgroups and alpine:3.22"]
async fn optional_runtime_podman_deletes_a_workspace_of_another_uid() {
    with_test_image(
        "podman",
        "docker.io/library/alpine:3.22",
        "USER 1234",
        async |image, dir| {
            let server = Server::start_with(dir, "podman", |cmd| {
                podman_environment(cmd);
                cmd.args(["--image", image]);
            })
            .await;
            let boxes = dir.path().join("data/boxes");
            // Fails if the deletion does, or if the sandbox stays in the list.
            server
                .with_sandbox(async |id| {
                    let workspace = boxes.join(id).join("workspace");
                    // As under umask 002. Without a group, the guest gets the service user's.
                    fs::set_permissions(&workspace, fs::Permissions::from_mode(0o775)).unwrap();
                    write_private_folders(&server, id, "/workspace", &workspace).await;
                })
                .await;
            wait_empty(&boxes, "").await;
        },
    )
    .await;
}
